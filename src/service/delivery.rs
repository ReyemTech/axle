//! Delivery: the project's stage settings, PR links, and the human's stage moves.
//!
//! Business rules live in the store's guarded writes and in `crate::delivery`; this layer
//! validates input, checks who may do what, explains a refusal, and publishes the changes.

pub mod auto_complete;
pub mod auto_merge;
pub mod conflict;
pub mod engine_effects;
pub mod followup;
pub mod github;
pub mod hooks;
pub mod landing;
pub mod merge;
pub mod merge_guard;
pub mod owner_merge;
pub mod readiness;
pub mod release_settings;
pub mod review_rounds;
pub mod signals;
pub mod stack_order;
pub mod stuck;
pub mod triage;

use std::sync::Arc;

use uuid::Uuid;

use time::Duration;

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::delivery::links::{PrUrl, RepoRef, is_github_key, parse_any_pr_url, repo_of_key};
use crate::delivery::stages::{acting_stage, column, implied_between, next_enabled_after};
use crate::domain::{
    Actor, DeliverySignal, DeliveryStage, PrLinkedBy, Project, ProjectDelivery, ProjectId,
    SignalKind, SignalOutcome, SignalSource, Task, TaskEventKind, TaskId, TaskPr, TaskStageRow,
    TaskStatus, TokenId,
};
use crate::events::EventBus;
use crate::service::announce::Notifier;
use crate::service::tasks::{Caller, TaskError};
use crate::service::wake::WakeService;
use crate::store::{
    LinkOutcome, LinkPrRequest, NewTaskPr, StageMove, StagesApplied, Store, StoreError,
    UnblockRule, Unblocked, delivered_note,
};

/// The error for a link the store refused (`number` is the refused PR's).
pub fn link_refused(outcome: LinkOutcome, number: Option<i64>) -> DeliveryError {
    match outcome {
        LinkOutcome::TakenBy(other) => DeliveryError::TakenBy {
            number,
            task: other,
        },
        LinkOutcome::AlreadyMerged { number } => DeliveryError::AlreadyMerged { number },
        LinkOutcome::Closed(s) => TaskError::Closed(s).into(),
        LinkOutcome::NotFound => TaskError::NotFound.into(),
        LinkOutcome::Linked { .. } | LinkOutcome::Unchanged(_) => {
            StoreError::Corrupt("a link that applied reported as refused".into()).into()
        }
    }
}

/// What went wrong with a delivery operation; `Display` is the message shown to the caller.
#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    /// The URL is not a pull request in the project's repo; the message says which repo.
    #[error("{0}")]
    BadPrUrl(String),
    #[error("{} is already linked to task {task}", pr_words(*.number))]
    TakenBy { number: Option<i64>, task: TaskId },
    #[error(
        "this task was already merged via {}; open a new task for follow-up work",
        merged_words(*.number)
    )]
    AlreadyMerged { number: Option<i64> },
    #[error("only the task's owner or creator can report its PR")]
    NotAllowed,
    #[error("{0} is not linked to this task")]
    NotLinked(String),
    #[error("this task is delivering; use Mark done or Force release")]
    Delivering,
    #[error("this task is already at its last delivery stage")]
    NoNextStage,
    #[error("this task is not delivering")]
    NotDelivering,
    /// A signal or setting field broke its rule; the message names the field.
    #[error("{0}")]
    BadField(String),
    /// The owner's act does not apply to the PR as it is now; the message says why.
    #[error("{0}")]
    NotNow(String),
    #[error("webhooks need AXL_SECRET_KEY")]
    NoSecretKey,
    /// Another report took over this report's claim on its delivery id; `apply_*` answers it
    /// as a duplicate.
    #[error("the delivery was taken over by another report")]
    ClaimLost,
    #[error("this project has no webhook; create one first")]
    NoHook,
    #[error("{0}")]
    NoPublicUrl(#[from] crate::config::MissingPublicUrl),
    #[error(transparent)]
    Task(#[from] TaskError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

fn pr_words(number: Option<i64>) -> String {
    number.map_or_else(|| "this PR".to_string(), |n| format!("PR #{n}"))
}

fn merged_words(number: Option<i64>) -> String {
    number.map_or_else(|| "its PR".to_string(), |n| format!("#{n}"))
}

/// Everything the task page and board need to show a task's delivery.
#[derive(Debug, Clone)]
pub struct DeliveryView {
    /// The furthest stage reached (enabled or not).
    pub stage: Option<DeliveryStage>,
    pub stages_enabled: Vec<DeliveryStage>,
    /// The board column and whether the task is still waiting for it.
    pub column: Option<(DeliveryStage, bool)>,
    pub pr: Option<TaskPr>,
    pub timeline: Vec<TaskStageRow>,
}

pub struct DeliveryService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    engine_host: String,
    events: Option<EventBus>,
    wake: Option<Arc<WakeService>>,
    /// The lease an unblocked task's owner gets back (as `TaskService`).
    lease_ttl: Duration,
    /// A session this long without a heartbeat no longer gets its unblocked task back.
    presence_stale: Duration,
    /// Seals webhook secrets (`AXL_SECRET_KEY`); webhooks are off without it.
    secret_key: Option<crate::delivery::seal::SecretKey>,
    /// The address webhook URLs start with (`ServerConfig::advertised_url`).
    base_url: Option<String>,
    /// Serializes submissions for the same task in this process (32 stripes); the store's
    /// `ClusterLock::UiMerge`, taken under the stripe, serializes them across replicas.
    merge_locks: [tokio::sync::Mutex<()>; 32],
    /// The request path's renewal throttle, reset for a session a change hands a lease.
    throttle: Option<Arc<crate::service::throttle::SessionThrottle>>,
    /// The lifecycle policy (the lease of a task sent back to `claimed`).
    lifecycle: Arc<crate::service::lifecycle::Lifecycle>,
}

impl DeliveryService {
    /// A service with the default lease TTL and presence window (see `ServerConfig`).
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self {
            store,
            clock,
            engine_host: "github.com".into(),
            events: None,
            wake: None,
            throttle: None,
            lease_ttl: Duration::minutes(15),
            presence_stale: Duration::seconds(90),
            secret_key: None,
            base_url: None,
            merge_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            lifecycle: Arc::default(),
        }
    }

    /// Uses `key` (`AXL_SECRET_KEY`), as `from_config` does.
    pub fn with_secret_key(mut self, key: crate::delivery::seal::SecretKey) -> Self {
        self.secret_key = Some(key);
        self
    }

    /// Makes lifecycle decisions through `lifecycle`; the built-in policy by default.
    pub fn with_lifecycle(mut self, lifecycle: Arc<crate::service::lifecycle::Lifecycle>) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    /// The lease of a task without its own TTL: the policy's, from `AXL_LEASE_TTL`.
    pub(crate) fn lease_ttl(&self) -> Duration {
        self.lifecycle.lease_ttl(self.lease_ttl)
    }

    /// A service that unblocks waiting tasks with the server's lease TTL and presence window,
    /// exactly as `TaskService::from_config` does.
    pub fn from_config(store: Arc<dyn Store>, clock: Arc<dyn Clock>, cfg: &ServerConfig) -> Self {
        Self {
            lease_ttl: cfg.lease_ttl,
            presence_stale: cfg.presence_stale,
            engine_host: crate::delivery::engine::github::github_host(&cfg.github.api_url),
            secret_key: cfg.secret_key.clone(),
            base_url: cfg.advertised_url(None).ok(),
            ..Self::new(store, clock)
        }
    }

    /// How a task that delivery finished unblocks its dependents (as `TaskService`'s rule).
    fn unblock_rule(&self) -> UnblockRule {
        UnblockRule {
            live_since: self.clock.now() - self.presence_stale,
            default_ttl: self.lease_ttl(),
        }
    }

    /// Publishes the tasks a committed write unblocked, as `TaskService` does after a `done`.
    async fn publish_unblocked(&self, unblocked: &[Unblocked]) {
        self.notifier().unblocked(unblocked).await;
    }

    /// The store this service writes.
    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Publishes `TaskChanged` on `bus` after every change this service makes.
    pub fn with_events(mut self, bus: EventBus) -> Self {
        self.events = Some(bus);
        self
    }

    /// Wakes a parent task's owner when delivery posts a child note to its thread.
    pub fn with_wake(mut self, wake: Arc<WakeService>) -> Self {
        self.wake = Some(wake);
        self
    }

    /// After `task`'s branch hunks changed: the same-region notes and board refreshes
    /// (`service::region_overlap`).
    pub async fn region_overlap_notes(
        &self,
        task: crate::domain::TaskId,
        before: &[crate::domain::TaskId],
    ) {
        self.notifier().region_overlap_notes(task, before).await;
    }

    /// `task`'s region-overlap partners now, read before its hunks change.
    pub async fn region_partners(&self, task: crate::domain::TaskId) -> Vec<crate::domain::TaskId> {
        self.notifier().region_partners(task).await
    }

    fn notifier(&self) -> Notifier {
        Notifier::new(
            self.store.clone(),
            self.clock.clone(),
            self.events.clone(),
            self.engine_host.clone(),
        )
        .with_wake(self.wake.clone())
        .with_throttle(self.throttle.clone())
    }

    /// Shares the request path's renewal throttle (`AppState::throttle`), so a task this
    /// service gives back to its owner (unblocked, reopened) renews on the owner's next call.
    pub fn with_throttle(
        mut self,
        throttle: Arc<crate::service::throttle::SessionThrottle>,
    ) -> Self {
        self.throttle = Some(throttle);
        self
    }

    /// The project's settings: its stored row, or the defaults (no stages). The row is the
    /// copy of the project's effective Release and deploy settings that `release_settings`
    /// keeps in step, and the one the store's guarded SQL reads, so every reader sees the same
    /// values.
    pub async fn settings(&self, project: &Project) -> Result<ProjectDelivery, DeliveryError> {
        Ok(match self.store.get_project_delivery(project.id).await? {
            Some(d) => d,
            None => ProjectDelivery::defaults(project, self.clock.now()),
        })
    }

    /// Enables exactly `stages` (sorted, deduplicated; empty turns delivery off). Returns the
    /// tasks that moved to `done` because of it, parents included.
    pub async fn set_stages(
        &self,
        project: &Project,
        mut stages: Vec<DeliveryStage>,
    ) -> Result<Vec<Task>, DeliveryError> {
        // Reads resolve a project folded by a merge to the one it moved into.
        let Some(project) = self.store.get_project(project.id).await? else {
            return Err(StoreError::NotFound("project").into());
        };
        let project = &project;
        stages.sort();
        stages.dedup();
        let mut d = self.settings(project).await?;
        d.stages = stages;
        d.updated_at = self.clock.now();
        // Dual write for one release: the settings first, then the row a rolled-back binary
        // reads (see `release_settings`).
        self.write_release_settings(project, &d).await?;
        let applied = self
            .store
            .set_project_delivery(&d, None, Some(self.unblock_rule()))
            .await?;
        self.notify_stages_applied(&applied).await;
        Ok(applied.moved)
    }

    /// Recomputes delivery completion using the current stages read inside the store write.
    /// Used by the delivery engine at start to repair tasks left at their final stage across restarts.
    pub(crate) async fn reconcile_final_stages(
        &self,
        project: ProjectId,
    ) -> Result<Vec<Task>, DeliveryError> {
        let applied = self
            .store
            .reconcile_project_delivery(project, self.clock.now(), Some(self.unblock_rule()))
            .await?;
        self.notify_stages_applied(&applied).await;
        Ok(applied.moved)
    }

    async fn notify_stages_applied(&self, applied: &StagesApplied) {
        self.publish_unblocked(&applied.unblocked).await;
        // Each task the stages finished is announced as `advance` and `mark_done` announce
        // theirs: its coordinator hears, and so does every ancestor the parent rule moved
        // (whose moves `announce` publishes; those are the rest of `moved`). An ancestor that
        // several finishes moved is announced once, with the last of them (its final state).
        let notifier = self.notifier();
        let note = delivered_note(&applied.stages);
        for (i, f) in applied.finished.iter().enumerate() {
            let later = &applied.finished[i + 1..];
            let ancestors: Vec<Task> = f
                .ancestors
                .iter()
                .filter(|a| {
                    !later
                        .iter()
                        .any(|l| l.ancestors.iter().any(|b| b.id == a.id))
                })
                .cloned()
                .collect();
            notifier
                .announce(
                    &f.task,
                    TaskEventKind::Delivered,
                    Some(&note),
                    Actor::Human,
                    None,
                    &f.children_complete,
                    &ancestors,
                )
                .await;
        }
    }

    /// After a merge folded another project into `project`: recomputes its `delivering`
    /// tasks (the folded project's among them) against its own stages, exactly as saving
    /// them again would. A project without stored settings is left alone (the merge gave it
    /// the folded project's stages, or neither had any). Returns the tasks that moved.
    pub async fn refold(&self, project: &Project) -> Result<Vec<Task>, DeliveryError> {
        match self.store.get_project_delivery(project.id).await? {
            Some(d) => self.set_stages(project, d.stages).await,
            None => Ok(Vec::new()),
        }
    }

    /// Links `raw_url` as the task's PR. Agents: the task's owner or creator; the human: any
    /// task. Works for a project without stages (linking is offline).
    pub async fn link_pr(
        &self,
        by: Caller<'_>,
        task: TaskId,
        raw_url: &str,
    ) -> Result<Task, DeliveryError> {
        let req = self.prepare_link(by, task, raw_url).await?;
        self.link_prepared(&req).await
    }

    /// Writes a link `prepare_link` made, alone.
    pub async fn link_prepared(&self, req: &LinkPrRequest) -> Result<Task, DeliveryError> {
        let outcome = self.store.link_pr(req).await?;
        self.linked(outcome, req).await
    }

    /// `link_pr`'s checks without a write: the store request that links `raw_url`, for a
    /// caller that writes it together with another change (`Store::link_pr_and_transition`)
    /// and then hands the outcome to `linked`.
    pub async fn prepare_link(
        &self,
        by: Caller<'_>,
        task: TaskId,
        raw_url: &str,
    ) -> Result<LinkPrRequest, DeliveryError> {
        let current = self
            .store
            .get_task(task)
            .await?
            .ok_or(TaskError::NotFound)?;
        // A done task takes a late link while its PR has not merged (the store checks the
        // stage); a cancelled one takes none.
        if current.status == TaskStatus::Cancelled {
            return Err(TaskError::Closed(current.status).into());
        }
        let (linked_by, actor, token) = match by {
            Caller::Agent(r) => {
                let agent = r.agent.id;
                let creator = matches!(current.created_by, Actor::Agent(a, _) if a == agent);
                if current.owner_agent_id != Some(agent) && !creator {
                    return Err(DeliveryError::NotAllowed);
                }
                (
                    PrLinkedBy::Agent,
                    Actor::Agent(agent, r.session.id),
                    Some(r.session.token_id),
                )
            }
            Caller::Human => (PrLinkedBy::Human, Actor::Human, None),
        };
        let project = self
            .store
            .get_project(current.project_id)
            .await?
            .ok_or(TaskError::UnknownProject)?;
        let pr = match parse_any_pr_url(raw_url, &project.key).map_err(DeliveryError::BadPrUrl)? {
            PrUrl::Github { repo, number, url } => NewTaskPr {
                project_id: Some(self.pr_project(&current, &project, &repo).await?),
                repo: repo.to_string(),
                number: Some(i64::from(number)),
                url,
                linked_by,
            },
            PrUrl::Link { url } => NewTaskPr {
                repo: project.key.clone(),
                number: None,
                url,
                linked_by,
                project_id: None,
            },
        };
        Ok(LinkPrRequest {
            task,
            pr,
            actor,
            token,
            now: self.clock.now(),
        })
    }

    /// The project whose repository holds a GitHub PR the task may link: the task's own
    /// project, else one of the projects taking part in it (its own, or its top-level
    /// task's for a subtask), else the registered project of that repository, which
    /// `linked` then adds to the top-level task. A repository no project has is refused.
    async fn pr_project(
        &self,
        task: &Task,
        project: &Project,
        repo: &RepoRef,
    ) -> Result<ProjectId, DeliveryError> {
        let holds =
            |p: &Project| is_github_key(&p.key) && repo_of_key(&p.key).as_ref() == Some(repo);
        if holds(project) {
            return Ok(project.id);
        }
        let top = self.top_level(task).await?;
        let mut candidates = vec![top.project_id];
        candidates.extend(self.store.task_projects(top.id).await?);
        for id in candidates {
            if id == project.id {
                continue;
            }
            if let Some(p) = self.store.get_project(id).await?
                && holds(&p)
            {
                return Ok(p.id);
            }
        }
        // The repository's own key first, else a project whose key has more path
        // (`github.com/acme/mono/web` for `acme/mono`), the oldest of them.
        let registered = match self
            .store
            .get_project_by_key(&format!("github.com/{repo}"))
            .await?
        {
            Some(p) => Some(p),
            None => self
                .store
                .list_projects()
                .await?
                .into_iter()
                .filter(|p| holds(p))
                .min_by_key(|p| (p.created_at, p.id)),
        };
        match registered {
            Some(p) => Ok(p.id),
            None => Err(DeliveryError::BadPrUrl(format!(
                "github.com/{repo} isn't an Axle project yet: register it (Projects in the UI, \
                 or the GitHub App sync), then link again"
            ))),
        }
    }

    /// The task's top-level ancestor (the task itself when it has no parent).
    async fn top_level(&self, task: &Task) -> Result<Task, DeliveryError> {
        let mut top = task.clone();
        // Bounded: a parent chain is acyclic, the bound only guards a corrupt store.
        for _ in 0..64 {
            let Some(parent) = top.parent_id else {
                return Ok(top);
            };
            top = self
                .store
                .get_task(parent)
                .await?
                .ok_or(TaskError::NotFound)?;
        }
        Err(StoreError::Corrupt(format!("task {} has a parent cycle", task.id)).into())
    }

    /// After a link of a PR in another project's repository: that project takes part in
    /// the top-level task from now on (append-only; the store skips a project already
    /// listed, and the top-level task's own). Returns the top-level task when it changed.
    async fn take_part(
        &self,
        task: &Task,
        req: &LinkPrRequest,
    ) -> Result<Option<Task>, DeliveryError> {
        let Some(project) = req.pr.project_id.filter(|p| *p != task.project_id) else {
            return Ok(None);
        };
        let top = self.top_level(task).await?;
        if top.project_id == project {
            return Ok(None);
        }
        let projects = [project];
        // Who may link was checked; the link stands for the addition, so the store checks no
        // editor, and a done task (a late link) takes the project too.
        let add = crate::service::tasks::add_projects_request(
            &top,
            &projects,
            (req.actor, None, req.token),
            self.clock.now(),
            true,
        );
        let Some(done) = self.store.add_task_projects(&add).await? else {
            return Ok(None);
        };
        if done.added.is_empty() {
            return Ok(None);
        }
        let notifier = self.notifier();
        notifier
            .changed(&done.task, TaskEventKind::ProjectsAdded)
            .await;
        notifier.message_created(&add.note).await;
        Ok(Some(done.task))
    }

    /// `task_update { unlink_pr }`'s checks without a write (as `prepare_link`: the task is
    /// not cancelled, the caller is its creator or owner, the URL is a PR the task may
    /// link), and
    /// the task holds that PR (`NotLinked` otherwise). The request names the PR to remove.
    pub async fn prepare_unlink(
        &self,
        by: Caller<'_>,
        task: TaskId,
        raw_url: &str,
    ) -> Result<LinkPrRequest, DeliveryError> {
        let req = self.prepare_link(by, task, raw_url).await?;
        let held = self.store.task_prs(&[task]).await?;
        if !held.iter().any(|p| p.url == req.pr.url) {
            return Err(DeliveryError::NotLinked(req.pr.url));
        }
        Ok(req)
    }

    /// Removes the PR a `prepare_unlink` request names, as its caller.
    pub async fn unlink_prepared(&self, req: &LinkPrRequest) -> Result<Task, DeliveryError> {
        self.unlink_pr(req.task, Some(&req.pr.url), req.actor, req.token)
            .await
    }

    /// `Store::resume_late_links` on this service's GitHub host, announcing each task it
    /// moved as a link does (`linked`): `TaskChanged` on the bus. `since` is the oldest
    /// snapshot that proves a PR still open.
    pub async fn resume_late_links(
        &self,
        since: time::OffsetDateTime,
    ) -> Result<Vec<Task>, DeliveryError> {
        let moved = self
            .store
            .resume_late_links(&self.engine_host, self.clock.now(), since)
            .await?;
        for t in &moved {
            self.notifier().changed(t, TaskEventKind::PrLinked).await;
        }
        Ok(moved)
    }

    /// Announces a link the store made for `req` and turns a refusal into its error. A PR
    /// in another project's repository makes that project take part in the top-level task
    /// (also when the link was already there, so a retry completes an addition that failed).
    pub async fn linked(
        &self,
        outcome: LinkOutcome,
        req: &LinkPrRequest,
    ) -> Result<Task, DeliveryError> {
        match outcome {
            LinkOutcome::Linked { task: t, .. } => {
                self.notifier().changed(&t, TaskEventKind::PrLinked).await;
                Ok(self.took_part(t, req).await?)
            }
            LinkOutcome::Unchanged(t) => Ok(self.took_part(t, req).await?),
            refused => Err(link_refused(refused, req.pr.number)),
        }
    }

    /// `take_part` for a linked task: the task as it is after it (newer when it is the
    /// top-level task that took the project).
    async fn took_part(&self, task: Task, req: &LinkPrRequest) -> Result<Task, DeliveryError> {
        match self.take_part(&task, req).await? {
            Some(top) if top.id == task.id => Ok(top),
            _ => Ok(task),
        }
    }

    /// Removes one PR from the task's stack: `url`, or the task's current PR when `None`
    /// (the human's **Unlink**). A task without a PR is returned unchanged; a `url` the task
    /// does not hold is `NotLinked`. Who may call is the caller's rule (the human, or the
    /// task's creator or owner through `task_update`).
    pub async fn unlink_pr(
        &self,
        task: TaskId,
        url: Option<&str>,
        actor: Actor,
        token: Option<TokenId>,
    ) -> Result<Task, DeliveryError> {
        let url = match url {
            Some(u) => {
                let held = self.store.task_prs(&[task]).await?;
                match held.iter().find(|p| p.url == u.trim()) {
                    Some(p) => Some(p.url.clone()),
                    None => return Err(DeliveryError::NotLinked(u.trim().to_string())),
                }
            }
            None => self.store.task_pr(task).await?.map(|p| p.url),
        };
        let removed = match &url {
            Some(u) => {
                self.store
                    .unlink_pr(task, u, actor, token, self.clock.now())
                    .await?
            }
            None => None,
        };
        let current = self
            .store
            .get_task(task)
            .await?
            .ok_or(TaskError::NotFound)?;
        if removed.is_some() {
            self.notifier()
                .changed(&current, TaskEventKind::PrUnlinked)
                .await;
            return Ok(current);
        }
        match current.status {
            TaskStatus::Delivering => Err(DeliveryError::Delivering),
            TaskStatus::Cancelled => Err(TaskError::Closed(current.status).into()),
            _ => match url {
                // The link is still there: the stage guard (merged) refused.
                Some(_) => Err(DeliveryError::AlreadyMerged {
                    number: self.store.task_pr(task).await?.and_then(|p| p.number),
                }),
                None => Ok(current),
            },
        }
    }

    /// Human: **Advance stage**, one enabled stage forward from where the task has got to.
    /// Skipped stages are recorded as implied, and the move is logged as a human signal.
    pub async fn advance(&self, task: TaskId) -> Result<Task, DeliveryError> {
        let current = self.delivering(task).await?;
        let project = self
            .store
            .get_project(current.project_id)
            .await?
            .ok_or(TaskError::UnknownProject)?;
        let enabled = self.settings(&project).await?.stages;
        // A task with its own PR moves on from that PR's stage, not the one it shows
        // (`acting_stage`).
        let has_pr = self.store.task_pr(task).await?.is_some();
        let own = self
            .store
            .task_stages(task)
            .await?
            .iter()
            .map(|s| s.stage)
            .max();
        let from = acting_stage(has_pr, own, current.delivery_stage);
        let to = next_enabled_after(&enabled, from).ok_or(DeliveryError::NoNextStage)?;
        let now = self.clock.now();
        let signal_id = Uuid::now_v7();
        let moved = self
            .store
            .advance_stage(&StageMove {
                task,
                to,
                implied: implied_between(from, to),
                signal_id: Some(signal_id),
                detail: None,
                actor: Actor::Human,
                token: None,
                now,
                unblock: Some(self.unblock_rule()),
            })
            .await?
            .ok_or(DeliveryError::NotDelivering)?;
        self.store
            .insert_signal(&DeliverySignal {
                id: signal_id,
                project_id: current.project_id,
                kind: signal_kind(to),
                source: SignalSource::Human,
                version: None,
                sha: None,
                environment: None,
                url: None,
                delivery_id: None,
                outcome: SignalOutcome::Applied,
                matched: 1,
                received_at: now,
            })
            .await?;
        self.publish_unblocked(&moved.unblocked).await;
        let kind = if moved.delivered {
            TaskEventKind::Delivered
        } else {
            TaskEventKind::StageReached
        };
        self.notifier()
            .announce(
                &moved.task,
                kind,
                None,
                Actor::Human,
                None,
                &moved.children_complete,
                &moved.ancestors,
            )
            .await;
        Ok(moved.task)
    }

    /// Human: **Mark done**, skipping the remaining stages.
    pub async fn mark_done(&self, task: TaskId) -> Result<Task, DeliveryError> {
        self.delivering(task).await?;
        let done = self
            .store
            .mark_delivered(
                task,
                Actor::Human,
                None,
                self.clock.now(),
                Some(self.unblock_rule()),
            )
            .await?
            .ok_or(DeliveryError::NotDelivering)?;
        self.publish_unblocked(&done.unblocked).await;
        self.notifier()
            .announce(
                &done.task,
                TaskEventKind::Delivered,
                Some("marked done by the human"),
                Actor::Human,
                None,
                &done.children_complete,
                &done.ancestors,
            )
            .await;
        Ok(done.task)
    }

    /// The task's delivery state; `None` when its project has no enabled stages, even with a
    /// PR linked (the MCP `delivery` object is null there).
    pub async fn view(&self, task: &Task) -> Result<Option<DeliveryView>, DeliveryError> {
        let project = self
            .store
            .get_project(task.project_id)
            .await?
            .ok_or(TaskError::UnknownProject)?;
        let stages_enabled = self.settings(&project).await?.stages;
        if stages_enabled.is_empty() {
            return Ok(None);
        }
        let pr = self.store.task_pr(task.id).await?;
        Ok(Some(DeliveryView {
            stage: task.delivery_stage,
            column: column(&stages_enabled, task.delivery_stage),
            stages_enabled,
            pr,
            timeline: self.store.task_stages(task.id).await?,
        }))
    }

    /// `view` of each of `tasks` without its stage timeline (what a list shows): one read of
    /// their PRs and one of each project's delivery settings, not three reads per task. A
    /// task whose project has delivery off is absent.
    pub async fn list_views(
        &self,
        tasks: &[Task],
    ) -> Result<std::collections::HashMap<TaskId, DeliveryView>, DeliveryError> {
        let mut enabled: std::collections::HashMap<ProjectId, Vec<DeliveryStage>> =
            std::collections::HashMap::new();
        for t in tasks {
            if enabled.contains_key(&t.project_id) {
                continue;
            }
            let project = self
                .store
                .get_project(t.project_id)
                .await?
                .ok_or(TaskError::UnknownProject)?;
            enabled.insert(t.project_id, self.settings(&project).await?.stages);
        }
        let on: Vec<&Task> = tasks
            .iter()
            .filter(|t| enabled.get(&t.project_id).is_some_and(|s| !s.is_empty()))
            .collect();
        let ids: Vec<TaskId> = on.iter().map(|t| t.id).collect();
        let prs = if ids.is_empty() {
            std::collections::HashMap::new()
        } else {
            crate::store::current_by_task(&self.store.task_prs(&ids).await?)
        };
        Ok(on
            .into_iter()
            .map(|t| {
                let stages_enabled = enabled[&t.project_id].clone();
                (
                    t.id,
                    DeliveryView {
                        stage: t.delivery_stage,
                        column: column(&stages_enabled, t.delivery_stage),
                        stages_enabled,
                        pr: prs.get(&t.id).cloned(),
                        timeline: Vec::new(),
                    },
                )
            })
            .collect())
    }

    /// The task, which must be `delivering`.
    async fn delivering(&self, task: TaskId) -> Result<Task, DeliveryError> {
        let current = self
            .store
            .get_task(task)
            .await?
            .ok_or(TaskError::NotFound)?;
        if current.status == TaskStatus::Delivering {
            Ok(current)
        } else {
            Err(DeliveryError::NotDelivering)
        }
    }
}

fn signal_kind(stage: DeliveryStage) -> SignalKind {
    match stage {
        DeliveryStage::InPr => SignalKind::Pr,
        DeliveryStage::Merged => SignalKind::Merged,
        DeliveryStage::Released => SignalKind::Released,
        DeliveryStage::Deployed => SignalKind::Deployed,
    }
}
