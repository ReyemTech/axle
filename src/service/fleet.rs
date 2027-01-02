//! Fleets (plan `2026-12-21-fleets-2-run-queue-and-node.md` §5.3): queueing a task on the
//! fleet, the node protocol behind `/v1/fleet/*`, settling a run that ended, the per-run
//! GitHub token, and the scheduler's pass.

use std::sync::Arc;

use secrecy::ExposeSecret;
use time::{Duration, OffsetDateTime};

use crate::clock::Clock;
use crate::delivery::github::credentials::SecretToken;
use crate::delivery::github::resolver::CredentialResolver;
use crate::delivery::seal::{self, SecretKey};
use crate::domain::{
    FleetNodeId, FleetRunId, PlanState, Task, TaskId, TaskStatus, TokenId, short_id,
};
use crate::events::{Event, EventBus};
use crate::service::auth::{self, AuthError};
use crate::service::capacity;
use crate::service::fleet_credentials::{VaultBindings, harness_ready, on_api_key};
use crate::service::settings::effective;
use crate::service::tasks::TaskService;
use crate::shared::fleet as wire;
use crate::shared::links::{RepoRef, is_github_key};
use crate::store::{
    ClaimOffer, FleetNode, FleetRun, HeartbeatReport, LOG_CAP_BYTES, NewRun, NodeStatus,
    QueueRefusal, RUN_TOKEN_GRACE, RunFilter, RunFinish, RunGithubToken, RunOutcome, RunPurpose,
    RunStatus, Store, StoreError, run_short,
};

/// A cached run token is handed out again only while it has this much life left.
const GIT_TOKEN_FRESH: Duration = Duration::minutes(5);
/// Log lines one prune batch deletes.
const PRUNE_BATCH: u32 = 1000;

#[derive(Debug, thiserror::Error)]
pub enum FleetError {
    #[error("No such task.")]
    NoTask,
    #[error("No such run.")]
    NoRun,
    #[error("{0}")]
    Refused(String),
    /// The run ended, or the caller's epoch is not the live claim's (409 `run_lost`).
    #[error("the run is no longer live")]
    RunLost,
    /// No per-run App token: the node uses the machine's own GitHub credentials.
    #[error("{0}")]
    NoApp(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Auth(#[from] AuthError),
}

#[derive(Clone)]
pub struct FleetService {
    pub(super) store: Arc<dyn Store>,
    pub(super) clock: Arc<dyn Clock>,
    bus: EventBus,
    tasks: Arc<TaskService>,
    credentials: Option<Arc<CredentialResolver>>,
    pub(super) secret_key: Option<SecretKey>,
    /// The fleet policy's limits (`FleetPolicy`); no limits by default.
    lifecycle: Arc<crate::service::lifecycle::Lifecycle>,
}

/// A harness's name in words.
pub fn harness_name(h: &str) -> &str {
    match h {
        "claude-code" => "Claude Code",
        "codex" => "Codex",
        other => other,
    }
}

/// A run's status as a signal aspect and its word.
pub fn run_state(s: RunStatus) -> (&'static str, &'static str) {
    match s {
        RunStatus::Queued => ("queued", "Queued"),
        RunStatus::Claimed => ("live", "Claimed"),
        RunStatus::Preparing => ("live", "Preparing"),
        RunStatus::Running => ("live", "Running"),
        RunStatus::Finished => ("done", "Finished"),
        RunStatus::Failed => ("blocked", "Failed"),
        RunStatus::Lost => ("blocked", "Lost: its node went quiet"),
        RunStatus::Cancelled => ("cancelled", "Cancelled"),
        RunStatus::TimedOut => ("blocked", "Timed out"),
    }
}

/// Why a queued run waits, from the nodes as they are (`Need::RunUnclaimed`).
pub fn unclaimed_reason(
    run: &FleetRun,
    nodes: &[FleetNode],
    vault: &VaultBindings,
    now: OffsetDateTime,
) -> String {
    let live: Vec<&FleetNode> = nodes
        .iter()
        .filter(|n| n.status != NodeStatus::Removed && run.placeable_on(n))
        .collect();
    if let Some(selector) = run.selector()
        && live.is_empty()
    {
        return format!("No node matches its selector ({selector})");
    }
    let harness = harness_name(&run.harness);
    if !live.iter().any(|n| n.online(now)) {
        return "No node is online".to_string();
    }
    let offering: Vec<&&FleetNode> = live
        .iter()
        .filter(|n| n.harnesses.iter().any(|h| h.name == run.harness))
        .collect();
    if offering.is_empty() {
        return format!("No node offers {harness}");
    }
    if offering.iter().all(|n| n.status == NodeStatus::Draining) {
        return format!("Every node that offers {harness} is draining");
    }
    let ready = |n: &FleetNode| {
        n.harnesses
            .iter()
            .any(|h| h.name == run.harness && harness_ready(n.id, h, vault))
    };
    // Kubernetes nodes cannot sign in: when only they offer it, ask for a key alone.
    let keys_only = offering.iter().all(|n| n.is_k8s());
    if !offering.iter().any(|n| ready(n)) {
        if keys_only {
            return format!(
                "{harness} needs an API key on every node that offers it: Bind an API key to \
                 it in Provider API credentials on the Fleet page"
            );
        }
        return format!("{harness} needs sign-in or an API key on every node that offers it");
    }
    if !offering.iter().any(|n| n.online(now)) {
        return format!("No node that offers {harness} is online");
    }
    // Each condition holds on some node, but maybe not all on one.
    let eligible = offering
        .iter()
        .any(|n| n.online(now) && n.status == NodeStatus::Active && ready(n));
    if !eligible {
        if keys_only {
            return format!(
                "No node that offers {harness} is online, taking runs and on an API key"
            );
        }
        return format!(
            "No node that offers {harness} is online, taking runs and signed in or on an API key"
        );
    }
    "Every node that offers it is busy".to_string()
}

/// The outcome of a run that ended, from its task as read after it ended (plan §5.3).
pub fn outcome_of(run: &FleetRun, task: Option<&Task>) -> RunOutcome {
    let Some(t) = task else {
        return RunOutcome::Released;
    };
    if matches!(
        t.status,
        TaskStatus::Review | TaskStatus::Delivering | TaskStatus::Done
    ) {
        return RunOutcome::Completed;
    }
    let Some(session) = run.session_id else {
        // The harness never started a session: the task was never the run's.
        return RunOutcome::NoProgress;
    };
    if t.owner_session_id != Some(session) {
        return RunOutcome::Released;
    }
    match t.status {
        TaskStatus::Planning if t.plan_state == PlanState::Submitted => RunOutcome::PlanSubmitted,
        TaskStatus::Blocked => RunOutcome::Blocked,
        _ => RunOutcome::NoProgress,
    }
}

/// The fixed prompt a run's harness starts with (spec, "The fixed prompt"), with the
/// follow-up and retry lines when they apply. It holds no secret.
pub fn run_prompt(
    node: &str,
    task: &Task,
    project_key: &str,
    purpose: RunPurpose,
    previous_branch: Option<&str>,
) -> String {
    let short = short_id(task.id);
    let mut p = format!(
        "[axl fleet] Axle started this session on {node} to work task {id} in {project_key}. \
         Nobody is watching this terminal.\n\
         Next: call task_claim with id {id} and the paths you expect to touch, read the task \
         and its newest thread posts, and do the work under your Axle rules: a worktree on a \
         branch named {short}, a PR reported with task_update, then task_complete with \
         evidence. If the task needs a plan, submit it with task_propose_plan and stop. If you \
         need the human or an outside dependency to progress, block the task with task_update \
         (waiting_on and what would unblock it) and stop. Never block to hold a claim; a running \
         subagent or open PR keeps it.\n\
         Do not wait for input. When you stop, this run ends.",
        id = task.id,
    );
    if purpose == RunPurpose::Followup {
        p.push_str(
            "\nThis is a follow-up run: the task is held by an earlier fleet run that ended; \
             claim it to take it over and pick up where it stands.",
        );
    }
    if let Some(branch) = previous_branch {
        p.push_str(&format!(
            "\nA previous run pushed `{branch}`; continue from it."
        ));
    }
    p
}

/// `node`'s account readings: those reported under its own name and under its runs' slot
/// hosts, `<node>.f<slot>` (`node::exec::run_env` sets `AXL_HOST` so).
pub async fn node_limits(
    store: &dyn Store,
    node: &str,
) -> Result<Vec<crate::store::AccountLimit>, StoreError> {
    let mut rows = store.account_limits(Some(node)).await?;
    rows.extend(
        store
            .account_limits(None)
            .await?
            .into_iter()
            .filter(|l| is_slot_host(&l.key.host, node)),
    );
    Ok(rows)
}

/// Whether `host` is `<node>.f<digits>`.
fn is_slot_host(host: &str, node: &str) -> bool {
    host.strip_prefix(node)
        .and_then(|r| r.strip_prefix(".f"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The fleet run whose session holds `task` (plan §13, PR 1b): the task is `claimed`,
/// `planning`, `blocked`, `review` or `delivering` under a session a run of it bound. `None`
/// for a task an agent or nobody holds.
pub async fn holding_run(store: &dyn Store, task: &Task) -> Result<Option<FleetRun>, StoreError> {
    let Some(session) = task.owner_session_id else {
        return Ok(None);
    };
    if !matches!(
        task.status,
        TaskStatus::Claimed
            | TaskStatus::Planning
            | TaskStatus::Blocked
            | TaskStatus::Review
            | TaskStatus::Delivering
    ) {
        return Ok(None);
    }
    let runs = store
        .fleet_runs(&crate::store::RunFilter {
            task: Some(task.id),
            live_only: false,
            unsettled: false,
            ended_only: false,
            limit: 50,
        })
        .await?;
    Ok(runs.into_iter().find(|r| r.session_id == Some(session)))
}

/// Whether an active, online node that `task`'s project placement (`fleet.node`,
/// `fleet.labels`) admits offers `harness` ready (signed in or on a bound vault API key) at an
/// accepted version (the claim's own gate): an automatic follow-up run is queued only then (a
/// draining, removed, offline, unready, outdated or unmatched node would leave it waiting).
/// `key` is `AXL_SECRET_KEY`: without it no vault key counts.
pub async fn followup_offered(
    store: &dyn Store,
    task: &Task,
    harness: &str,
    now: time::OffsetDateTime,
    key: Option<&SecretKey>,
) -> Result<bool, StoreError> {
    let settings = effective(store, Some(task.project_id)).await?;
    let (node, labels) = (settings.fleet_node(), settings.fleet_labels());
    let vault = VaultBindings::usable(store, now, key).await?;
    Ok(store.fleet_nodes().await?.iter().any(|n| {
        n.status == crate::store::NodeStatus::Active
            && n.online(now)
            && crate::store::placeable(n, node.as_deref(), &labels)
            && n.harnesses.iter().any(|h| {
                h.name == harness
                    && harness_ready(n.id, h, &vault)
                    && wire::version_accepted(&h.name, &h.version)
            })
    }))
}

/// Queues an automatic `followup` run of `task` on `harness` (owner decision Q3): the store's
/// guarded insert admits it only while an ended run's session holds the task and no run of it
/// is live. The node's capacity is enforced at claim, so a full node leaves it queued. `id`
/// is the caller's (derived from the trigger), so queueing the same trigger again never
/// inserts a second run.
pub async fn queue_followup(
    store: &dyn Store,
    id: FleetRunId,
    task: &Task,
    harness: &str,
    now: time::OffsetDateTime,
) -> Result<Result<FleetRun, QueueRefusal>, StoreError> {
    let settings = effective(store, Some(task.project_id)).await?;
    store
        .fleet_queue_run(&NewRun {
            id,
            task: task.id,
            harness: harness.to_string(),
            purpose: RunPurpose::Followup,
            requested_by: "axle".to_string(),
            reason: "followup".to_string(),
            max_runtime_minutes: settings.fleet_max_runtime_minutes(),
            max_retries: settings.fleet_max_retries(),
            require_node: settings.fleet_node(),
            require_labels: settings.fleet_labels(),
            now,
            max_live: None,
            unreserved_only: false,
        })
        .await
}

/// Where a run may go: the node it must run on and the labels that node must carry. Empty
/// fields fall back to the project's settings.
#[derive(Debug, Clone, Default)]
pub struct Placement {
    pub node: Option<String>,
    pub labels: Vec<String>,
    /// Use the fields as they are, empty ones included (a retry keeps its run's selector).
    pub exact: bool,
}

impl Placement {
    /// The placement checked by the same rules as `fleet.node` and `fleet.labels`.
    fn checked(self) -> Result<Self, FleetError> {
        let check = |key: &str, v: serde_json::Value| {
            crate::settings::spec(key)
                .expect("a registered key")
                .validate(&v)
                .map_err(|why| FleetError::Refused(format!("The {key} selector {why}.")))
        };
        let node = match self.node {
            Some(n) => check("fleet.node", serde_json::json!(n))?
                .as_str()
                .filter(|n| !n.is_empty())
                .map(str::to_string),
            None => None,
        };
        let labels = serde_json::from_value(check("fleet.labels", serde_json::json!(self.labels))?)
            .unwrap_or_default();
        Ok(Self {
            node,
            labels,
            exact: self.exact,
        })
    }
}

/// `https://github.com/<owner>/<name>.git` for a `github.com/<owner>/<name>` project key.
fn repo_of(key: &str) -> Option<(RepoRef, String)> {
    let path = key.strip_prefix("github.com/")?;
    let repo = RepoRef::parse(path)?;
    Some((repo, format!("https://{key}.git")))
}

/// The AAD binding a sealed run token to its run.
fn token_aad(run: FleetRunId) -> Vec<u8> {
    format!("axl/fleet-github-token/v1|{run}").into_bytes()
}

impl FleetService {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        bus: EventBus,
        tasks: Arc<TaskService>,
        credentials: Option<Arc<CredentialResolver>>,
        secret_key: Option<SecretKey>,
    ) -> Self {
        Self {
            store,
            clock,
            bus,
            tasks,
            credentials,
            secret_key,
            lifecycle: Arc::default(),
        }
    }

    /// Reads the fleet's tier limits through `lifecycle`'s fleet policy.
    pub fn with_lifecycle(mut self, lifecycle: Arc<crate::service::lifecycle::Lifecycle>) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    async fn hint(
        &self,
        kind: &str,
        node: Option<FleetNodeId>,
        run: Option<FleetRunId>,
        task: Option<TaskId>,
    ) {
        self.bus
            .emit(Event::FleetHint {
                fleet_hint: kind.to_string(),
                node,
                run,
                task,
                drain: None,
            })
            .await;
    }

    /// `request_run_placed` with the project's own placement (`fleet.node`, `fleet.labels`).
    pub async fn request_run(
        &self,
        task: TaskId,
        harness: Option<&str>,
        requested_by: &str,
    ) -> Result<FleetRun, FleetError> {
        self.request_run_placed(task, harness, Placement::default(), requested_by)
            .await
    }

    /// Queues task `task` on the fleet (**Run on fleet**). Only a GitHub project's task
    /// runs on a fleet; `harness` defaults to the project's `fleet.default_harness`. A task
    /// held by the session of an ended run of it queues a `followup` run that takes it over.
    /// `placement`'s node and labels each win over the project's `fleet.node` and
    /// `fleet.labels`; left empty, the project's apply.
    pub async fn request_run_placed(
        &self,
        task: TaskId,
        harness: Option<&str>,
        placement: Placement,
        requested_by: &str,
    ) -> Result<FleetRun, FleetError> {
        self.request_run_placed_with_dispatch(task, harness, placement, requested_by, None)
            .await
    }

    /// Queues an explicitly selected operator fleet target and completes its idempotency row
    /// in the same transaction as the run insert.
    pub async fn request_operator_run_placed(
        &self,
        task: TaskId,
        harness: &str,
        placement: Placement,
        requested_by: &str,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> Result<FleetRun, FleetError> {
        self.request_run_placed_with_dispatch(
            task,
            Some(harness),
            placement,
            requested_by,
            Some((token, request_id)),
        )
        .await
    }

    async fn request_run_placed_with_dispatch(
        &self,
        task: TaskId,
        harness: Option<&str>,
        placement: Placement,
        requested_by: &str,
        dispatch: Option<(TokenId, uuid::Uuid)>,
    ) -> Result<FleetRun, FleetError> {
        let placement = placement.checked()?;
        let t = self.store.get_task(task).await?.ok_or(FleetError::NoTask)?;
        let project = self
            .store
            .get_project(t.project_id)
            .await?
            .ok_or(FleetError::NoTask)?;
        if !is_github_key(&project.key) {
            return Err(FleetError::Refused(
                "Local projects cannot run on a fleet: the node clones the repository from \
                 GitHub."
                    .into(),
            ));
        }
        let settings = effective(&*self.store, Some(t.project_id)).await?;
        let harness = harness
            .map(str::to_string)
            .unwrap_or_else(|| settings.fleet_default_harness());
        if !wire::HARNESSES.contains(&harness.as_str()) {
            return Err(FleetError::Refused(format!(
                "A fleet runs {} only, not {harness}.",
                wire::HARNESSES.join(" and ")
            )));
        }
        let held = t.owner_session_id.is_some()
            && matches!(
                t.status,
                TaskStatus::Claimed
                    | TaskStatus::Planning
                    | TaskStatus::Blocked
                    | TaskStatus::Review
                    | TaskStatus::Delivering
            );
        let purpose = if held {
            RunPurpose::Followup
        } else if t.needs_plan() {
            RunPurpose::Plan
        } else {
            RunPurpose::Work
        };
        let run = NewRun {
            id: FleetRunId::new(),
            task,
            harness,
            purpose,
            requested_by: requested_by.to_string(),
            reason: "manual".to_string(),
            max_runtime_minutes: settings.fleet_max_runtime_minutes(),
            max_retries: settings.fleet_max_retries(),
            require_node: match placement.exact {
                true => placement.node,
                false => placement.node.or_else(|| settings.fleet_node()),
            },
            require_labels: if placement.labels.is_empty() && !placement.exact {
                settings.fleet_labels()
            } else {
                placement.labels
            },
            now: self.clock.now(),
            max_live: None,
            unreserved_only: false,
        };
        let queued = match dispatch {
            Some((token, request_id)) => {
                self.store
                    .fleet_queue_operator_run(&run, token, request_id)
                    .await?
            }
            None => self.store.fleet_queue_run(&run).await?,
        };
        match queued {
            Ok(queued) => {
                self.hint("run_queued", None, Some(queued.id), None).await;
                Ok(queued)
            }
            Err(QueueRefusal::NoTask) => Err(FleetError::NoTask),
            Err(QueueRefusal::AlreadyLive(live)) => Err(FleetError::Refused(format!(
                "The task already has a live fleet run ({}).",
                run_short(live)
            ))),
            Err(QueueRefusal::Limit(max)) => Err(FleetError::Refused(format!(
                "The fleet's limit of {max} live runs is reached."
            ))),
            Err(QueueRefusal::NotEligible(status)) => Err(FleetError::Refused(format!(
                "A {status} task held by an agent cannot run on the fleet; release it first."
            ))),
        }
    }

    /// Atomically starts a backlog task and queues its explicit fleet destination. Only the
    /// durable run assignment is synchronous; fleet admission after queueing remains async.
    pub async fn start_backlog_and_request_run(
        &self,
        task: TaskId,
        harness: &str,
        placement: Placement,
        requested_by: &str,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> Result<FleetRun, FleetError> {
        let placement = placement.checked()?;
        let t = self.store.get_task(task).await?.ok_or(FleetError::NoTask)?;
        let project = self
            .store
            .get_project(t.project_id)
            .await?
            .ok_or(FleetError::NoTask)?;
        if !is_github_key(&project.key) {
            return Err(FleetError::Refused(
                "Local projects cannot run on a fleet: the node clones the repository from GitHub."
                    .into(),
            ));
        }
        if !wire::HARNESSES.contains(&harness) {
            return Err(FleetError::Refused(format!(
                "A fleet runs {} only, not {harness}.",
                wire::HARNESSES.join(" and ")
            )));
        }
        let settings = effective(&*self.store, Some(t.project_id)).await?;
        let purpose = if t.needs_plan() {
            RunPurpose::Plan
        } else {
            RunPurpose::Work
        };
        let run = NewRun {
            id: FleetRunId::new(),
            task,
            harness: harness.to_string(),
            purpose,
            requested_by: requested_by.to_string(),
            reason: "manual".into(),
            max_runtime_minutes: settings.fleet_max_runtime_minutes(),
            max_retries: settings.fleet_max_retries(),
            require_node: if placement.exact {
                placement.node
            } else {
                placement.node.or_else(|| settings.fleet_node())
            },
            require_labels: if placement.labels.is_empty() && !placement.exact {
                settings.fleet_labels()
            } else {
                placement.labels
            },
            now: self.clock.now(),
            max_live: None,
            unreserved_only: false,
        };
        self.tasks
            .start_and_assign(
                task,
                &crate::store::BacklogDispatchAssignment::Fleet {
                    run: run.clone(),
                    token,
                    request_id,
                },
            )
            .await
            .map_err(|error| FleetError::Refused(error.to_string()))?;
        let queued = self
            .store
            .fleet_run(run.id)
            .await?
            .ok_or(FleetError::NoRun)?;
        self.hint("run_queued", None, Some(queued.id), None).await;
        Ok(queued)
    }

    /// Cancels a live run (the human's **Cancel run**); `None` when it was not live.
    pub async fn cancel_run(
        &self,
        run: FleetRunId,
        by: &str,
    ) -> Result<Option<FleetRun>, FleetError> {
        let Some(ended) = self.store.fleet_cancel(run, by, self.clock.now()).await? else {
            return Ok(None);
        };
        self.hint("run_cancel", ended.node_id, Some(ended.id), None)
            .await;
        self.settle(&ended).await?;
        Ok(Some(ended))
    }

    /// The node a node token belongs to (a removed node's token is revoked already).
    pub async fn node_of(&self, token: TokenId) -> Result<Option<FleetNode>, FleetError> {
        Ok(self.store.fleet_node_by_token(token).await?)
    }

    /// The run `run` when `token` is its run token; `NoRun` otherwise (another run's token
    /// learns nothing about it).
    pub async fn run_of(&self, token: TokenId, run: FleetRunId) -> Result<FleetRun, FleetError> {
        match self.store.fleet_run(run).await? {
            Some(r) if r.run_token_id == Some(token) => Ok(r),
            _ => Err(FleetError::NoRun),
        }
    }

    pub async fn heartbeat(
        &self,
        node: &FleetNode,
        hb: wire::Heartbeat,
    ) -> Result<wire::HeartbeatReply, FleetError> {
        let report = HeartbeatReport {
            harnesses: hb.harnesses,
            capacity: hb.capacity.min(64),
            labels: hb.labels,
            active: hb
                .active
                .iter()
                .map(|a| (FleetRunId::from(a.run), a.epoch))
                .collect(),
            version: hb.version,
            os: hb.os,
            arch: hb.arch,
            permission_profile: if hb.permission_profile == "full" {
                "full".into()
            } else {
                "sandboxed".into()
            },
            drain: hb.drain,
            now: self.clock.now(),
        };
        let out = self
            .store
            .fleet_heartbeat(node.id, &report)
            .await?
            .ok_or(FleetError::NoRun)?;
        let owner = effective(&*self.store, None).await?;
        Ok(wire::HeartbeatReply {
            drain: out.drain,
            cancel: out.cancel.iter().map(|r| r.as_uuid()).collect(),
            keep_workdir_hours: owner.fleet_keep_workdir_hours(),
            log_cap_bytes: LOG_CAP_BYTES as u64,
        })
    }

    /// Claims the next queued run for `node`; `None` when there is nothing it can take.
    pub async fn claim(
        &self,
        node: &FleetNode,
        req: &wire::ClaimRequest,
    ) -> Result<Option<wire::ClaimedRun>, FleetError> {
        // A harness signed out on the node still runs on a vault API key bound to it.
        let vault = if req.harnesses.iter().all(|h| h.signed_in()) {
            VaultBindings::default()
        } else {
            VaultBindings::usable(&*self.store, self.clock.now(), self.secret_key.as_ref()).await?
        };
        let offered: Vec<String> = req
            .harnesses
            .iter()
            .filter(|h| {
                harness_ready(node.id, h, &vault)
                    && wire::HARNESSES.contains(&h.name.as_str())
                    && wire::version_accepted(&h.name, &h.version)
            })
            .map(|h| h.name.clone())
            .collect();
        if offered.is_empty() || req.free == 0 {
            return Ok(None);
        }
        // Autonomy's subscription gate, on the claiming node's own account readings (owner
        // level `work.autonomy_limit_percent`): a held harness takes no autonomous run. One
        // running on a vault API key does not spend the subscription, so it is never held.
        let now = self.clock.now();
        let limit_percent = effective(&*self.store, None)
            .await?
            .autonomy()
            .limit_percent;
        let readings = node_limits(&*self.store, &node.name).await?;
        let held_autonomy = offered
            .iter()
            .filter(|h| {
                if req
                    .harnesses
                    .iter()
                    .any(|o| &o.name == *h && on_api_key(node.id, o, &vault))
                {
                    return false;
                }
                // Judged on the account the node's next run launches with (its claim offer).
                let account_ref = req
                    .harnesses
                    .iter()
                    .find(|o| &o.name == *h)
                    .and_then(|o| o.account_ref.as_deref());
                capacity::over_limit(
                    capacity::offer_headroom(&readings, h, account_ref, now),
                    limit_percent,
                )
            })
            .cloned()
            .collect();
        let (plaintext, hash) = auth::mint()?;
        let offer = ClaimOffer {
            harnesses: offered,
            token_id: TokenId::new(),
            token_hash: hash,
            now,
            max_running: self.lifecycle.fleet_limits(None).max_concurrent_runs,
            held_autonomy,
        };
        let Some(run) = self.store.fleet_claim(node.id, &offer).await? else {
            return Ok(None);
        };
        let task = self
            .store
            .get_task(run.task_id)
            .await?
            .ok_or(FleetError::NoTask)?;
        let project = self
            .store
            .get_project(run.project_id)
            .await?
            .ok_or(FleetError::NoTask)?;
        let previous_branch = match run.retry_of {
            Some(prev) => self.store.fleet_run(prev).await?.and_then(|p| p.branch),
            None => None,
        };
        let repo_url = repo_of(&project.key)
            .map(|(_, url)| url)
            .unwrap_or_default();
        let deadline = run.deadline_at.unwrap_or(offer.now);
        Ok(Some(wire::ClaimedRun {
            run: run.id.as_uuid(),
            epoch: run.lease_epoch,
            token: plaintext,
            expires_at: deadline + RUN_TOKEN_GRACE,
            task: task.id.as_uuid(),
            short: short_id(task.id),
            project_key: project.key.clone(),
            repo_url,
            base_branch: None,
            harness: run.harness.clone(),
            purpose: run.purpose.as_str().to_string(),
            slot: run.slot.unwrap_or(1),
            prompt: run_prompt(
                &node.name,
                &task,
                &project.key,
                run.purpose,
                previous_branch.as_deref(),
            ),
        }))
    }

    /// `preparing`; `RunLost` when the run is not live at `epoch`.
    pub async fn phase(
        &self,
        run: &FleetRun,
        epoch: i64,
        report: &wire::PhaseReport,
    ) -> Result<(), FleetError> {
        if report.phase != RunStatus::Preparing.as_str() {
            return Err(FleetError::Refused(
                "only `preparing` is reported; a run turns running when its session starts".into(),
            ));
        }
        let detail = report.detail.as_deref().map(|d| cut(d, 500));
        if self
            .store
            .fleet_phase(run.id, epoch, detail, self.clock.now())
            .await?
        {
            Ok(())
        } else {
            Err(FleetError::RunLost)
        }
    }

    pub async fn log(
        &self,
        run: &FleetRun,
        epoch: i64,
        upload: &wire::LogUpload,
    ) -> Result<wire::LogReply, FleetError> {
        let done = self
            .store
            .fleet_append_log(
                run.id,
                epoch,
                &upload.chunks,
                LOG_CAP_BYTES,
                self.clock.now(),
            )
            .await?
            .ok_or(FleetError::RunLost)?;
        Ok(wire::LogReply {
            accepted: done.accepted,
            capped: done.capped,
        })
    }

    /// Ends the run as the node reports it, then settles it.
    pub async fn finish(
        &self,
        run: &FleetRun,
        epoch: i64,
        report: wire::FinishReport,
    ) -> Result<FleetRun, FleetError> {
        let finish = RunFinish {
            exit_code: report.exit_code,
            summary: report.summary.map(|s| cut(&s, 4000).to_string()),
            branch: report.branch,
            head_sha: report.head_sha,
            error: report.error.map(|s| cut(&s, 2000).to_string()),
            log_tail: report.log_tail,
            auth_failed: report.auth_failed,
            now: self.clock.now(),
        };
        let ended = self
            .store
            .fleet_finish(run.id, epoch, &finish)
            .await?
            .ok_or(FleetError::RunLost)?;
        self.settle(&ended).await?;
        Ok(ended)
    }

    /// Settles a run that ended (plan §5.3): records its outcome from the task's state, and
    /// only for `no_progress` gives the task back while the run's session still holds it.
    /// Then revokes ended runs' GitHub tokens.
    pub async fn settle(&self, run: &FleetRun) -> Result<RunOutcome, FleetError> {
        let task = self.store.get_task(run.task_id).await?;
        let outcome = outcome_of(run, task.as_ref());
        // The release before the outcome: a release that fails leaves the run unsettled,
        // and the scheduler's pass settles it again (`RunFilter::unsettled`).
        if outcome == RunOutcome::NoProgress
            && let Some(session) = run.session_id
        {
            self.tasks
                .release_after_run(run.task_id, session, &run_short(run.id))
                .await
                .map_err(|e| {
                    FleetError::Refused(format!(
                        "releasing task {} after {}: {e}",
                        run.task_id, run.id
                    ))
                })?;
        }
        self.store
            .fleet_set_outcome(run.id, outcome, self.clock.now())
            .await?;
        self.revoke_github_tokens().await;
        Ok(outcome)
    }

    /// A GitHub token for the run's git and `gh` (plan §6): its newest sealed token with
    /// life left, else a fresh one narrowed to the repository. `NoApp` with the reason when
    /// there is no App token to give: the node then uses the machine's own credentials.
    pub async fn git_token(&self, run: &FleetRun) -> Result<wire::GitToken, FleetError> {
        let Some(resolver) = &self.credentials else {
            return Err(FleetError::NoApp(
                "this server has no GitHub App configured".into(),
            ));
        };
        let Some(key) = &self.secret_key else {
            return Err(FleetError::NoApp(
                "AXL_SECRET_KEY is not set, so a run's App token could not be revoked after a \
                 restart"
                    .into(),
            ));
        };
        let now = self.clock.now();
        if let Some(row) = self
            .store
            .fleet_github_token(run.id, now + GIT_TOKEN_FRESH)
            .await?
            && let Ok(plain) =
                seal::open_credential(key, &token_aad(run.id), &row.sealed, &row.key_id)
        {
            return Ok(wire::GitToken {
                token: plain.expose_secret().to_string(),
                expires_at: row.expires_at,
            });
        }
        let project = self
            .store
            .get_project(run.project_id)
            .await?
            .ok_or(FleetError::NoTask)?;
        let Some((repo, _)) = repo_of(&project.key) else {
            return Err(FleetError::NoApp(format!(
                "{} is not a GitHub repository",
                project.key
            )));
        };
        let minted = resolver
            .mint_for_run(&repo)
            .await
            .map_err(FleetError::NoApp)?;
        let plain = minted.token.expose().to_string();
        let sealed = seal::seal_credential(key, &token_aad(run.id), &plain);
        // Stored only while the run is still live at its epoch: a run that ended while the
        // token was being minted gets nothing, and the token is revoked at once.
        let stored = self
            .store
            .fleet_put_github_token(
                &RunGithubToken {
                    id: uuid::Uuid::now_v7(),
                    run_id: run.id,
                    sealed: sealed.sealed,
                    key_id: sealed.key_id,
                    expires_at: minted.expires_at,
                },
                run.lease_epoch,
                now,
            )
            .await?;
        if !stored {
            if let Err(e) = resolver.revoke_run_token(&minted.token).await {
                eprintln!(
                    "axl: fleet: revoking a GitHub token of ended {}: {e}",
                    run.id
                );
            }
            return Err(FleetError::RunLost);
        }
        Ok(wire::GitToken {
            token: plain,
            expires_at: minted.expires_at,
        })
    }

    /// Revokes, at GitHub, the unrevoked tokens of runs that ended (an expired one is only
    /// marked). A token that could not be revoked stays for the next pass.
    pub async fn revoke_github_tokens(&self) {
        let now = self.clock.now();
        let rows = match self.store.fleet_github_tokens_to_revoke(now).await {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!("axl: fleet: listing run GitHub tokens: {e}");
                return;
            }
        };
        for row in rows {
            // A live token is marked revoked only once GitHub took it back; one this process
            // cannot revoke (no resolver or key, or it does not open) stays pending until it
            // expires, so restoring the configuration still revokes it.
            if row.expires_at > now {
                let (Some(resolver), Some(key)) = (&self.credentials, &self.secret_key) else {
                    continue;
                };
                let plain = match seal::open_credential(
                    key,
                    &token_aad(row.run_id),
                    &row.sealed,
                    &row.key_id,
                ) {
                    Ok(plain) => plain,
                    Err(e) => {
                        eprintln!("axl: fleet: opening a GitHub token of {}: {e}", row.run_id);
                        continue;
                    }
                };
                if let Err(e) = resolver
                    .revoke_run_token(&SecretToken::new(plain.expose_secret().to_string()))
                    .await
                {
                    eprintln!("axl: fleet: revoking a GitHub token of {}: {e}", row.run_id);
                    continue;
                }
            }
            if let Err(e) = self
                .store
                .fleet_mark_github_token_revoked(row.id, now)
                .await
            {
                eprintln!("axl: fleet: marking a GitHub token revoked: {e}");
            }
        }
    }

    /// The scheduler's pass (plan §5.4): ends lapsed and overdue runs and settles them,
    /// tells nodes to kill timed-out runs and that retries wait, revokes ended runs' GitHub
    /// tokens, and with `prune` deletes logs past `fleet.log_retention_days`. Every write is
    /// guarded, so workers running it together change each run once.
    pub async fn pass(&self, prune: bool) -> Result<(), FleetError> {
        let now = self.clock.now();
        for expired in self.store.fleet_expire(now).await? {
            if expired.run.status == RunStatus::TimedOut {
                self.hint(
                    "run_cancel",
                    expired.run.node_id,
                    Some(expired.run.id),
                    None,
                )
                .await;
            }
            if let Err(e) = self.settle(&expired.run).await {
                eprintln!("axl: fleet: settling {}: {e}", expired.run.id);
            }
            if let Some(retry) = &expired.retry {
                self.hint("run_queued", None, Some(retry.id), None).await;
            }
        }
        // Runs that ended but whose settlement failed or was cut short (a restart between
        // `finish` and its settlement): settle them again.
        let unsettled = self
            .store
            .fleet_runs(&RunFilter {
                unsettled: true,
                ended_only: false,
                limit: 100,
                ..RunFilter::default()
            })
            .await?;
        for run in unsettled {
            if let Err(e) = self.settle(&run).await {
                eprintln!("axl: fleet: settling {}: {e}", run.id);
            }
        }
        self.revoke_github_tokens().await;
        if prune {
            let days = effective(&*self.store, None)
                .await?
                .fleet_log_retention_days();
            let before = now - Duration::days(i64::from(days));
            while self.store.fleet_prune_logs(before, PRUNE_BATCH).await? == u64::from(PRUNE_BATCH)
            {
            }
        }
        Ok(())
    }
}

/// `s` cut to at most `max` bytes on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_urls_come_from_github_keys() {
        let (repo, url) = repo_of("github.com/acme/platform").unwrap();
        assert_eq!(repo.to_string(), "acme/platform");
        assert_eq!(url, "https://github.com/acme/platform.git");
        assert!(repo_of("local/mac/folder").is_none());
    }

    #[test]
    fn slot_hosts_are_anchored() {
        assert!(is_slot_host("mac.f1", "mac"));
        assert!(is_slot_host("mac.f12", "mac"));
        for host in [
            "mac",
            "mac.f",
            "mac.fx",
            "mac.f1x",
            "macmini.f1",
            "xmac.f1",
            "mac.g1",
        ] {
            assert!(!is_slot_host(host, "mac"), "{host}");
        }
    }
}
