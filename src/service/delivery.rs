//! Delivery: the project's stage settings, PR links, and the human's stage moves.
//!
//! Business rules live in the store's guarded writes and in `crate::delivery`; this layer
//! validates input, checks who may do what, explains a refusal, and publishes the changes.

pub mod auto_complete;
pub mod conflict;
pub mod engine_effects;
pub mod github;
pub mod hooks;
pub mod landing;
pub mod merge;
pub mod review_rounds;
pub mod signals;

use std::sync::Arc;

use uuid::Uuid;

use time::Duration;

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::delivery::links::{PrUrl, parse_pr_url};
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
    /// Serializes submissions for the same task on the single server replica.
    merge_locks: [tokio::sync::Mutex<()>; 32],
    /// The request path's renewal throttle, reset for a session a change hands a lease.
    throttle: Option<Arc<crate::service::throttle::SessionThrottle>>,
    /// Which system acts for each delivery rule (`delivery::engine::owners`), shared with the
    /// engine.
    cutover: Arc<crate::delivery::engine::owners::Cutover>,
}

impl DeliveryService {
    /// A service with the default lease TTL and presence window (see `ServerConfig`).
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self {
            store,
            clock,
            events: None,
            wake: None,
            throttle: None,
            lease_ttl: Duration::minutes(15),
            presence_stale: Duration::seconds(90),
            secret_key: None,
            base_url: None,
            merge_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            cutover: Arc::new(crate::delivery::engine::owners::Cutover::default()),
        }
    }

    /// A service that unblocks waiting tasks with the server's lease TTL and presence window,
    /// exactly as `TaskService::from_config` does.
    pub fn from_config(store: Arc<dyn Store>, clock: Arc<dyn Clock>, cfg: &ServerConfig) -> Self {
        Self {
            lease_ttl: cfg.lease_ttl,
            presence_stale: cfg.presence_stale,
            secret_key: cfg.secret_key.clone(),
            base_url: cfg.advertised_url(None).ok(),
            cutover: Arc::new(crate::delivery::engine::owners::Cutover::new(
                cfg.engine_rules_force_poller,
            )),
            ..Self::new(store, clock)
        }
    }

    /// How a task that delivery finished unblocks its dependents (as `TaskService`'s rule).
    fn unblock_rule(&self) -> UnblockRule {
        UnblockRule {
            live_since: self.clock.now() - self.presence_stale,
            default_ttl: self.lease_ttl,
        }
    }

    /// Publishes the tasks a committed write unblocked, as `TaskService` does after a `done`.
    async fn publish_unblocked(&self, unblocked: &[Unblocked]) {
        self.notifier().unblocked(unblocked).await;
    }

    /// The rule-owner lookup the old poller and the engine share.
    /// The store this service writes.
    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    pub fn cutover(&self) -> &Arc<crate::delivery::engine::owners::Cutover> {
        &self.cutover
    }

    /// Uses `cutover` as the rule-owner lookup.
    pub fn with_cutover(mut self, cutover: Arc<crate::delivery::engine::owners::Cutover>) -> Self {
        self.cutover = cutover;
        self
    }

    /// Whether the old poller acts for `rule` in `project` (no settings read while the engine
    /// does not run). A read failure is an error, so neither system acts on it this time.
    pub async fn poller_acts(&self, project: ProjectId, rule: &str) -> Result<bool, DeliveryError> {
        Ok(self.cutover.owner_for(&*self.store, project, rule).await?
            == crate::delivery::engine::owners::Owner::Poller)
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

    fn notifier(&self) -> Notifier {
        Notifier::new(self.store.clone(), self.clock.clone(), self.events.clone())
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

    /// The project's settings: its stored row, or the defaults (no stages).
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
        let applied = self
            .store
            .set_project_delivery(&d, None, Some(self.unblock_rule()))
            .await?;
        self.notify_stages_applied(&applied).await;
        Ok(applied.moved)
    }

    /// Recomputes delivery completion using the current stages read inside the store write.
    /// Used by the GitHub poller to repair tasks left at their final stage across restarts.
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
        self.linked(outcome, req.pr.number).await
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
        if matches!(current.status, TaskStatus::Done | TaskStatus::Cancelled) {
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
        let pr = match parse_pr_url(raw_url, &project.key).map_err(DeliveryError::BadPrUrl)? {
            PrUrl::Github { repo, number, url } => NewTaskPr {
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

    /// `task_update { unlink_pr }`'s checks without a write (as `prepare_link`: the task is
    /// open, the caller is its creator or owner, the URL is a PR of the project's repo), and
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

    /// Announces a link the store made (`number` is the linked PR's) and turns a refusal
    /// into its error.
    pub async fn linked(
        &self,
        outcome: LinkOutcome,
        number: Option<i64>,
    ) -> Result<Task, DeliveryError> {
        let notifier = self.notifier();
        match outcome {
            LinkOutcome::Linked { task: t, .. } => {
                notifier.changed(&t, TaskEventKind::PrLinked).await;
                Ok(t)
            }
            LinkOutcome::Unchanged(t) => Ok(t),
            refused => Err(link_refused(refused, number)),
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
            TaskStatus::Done | TaskStatus::Cancelled => {
                Err(TaskError::Closed(current.status).into())
            }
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
