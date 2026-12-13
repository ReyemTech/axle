//! Autonomy: Axle keeps a project's agents working until its tasks are done (resume, pick
//! up, chain), inside the subscription gate, the API budget and every existing wake gate.
//! See `docs/superpowers/specs/2026-12-01-autonomy-design.md`.
//!
//! [`AutonomyService::status`] evaluates a project's mode, its gates, its API budget and each
//! live session's target check (machine busy limit, open subagents, then the spend gate:
//! the subscription limits of its account, or the API budget) from the store.
//! [`AutonomyService::tick`] acts on the same evaluation every [`rules::AUTONOMY_TICK`]:
//! the **resume** pass wakes an idle owner holding an unfinished task, with backoff, and
//! after K nudges without progress hands the task to the human. Everything is derived from
//! the store on each pass (wake log, history, usage, readings, settings), so a restart loses
//! nothing; holding writes nothing.
//!
//! New-task wakes (`WakeService::announce_new_task`) apply the same subscription gate through
//! `takes_new_work`: a session held at its limit is not offered new work.

pub mod limits;
pub mod rules;
pub mod summary;
pub mod text;

use crate::http::Shutdown;
use crate::service::tasks::TaskService;
use crate::service::wake::{NudgeOutcome, RouteOpts, RouteOutcome, WakeService};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use time::{Duration, OffsetDateTime};

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::domain::{
    Agent, Billing, Priority, ProjectId, Session, SessionId, Task, TaskStatus, TurnState, WakeKind,
    WakeOutcome, WakeTrigger,
};
use crate::service::settings::{self, AllEffective};
use crate::settings::{AutonomySettings, Effective};
use crate::store::{
    AccountKey, AccountLimit, AttemptQuery, Store, StoreResult, TaskFilter, UsageFilter, UsageGroup,
};

use limits::GateVerdict;

pub use rules::{Hold, Mode};

/// API-billed usage against a daily budget, in micro-dollars.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiBudget {
    pub spent_micros: f64,
    pub limit_micros: f64,
    /// API-billed records today with no price.
    pub unpriced: i64,
    /// The model of one of them, to name in the hold.
    pub unpriced_model: Option<String>,
}

impl ApiBudget {
    /// The budget is used up.
    pub fn reached(&self) -> bool {
        self.spent_micros >= self.limit_micros
    }
}

/// A task autonomy is nudging: nudge `nudge` of `of` went out, the next step is due at
/// `next_at`.
#[derive(Debug, Clone, PartialEq)]
pub struct Nudging {
    pub task: Task,
    pub nudge: u32,
    pub of: u32,
    pub next_at: Option<OffsetDateTime>,
    /// When the newest of those nudges went out.
    pub last: Option<OffsetDateTime>,
}

/// What autonomy would do for one project now, and why not.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectStatus {
    pub project: ProjectId,
    pub mode: Mode,
    /// Gates that hold every autonomous wake in the project: off, wake-ups paused, quiet
    /// hours.
    pub holds: Vec<Hold>,
    /// Gates that hold the project's API-key sessions only (the API budget, the owner-wide
    /// one, unpriced API usage). Subscription sessions are held by their account's limits
    /// instead.
    pub api_holds: Vec<Hold>,
    pub api_budget: ApiBudget,
    /// The owner-wide API budget, when `work.autonomy_daily_budget_all` sets one.
    pub api_budget_all: Option<ApiBudget>,
    pub nudging: Vec<Nudging>,
    /// Tasks autonomy stopped offering, with why (filled by the pickup pass).
    pub not_offered: Vec<(Task, String)>,
    /// One line per harness account the project's live sessions use.
    pub accounts: Vec<AccountStatus>,
    /// Each live session of the project and its spend gate.
    pub sessions: Vec<SessionGate>,
    /// `work.autonomy_limit_percent`: the share of a window that holds.
    pub limit_percent: u32,
}

/// One harness account and its subscription gate, for the project's limit.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountStatus {
    pub key: AccountKey,
    /// "Claude (mbp)".
    pub label: String,
    /// "Claude (mbp) 5h: 62% · week: 81% (resets Tue 09:00) — holding", or the hold
    /// sentence when there is no usable reading.
    pub line: String,
    pub verdict: GateVerdict,
    /// The project's live sessions on it.
    pub sessions: Vec<SessionId>,
    /// Its stored readings (every window, newest snapshot and older).
    pub limits: Vec<AccountLimit>,
}

/// Whether one live session may take an autonomous turn, by its billing.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionGate {
    pub session: SessionId,
    /// Its agent's machine.
    pub host: String,
    /// `<project>/<host>/<harness>`.
    pub who: String,
    pub billing: Billing,
    /// The account it resolves to, when its billing needs one.
    pub account: Option<AccountKey>,
    /// Its spend gate: the subscription limits of its account, or the API budget.
    pub verdict: GateVerdict,
    /// Whether an autonomous wake may go to it at all (every autonomous wake checks this):
    /// no subagent of it still open (a worker is never cut off; checked first, so the stop
    /// can read it), its machine under `work.max_parallel_builds` busy sessions, then its
    /// spend gate.
    pub target: GateVerdict,
}

/// The most open tasks pick up reads per project and pass.
const OPEN_TASKS_READ: u32 = 1000;
/// The most open tasks pick up offers per project and pass.
const OFFER_MAX: usize = 50;

/// What the target check reads about machines: busy sessions per host, the project's
/// limit, and the sessions with a subagent still open.
struct HostLoad {
    busy: HashMap<String, u32>,
    limit: u32,
    subagents: HashSet<SessionId>,
}

/// A session's account: its own, the only one seen for its host and harness, none, or
/// several (which holds).
enum Resolved {
    Account(AccountKey),
    None,
    Ambiguous(usize),
}

/// What one pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Resume nudges sent.
    pub nudged: u32,
    /// Tasks blocked on the human after K nudges without progress.
    pub blocked: u32,
    /// Open tasks routed (pick up and chain, a later release).
    pub routed: u32,
}

pub struct AutonomyService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    /// Sessions whose last heartbeat is older than this are not live.
    presence_stale: Duration,
    /// Wakes go through it; without it a pass does nothing.
    wake: Option<Arc<WakeService>>,
    /// The Axle block goes through it; without it a pass does nothing.
    tasks: Option<Arc<TaskService>>,
    /// One pass at a time: an overrunning pass makes the next one skip.
    pass: tokio::sync::Mutex<()>,
    /// When `account_limits` was last swept (once a day).
    swept: std::sync::Mutex<Option<OffsetDateTime>>,
    /// Each pass's holds and actions (`axl_autonomy_*`).
    metrics: Arc<crate::metrics::Metrics>,
    /// The kill switch's `SettingsChanged` goes out on it.
    events: Option<crate::events::EventBus>,
}

impl AutonomyService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, cfg: &ServerConfig) -> Self {
        Self {
            store,
            clock,
            presence_stale: cfg.presence_stale,
            wake: None,
            tasks: None,
            pass: tokio::sync::Mutex::new(()),
            swept: std::sync::Mutex::new(None),
            metrics: Arc::new(crate::metrics::Metrics::new()),
            events: None,
        }
    }

    /// Publishes the kill switch's setting change on `bus`.
    pub fn with_events(mut self, bus: crate::events::EventBus) -> Self {
        self.events = Some(bus);
        self
    }

    /// Reports each pass in `metrics` (a private registry otherwise).
    pub fn with_metrics(mut self, metrics: Arc<crate::metrics::Metrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Wakes go through `wake`.
    pub fn with_wake(mut self, wake: Arc<WakeService>) -> Self {
        self.wake = Some(wake);
        self
    }

    /// The Axle block goes through `tasks`.
    pub fn with_tasks(mut self, tasks: Arc<TaskService>) -> Self {
        self.tasks = Some(tasks);
        self
    }

    /// Runs `tick` every [`rules::AUTONOMY_TICK`] until `shutdown` fires; a failed pass is
    /// logged and the next one runs as usual.
    pub fn spawn_ticker(self: Arc<Self>, shutdown: Shutdown) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run_ticker(shutdown))
    }

    pub(crate) async fn run_ticker(self: Arc<Self>, shutdown: Shutdown) {
        let period = std::time::Duration::from_secs(
            u64::try_from(rules::AUTONOMY_TICK.whole_seconds()).unwrap_or(30),
        );
        let mut every = tokio::time::interval(period);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = every.tick() => {
                    if let Err(e) = self.tick().await {
                        eprintln!("axl: autonomy pass failed: {e}");
                    }
                }
                () = shutdown.wait() => break,
            }
        }
    }

    /// One autonomy pass: the daily sweep of old limit readings, then, for every project
    /// whose `work.autonomy` resumes and whose project gates (wake-ups paused, quiet hours)
    /// do not hold, the resume pass. A pass already running makes this one return at once.
    /// A pass that runs replaces `axl_autonomy_held_tasks` with its holds and adds its
    /// report to `axl_autonomy_actions_total`.
    pub async fn tick(&self) -> StoreResult<TickReport> {
        let Ok(_pass) = self.pass.try_lock() else {
            return Ok(TickReport::default());
        };
        let _timer = self.metrics.tick_timer(crate::metrics::TickLoop::Autonomy);
        let (Some(wake), Some(tasks)) = (self.wake.clone(), self.tasks.clone()) else {
            return Ok(TickReport::default());
        };
        let mut held = HashMap::new();
        let report = self.run_pass(&wake, &tasks, &mut held).await?;
        self.metrics.autonomy_held(&held);
        for (action, n) in [
            (crate::metrics::AutonomyAction::Nudged, report.nudged),
            (crate::metrics::AutonomyAction::Blocked, report.blocked),
            (crate::metrics::AutonomyAction::Routed, report.routed),
        ] {
            self.metrics.autonomy_actions(action, n);
        }
        Ok(report)
    }

    /// The body of [`Self::tick`], under its lock; `held` gathers the tasks each hold
    /// stopped (a project gate counts every task its resume pass would read).
    async fn run_pass(
        &self,
        wake: &WakeService,
        tasks: &TaskService,
        held: &mut HashMap<&'static str, u64>,
    ) -> StoreResult<TickReport> {
        let now = self.clock.now();
        self.sweep(now).await?;
        let all = settings::all_effective(&*self.store).await?;
        let paused = self.store.server_settings().await?.wake_paused;
        let mut report = TickReport::default();
        // Hidden and no-longer-visible projects are skipped, and so is every project with
        // nothing to resume or pick up, so hundreds of imported repositories cost the pass
        // three task reads, not a status evaluation each.
        let resuming: Vec<_> = self
            .store
            .list_projects()
            .await?
            .into_iter()
            .filter(|p| p.listed() && Mode::parse(all.get(Some(p.id)).autonomy().mode).resumes())
            .collect();
        let active = if resuming.is_empty() {
            HashSet::new()
        } else {
            self.active_projects().await?
        };
        for p in resuming.into_iter().filter(|p| active.contains(&p.id)) {
            let eff = all.get(Some(p.id));
            if paused {
                let n = self.resume_tasks(p.id).await?.len();
                count_held(held, &Hold::WakePaused, n);
                continue;
            }
            let status = self.status_with(p.id, &all, paused).await?;
            if let Some(hold) = status.holds.first() {
                let n = self.resume_tasks(p.id).await?.len();
                count_held(held, hold, n);
                continue;
            }
            let (nudged, blocked) = self
                .resume_pass(&p, eff, &status, wake, tasks, now, held)
                .await?;
            report.nudged += nudged;
            report.blocked += blocked;
            if Mode::parse(eff.autonomy().mode).picks_up() {
                report.routed += self.pickup_pass(&p, eff, &status, wake, now).await?;
            }
        }
        Ok(report)
    }

    /// The projects holding a task autonomy could act on: an `open` one to pick up, or a
    /// `claimed` or `planning` one to resume. A project with none has nothing for a pass.
    async fn active_projects(&self) -> StoreResult<HashSet<ProjectId>> {
        let mut out = HashSet::new();
        for status in [TaskStatus::Open, TaskStatus::Claimed, TaskStatus::Planning] {
            out.extend(
                self.store
                    .list_tasks(&TaskFilter {
                        status: Some(status),
                        ..TaskFilter::default()
                    })
                    .await?
                    .into_iter()
                    .map(|t| t.project_id),
            );
        }
        Ok(out)
    }

    /// The tasks the resume pass of `project` reads: its own (not shared) `claimed` and
    /// `planning` tasks.
    async fn resume_tasks(&self, project: ProjectId) -> StoreResult<Vec<Task>> {
        let mut out = Vec::new();
        for status_kind in [TaskStatus::Claimed, TaskStatus::Planning] {
            out.extend(
                self.store
                    .list_tasks(&TaskFilter {
                        project: Some(project),
                        status: Some(status_kind),
                        ..TaskFilter::default()
                    })
                    .await?
                    .into_iter()
                    // A task shared with this project is its home project's: only that
                    // project's autonomy setting, limits and thresholds apply to it.
                    .filter(|t| t.project_id == project),
            );
        }
        Ok(out)
    }

    /// The open tasks pick up may offer in `project`, highest priority first, then oldest,
    /// and those it stopped offering with why. An urgent task sits only
    /// [`rules::URGENT_SIT`] instead of the idle minutes. Spec "Pick up", with the ruling on new-task wakes (#98): a task is
    /// offered only once it has been **sitting**, open (or a lapsed claim) for at least the
    /// idle minutes, with no wake of any kind sent for it within them, so a task still inside
    /// its new-task fan-out (or just routed) is never woken for again. A task picked up K
    /// times today without being taken on stops being offered until tomorrow.
    async fn pickup_candidates(
        &self,
        project: ProjectId,
        eff: &Effective,
        now: OffsetDateTime,
    ) -> StoreResult<(Vec<Task>, Vec<(Task, String)>)> {
        let a = eff.autonomy();
        let idle = Duration::minutes(i64::from(a.idle_minutes));
        let today = self.today_starts();
        let (mut offer, mut not_offered) = (Vec::new(), Vec::new());
        // The cap applies to what is offered, after the filters: tasks no longer offered (or
        // not sitting yet) never hide newer ones.
        for task in self
            .store
            .autonomy_open_tasks(project, now, OPEN_TASKS_READ)
            .await?
        {
            if offer.len() >= OFFER_MAX {
                break;
            }
            // An urgent task sits only `URGENT_SIT`, not the idle minutes.
            let sit = if task.priority == Priority::Urgent {
                rules::URGENT_SIT
            } else {
                idle
            };
            if now - self.open_since(&task).await? < sit {
                continue;
            }
            let sent = |since, triggers| AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: None,
                task: Some(task.id),
                from_agent: None,
                triggers,
                since,
                per_prompt: false,
            };
            if self
                .store
                .count_wake_attempts(&sent(now - sit, None))
                .await?
                > 0
            {
                continue;
            }
            let picked = self
                .store
                .count_wake_attempts(&sent(
                    today,
                    Some(vec![
                        WakeTrigger::AutonomyPickup,
                        WakeTrigger::AutonomyChain,
                    ]),
                ))
                .await?;
            if picked >= a.max_nudges {
                not_offered.push((
                    task,
                    format!(
                        "Routed {picked} time{} today and given back each time; offered again \
                         tomorrow",
                        if picked == 1 { "" } else { "s" }
                    ),
                ));
                continue;
            }
            offer.push(task);
        }
        Ok((offer, not_offered))
    }

    /// Since when `task` has been waiting for a taker: its creation, its newest release or
    /// approval, or (a lapsed claim) the end of its lease.
    async fn open_since(&self, task: &Task) -> StoreResult<OffsetDateTime> {
        use crate::domain::TaskEventKind as K;
        let mut since = task.created_at;
        for e in self.store.task_events(task.id).await? {
            if matches!(
                e.kind,
                K::Released | K::ForceReleased | K::RequestApproved | K::Reopened
            ) {
                since = since.max(e.at);
            }
        }
        if matches!(task.status, TaskStatus::Claimed | TaskStatus::Planning)
            && let Some(lapsed) = task.lease_expires_at
        {
            since = since.max(lapsed);
        }
        Ok(since)
    }

    /// The pick up pass of `project` (spec "Pick up" and "Chain"): first, in chain mode, each
    /// session that finished a task of the project within [`rules::CHAIN_WINDOW`] and holds
    /// nothing is handed the oldest offered task without waiting out the idle minutes; then
    /// the remaining offered tasks, highest priority first, then oldest, go to idle sessions
    /// holding nothing, each idle at least the idle minutes ([`crate::service::wake::IDLE_SETTLE`] for an urgent
    /// task). Only sessions whose target check passes are routed to.
    /// Stops at the first task nobody can take. Returns how many were routed.
    async fn pickup_pass(
        &self,
        project: &crate::domain::Project,
        eff: &Effective,
        status: &ProjectStatus,
        wake: &WakeService,
        now: OffsetDateTime,
    ) -> StoreResult<u32> {
        let a = eff.autonomy();
        let mode = Mode::parse(a.mode);
        let (mut offer, _) = self.pickup_candidates(project.id, eff, now).await?;
        // Each route starts a turn: the machines' load is tracked through the pass, and a
        // session on a machine at `work.max_parallel_builds` drops out of the allow-list.
        let mut load = self.busy_by_host(now).await?;
        let limit = eff.max_parallel_builds();
        let host_of: HashMap<SessionId, String> = status
            .sessions
            .iter()
            .map(|g| (g.session, g.host.clone()))
            .collect();
        let mut allow: Vec<SessionId> = status
            .sessions
            .iter()
            .filter(|g| g.target == GateVerdict::Ok)
            .filter(|g| load.get(&g.host).copied().unwrap_or(0) < limit)
            .map(|g| g.session)
            .collect();
        let mut started = |session: SessionId, allow: &mut Vec<SessionId>| {
            if let Some(host) = host_of.get(&session) {
                let n = load.entry(host.clone()).or_insert(0);
                *n += 1;
                if *n >= limit {
                    allow.retain(|s| host_of.get(s) != Some(host));
                }
            }
            allow.retain(|s| *s != session);
        };
        let mut routed = 0;
        if mode.chains() {
            for (session, finished) in self.chain_targets(project.id, &allow, now).await? {
                // The list was read before this loop; an earlier chain may since have filled
                // this session's machine.
                if !allow.contains(&session) {
                    continue;
                }
                let Some(task) = offer.first().cloned() else {
                    break;
                };
                let (key, from) = wake.labels(&task).await?;
                let opts = RouteOpts {
                    idle_before: Some(now - crate::service::wake::IDLE_SETTLE),
                    allow_unsanctioned: true,
                    quiet: true,
                    allow: Some(vec![session]),
                    text: Some(text::autonomy_wake_text(
                        WakeTrigger::AutonomyChain,
                        &task,
                        &key,
                        &from,
                        &text::AutonomyDetail::Chain { finished },
                    )),
                    autonomy: Some("chain"),
                    ..RouteOpts::default()
                };
                if let RouteOutcome::Routed { .. } = wake
                    .route_with(&task, WakeTrigger::AutonomyChain, None, &opts)
                    .await?
                {
                    routed += 1;
                    offer.remove(0);
                    started(session, &mut allow);
                }
            }
        }
        for task in offer {
            if allow.is_empty() {
                break;
            }
            let (key, from) = wake.labels(&task).await?;
            // An urgent task goes to a session that has settled, not one idle the idle
            // minutes.
            let idle_before = if task.priority == Priority::Urgent {
                now - crate::service::wake::IDLE_SETTLE
            } else {
                now - Duration::minutes(i64::from(a.idle_minutes))
            };
            let opts = RouteOpts {
                idle_before: Some(idle_before),
                allow_unsanctioned: true,
                quiet: true,
                allow: Some(allow.clone()),
                text: Some(text::autonomy_wake_text(
                    WakeTrigger::AutonomyPickup,
                    &task,
                    &key,
                    &from,
                    &text::AutonomyDetail::Pickup,
                )),
                autonomy: Some("pickup"),
                ..RouteOpts::default()
            };
            match wake
                .route_with(&task, WakeTrigger::AutonomyPickup, None, &opts)
                .await?
            {
                RouteOutcome::Routed { session, .. } => {
                    routed += 1;
                    started(session, &mut allow);
                }
                // Nobody free (or wake-ups held): the older tasks wait, so the newer do too.
                _ => break,
            }
        }
        Ok(routed)
    }

    /// The sessions in `allow` that finished a task of `project` (it entered `done` or
    /// `delivering`) within [`rules::CHAIN_WINDOW`], with that task's short id; newest first.
    async fn chain_targets(
        &self,
        project: ProjectId,
        allow: &[SessionId],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, String)>> {
        let since = now - rules::CHAIN_WINDOW;
        let mut finished = Vec::new();
        // Done tasks newest first by `done_at`, whether the human has acknowledged them or not
        // (an ack marks the result seen; it does not cancel the hand-over).
        let done = self
            .store
            .list_tasks(&TaskFilter {
                project: Some(project),
                status: Some(TaskStatus::Done),
                order: crate::store::TaskOrder::DoneNewest,
                limit: Some(OFFER_MAX as u32),
                ..TaskFilter::default()
            })
            .await?;
        for t in done {
            let Some(at) = t.done_at else { continue };
            if at < since {
                break;
            }
            if t.project_id == project
                && let Some(owner) = t.owner_session_id.filter(|o| allow.contains(o))
            {
                finished.push((at, owner, crate::domain::short_id(t.id)));
            }
        }
        // A `delivering` task finished when it entered `delivering`: its newest `done` event
        // (a completion into delivering records one). Its `updated_at` moves with every stage.
        let delivering = self
            .store
            .list_tasks(&TaskFilter {
                project: Some(project),
                status: Some(TaskStatus::Delivering),
                ..TaskFilter::default()
            })
            .await?;
        for t in delivering {
            let Some(owner) = t
                .owner_session_id
                .filter(|o| t.project_id == project && allow.contains(o))
            else {
                continue;
            };
            let entered = self
                .store
                .task_events(t.id)
                .await?
                .into_iter()
                .filter(|e| e.kind == crate::domain::TaskEventKind::Done)
                .map(|e| e.at)
                .max();
            if let Some(at) = entered.filter(|at| *at >= since) {
                finished.push((at, owner, crate::domain::short_id(t.id)));
            }
        }
        finished.sort_by_key(|f| std::cmp::Reverse(f.0));
        let mut out: Vec<(SessionId, String)> = Vec::new();
        for (_, s, id) in finished {
            if !out.iter().any(|(o, _)| *o == s) {
                out.push((s, id));
            }
        }
        Ok(out)
    }

    /// Deletes limit readings older than [`limits::LIMIT_KEEP`], at most once a day.
    async fn sweep(&self, now: OffsetDateTime) -> StoreResult<()> {
        let due = self
            .swept
            .lock()
            .expect("sweep lock")
            .is_none_or(|at| now - at >= Duration::days(1));
        if due {
            self.store
                .sweep_account_limits(now - limits::LIMIT_KEEP)
                .await?;
            *self.swept.lock().expect("sweep lock") = Some(now);
        }
        Ok(())
    }

    /// The resume pass of `project` (spec "Resume"): every `claimed` task, and every
    /// `planning` one whose plan is still being written, whose owner session is live, idle
    /// and passes its target check, and that no task gate holds (a pending wake failure, the
    /// review cap or CI pending on its PR, the daily cap), is nudged by the spec's table; at
    /// K nudges without progress a claimed task is blocked on the human (a planning task just
    /// stops being nudged). Returns `(nudged, blocked)`; each task a hold stopped is counted
    /// in `held`.
    #[allow(clippy::too_many_arguments)]
    async fn resume_pass(
        &self,
        project: &crate::domain::Project,
        eff: &Effective,
        status: &ProjectStatus,
        wake: &WakeService,
        tasks: &TaskService,
        now: OffsetDateTime,
        held: &mut HashMap<&'static str, u64>,
    ) -> StoreResult<(u32, u32)> {
        let a = eff.autonomy();
        let today = self.today_starts();
        let candidates = self.resume_tasks(project.id).await?;
        let (mut nudged, mut blocked) = (0, 0);
        // The machines' load as the pass goes: each nudge starts a turn, so a later owner on
        // the same machine sees it (the target verdicts are a snapshot from before the pass).
        let mut load = self.busy_by_host(now).await?;
        let limit = eff.max_parallel_builds();
        for task in candidates {
            if task.status == TaskStatus::Planning
                && !matches!(
                    task.plan_state,
                    crate::domain::PlanState::Drafting | crate::domain::PlanState::ChangesRequested
                )
            {
                if task.plan_state == crate::domain::PlanState::Submitted {
                    count_held(held, &Hold::PlanSubmitted, 1);
                }
                continue;
            }
            let (Some(owner), Some(agent)) = (task.owner_session_id, task.owner_agent_id) else {
                continue;
            };
            // Owner offline: not among the project's live sessions.
            let Some(gate) = status.sessions.iter().find(|g| g.session == owner) else {
                count_held(held, &Hold::OwnerOffline, 1);
                continue;
            };
            let Some(session) = self.store.get_session(owner).await? else {
                continue;
            };
            // Mid-turn, or reserved for a wake it has not started yet (a peer's post, say):
            // neither nudged nor stopped until that wake is answered.
            if session.turn_state != TurnState::Idle || session.wake_until.is_some_and(|u| u > now)
            {
                continue;
            }
            let pr = self.store.task_pr(task.id).await?;
            let review_cap = if eff.review_request_as() == "none" {
                0
            } else {
                eff.review_max_rounds()
            };
            if let Some(hold) = rules::task_hold(pr.as_ref(), review_cap) {
                count_held(held, &hold, 1);
                continue;
            }
            if wake.gave_up(owner, task.id).await? {
                count_held(held, &Hold::WakeFailed, 1);
                continue;
            }
            let autonomous = |since| AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: None,
                task: Some(task.id),
                from_agent: None,
                triggers: Some(vec![
                    WakeTrigger::AutonomyResume,
                    WakeTrigger::AutonomyPickup,
                    WakeTrigger::AutonomyChain,
                ]),
                since,
                per_prompt: false,
            };
            let sent_today = self.store.count_wake_attempts(&autonomous(today)).await?;
            if sent_today >= rules::DAILY_NUDGE_FACTOR * a.max_nudges {
                count_held(held, &Hold::DailyCap { sent: sent_today }, 1);
                continue;
            }
            let marks = self.store.autonomy_marks(task.id, agent).await?;
            let since = marks
                .progress_at
                .max(marks.rearm_at)
                .unwrap_or(task.created_at);
            let resumes = AttemptQuery {
                triggers: Some(vec![WakeTrigger::AutonomyResume]),
                ..autonomous(since)
            };
            let sent = self.store.count_wake_attempts(&resumes).await?;
            let last = self
                .store
                .wake_attempts(&resumes, 1)
                .await?
                .into_iter()
                .next()
                .map(|w| w.at);
            let decision = rules::resume_decision(&rules::ResumeInput {
                now,
                idle_since: session.turn_state_at.unwrap_or(now),
                idle_minutes: a.idle_minutes,
                max_nudges: a.max_nudges,
                sent,
                last,
            });
            match decision {
                rules::ResumeAction::Wait => {}
                rules::ResumeAction::Nudge(n) => {
                    if let GateVerdict::Hold(hold) = &gate.target {
                        count_held(held, hold, 1);
                        continue;
                    }
                    let busy = load.get(&gate.host).copied().unwrap_or(0);
                    if busy >= limit {
                        let hold = Hold::HostBusy {
                            host: gate.host.clone(),
                            busy,
                            limit,
                        };
                        count_held(held, &hold, 1);
                        continue;
                    }
                    let (key, from) = wake.labels(&task).await?;
                    let text = text::autonomy_wake_text(
                        WakeTrigger::AutonomyResume,
                        &task,
                        &key,
                        &from,
                        &text::AutonomyDetail::Resume {
                            idle_minutes: a.idle_minutes,
                            nudge: n,
                            of: a.max_nudges,
                        },
                    );
                    let idle_before = now - Duration::minutes(i64::from(a.idle_minutes));
                    let NudgeOutcome::Sent(session) = wake
                        .nudge_owner(&task, WakeTrigger::AutonomyResume, idle_before, text)
                        .await?
                    else {
                        continue;
                    };
                    self.store
                        .append_task_event(&crate::domain::TaskEvent {
                            id: uuid::Uuid::now_v7(),
                            task_id: task.id,
                            at: now,
                            actor: crate::domain::Actor::Human,
                            kind: crate::domain::TaskEventKind::AutonomyNudged,
                            note: Some(format!(
                                "Autonomy nudge {n} of {}: Axle started this turn because the \
                                 agent was idle {} minutes holding this task",
                                a.max_nudges, a.idle_minutes
                            )),
                            payload: Some(serde_json::json!({
                                "session_id": session,
                                "nudge": n,
                                "of": a.max_nudges,
                            })),
                        })
                        .await?;
                    *load.entry(gate.host.clone()).or_insert(0) += 1;
                    nudged += 1;
                }
                rules::ResumeAction::Stop => {
                    if task.status != TaskStatus::Claimed {
                        // A planning task is not blocked: it just stops being nudged.
                        continue;
                    }
                    // A subagent still working is delegated work, not an unanswered nudge:
                    // never block a task (and drop its lease) under a running worker.
                    if gate.target == GateVerdict::Hold(Hold::SubagentWorking) {
                        count_held(held, &Hold::SubagentWorking, 1);
                        continue;
                    }
                    match tasks
                        .block_for_autonomy(task.id, owner, task.version, sent, since)
                        .await
                    {
                        Ok(Some(_)) => blocked += 1,
                        Ok(None) => {}
                        Err(crate::service::tasks::TaskError::Store(e)) => return Err(e),
                        Err(e) => eprintln!("axl: autonomy could not block {}: {e}", task.id),
                    }
                }
            }
        }
        Ok((nudged, blocked))
    }

    /// `project`'s autonomy status now.
    pub async fn status(&self, project: ProjectId) -> StoreResult<ProjectStatus> {
        let all = settings::all_effective(&*self.store).await?;
        let paused = self.store.server_settings().await?.wake_paused;
        self.status_with(project, &all, paused).await
    }

    /// Every project's autonomy status, in the order `list_projects` gives them.
    pub async fn status_all(&self) -> StoreResult<Vec<ProjectStatus>> {
        let all = settings::all_effective(&*self.store).await?;
        let paused = self.store.server_settings().await?.wake_paused;
        let mut out = Vec::new();
        for p in self.store.list_projects().await? {
            out.push(self.status_with(p.id, &all, paused).await?);
        }
        Ok(out)
    }

    /// The status of every project whose autonomy is on (an off project is simply off).
    pub async fn status_on(&self) -> StoreResult<Vec<ProjectStatus>> {
        let all = settings::all_effective(&*self.store).await?;
        let paused = self.store.server_settings().await?.wake_paused;
        let mut out = Vec::new();
        for p in self.store.list_projects().await? {
            // Autonomy skips hidden and no-longer-visible projects, so they show no status.
            if !p.listed() || Mode::parse(all.get(Some(p.id)).autonomy().mode) == Mode::Off {
                continue;
            }
            out.push(self.status_with(p.id, &all, paused).await?);
        }
        Ok(out)
    }

    /// The nudge reached by each task autonomy is resuming: task → (nudge, of), each under
    /// its home project's mode and threshold. Every resuming project is read, so a card shown
    /// on another project's board (a shared task) still carries its home project's numbers.
    pub async fn nudge_counts(&self) -> StoreResult<HashMap<crate::domain::TaskId, (u32, u32)>> {
        let all = settings::all_effective(&*self.store).await?;
        let mut out = HashMap::new();
        for p in self.store.list_projects().await? {
            let a = all.get(Some(p.id)).autonomy();
            if !p.listed() || !Mode::parse(a.mode).resumes() {
                continue;
            }
            for n in self.nudging(p.id, a.idle_minutes, a.max_nudges).await? {
                out.insert(n.task.id, (n.nudge, n.of));
            }
        }
        Ok(out)
    }

    /// Planning tasks autonomy stopped nudging: `of` nudges went out without progress and
    /// the last backoff has passed. Unlike a claimed task they are not blocked (no plan to
    /// block yet), so this is how the UI finds them.
    pub async fn stopped_planning(&self) -> StoreResult<Vec<Nudging>> {
        let now = self.clock.now();
        let all = settings::all_effective(&*self.store).await?;
        let mut out = Vec::new();
        for p in self.store.list_projects().await? {
            let a = all.get(Some(p.id)).autonomy();
            if !p.listed() || !Mode::parse(a.mode).resumes() {
                continue;
            }
            for n in self.nudging(p.id, a.idle_minutes, a.max_nudges).await? {
                if n.task.status != TaskStatus::Planning || n.task.project_id != p.id {
                    continue;
                }
                // A real intervention point only: the owner is between turns (not busy, not
                // reserved for a wake about to start one) and the resume rule, with the full
                // idle interval, says stop.
                let Some(owner) = n.task.owner_session_id else {
                    continue;
                };
                let Some(s) = self.store.get_session(owner).await? else {
                    continue;
                };
                if s.turn_state != TurnState::Idle || s.wake_until.is_some_and(|u| u > now) {
                    continue;
                }
                let Some(idle_since) = s.turn_state_at else {
                    continue;
                };
                let decision = rules::resume_decision(&rules::ResumeInput {
                    now,
                    idle_since,
                    idle_minutes: a.idle_minutes,
                    max_nudges: a.max_nudges,
                    sent: n.nudge,
                    last: n.last,
                });
                if decision == rules::ResumeAction::Stop {
                    out.push(n);
                }
            }
        }
        Ok(out)
    }

    /// The newest autonomous wakes sent for `project`'s tasks, newest first, at most `limit`
    /// (filtered by project in the store, before the limit).
    pub async fn recent_wakes(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<(crate::domain::WakeAttempt, Task)>> {
        let rows = self
            .store
            .project_wake_attempts(
                project,
                &[
                    WakeTrigger::AutonomyResume,
                    WakeTrigger::AutonomyPickup,
                    WakeTrigger::AutonomyChain,
                ],
                limit,
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for a in rows {
            let Some(id) = a.task_id else { continue };
            if let Some(task) = self.store.get_task(id).await? {
                out.push((a, task));
            }
        }
        Ok(out)
    }

    /// The kill switch: sets `work.autonomy` to `off` for `project`, then clears every
    /// unexpired wake reservation an autonomous wake left on the project's tasks (logged
    /// `expired`). Returns how many it cleared. A turn already started is not interrupted.
    pub async fn turn_off(&self, project: ProjectId) -> Result<u32, settings::SettingsError> {
        // Waits out a running pass: it read the mode before this call and could still send
        // wakes after it. The next pass reads `off`, and the reservations a finished pass
        // left are all visible to the sweep below.
        let _pass = self.pass.lock().await;
        let now = self.clock.now();
        let scope = crate::settings::SettingScope::Project(project);
        let changed = settings::set(
            &*self.store,
            now,
            scope,
            "work.autonomy",
            &serde_json::json!("off"),
        )
        .await?;
        if let (true, Some(bus)) = (changed, &self.events) {
            bus.emit(crate::events::Event::settings_changed(
                scope,
                "work.autonomy",
            ))
            .await;
        }
        let Some(wake) = &self.wake else {
            return Ok(0);
        };
        let mut cleared = 0;
        for (_, s) in self.store.list_sessions(None).await? {
            if s.wake_until.is_none_or(|until| until <= now) {
                continue;
            }
            // A nudge reserves the session without a task; its sent row names the task.
            let Some(last) = self.store.last_wake_sent(s.id).await? else {
                continue;
            };
            let Some(task) = s.wake_task_id.or(last.task_id) else {
                continue;
            };
            if !is_autonomy(last.trigger) || last.task_id != Some(task) {
                continue;
            }
            match self.store.get_task(task).await? {
                Some(t) if t.project_id == project => {}
                _ => continue,
            }
            let Some(until) = s.wake_until else { continue };
            if wake
                .expire_reservation(s.id, last.id, until, s.wake_task_id, task)
                .await?
            {
                cleared += 1;
            }
        }
        Ok(cleared)
    }

    async fn status_with(
        &self,
        project: ProjectId,
        all: &AllEffective,
        wake_paused: bool,
    ) -> StoreResult<ProjectStatus> {
        let eff = all.get(Some(project));
        let autonomy = eff.autonomy();
        let mode = Mode::parse(autonomy.mode);
        let holds = project_gates(eff, wake_paused, self.clock.local_now());

        let since = self.today_starts();
        let api_budget = self
            .api_budget(Some(project), autonomy.daily_budget_usd, since)
            .await?;
        let api_budget_all = match all.get(None).autonomy_budget_all_usd() {
            Some(usd) => Some(self.api_budget(None, usd, since).await?),
            None => None,
        };
        let api_holds = api_holds(&api_budget, api_budget_all.as_ref());

        let nudging = if mode.resumes() {
            self.nudging(project, autonomy.idle_minutes, autonomy.max_nudges)
                .await?
        } else {
            Vec::new()
        };
        let host = HostLoad {
            busy: self.busy_by_host(self.clock.now()).await?,
            limit: eff.max_parallel_builds(),
            subagents: self
                .store
                .open_delegations(self.clock.now())
                .await?
                .into_iter()
                .map(|d| d.session_id)
                .collect(),
        };
        let (accounts, sessions) = self.gates(project, &autonomy, &api_holds, &host).await?;
        let not_offered = if mode.picks_up() {
            self.pickup_candidates(project, eff, self.clock.now())
                .await?
                .1
        } else {
            Vec::new()
        };
        Ok(ProjectStatus {
            project,
            mode,
            holds,
            api_holds,
            api_budget,
            api_budget_all,
            nudging,
            not_offered,
            accounts,
            sessions,
            limit_percent: autonomy.limit_percent,
        })
    }

    /// The spend gate of each live session of `project`, and the accounts they use.
    async fn gates(
        &self,
        project: ProjectId,
        eff: &AutonomySettings,
        api_holds: &[Hold],
        host: &HostLoad,
    ) -> StoreResult<(Vec<AccountStatus>, Vec<SessionGate>)> {
        let now = self.clock.now();
        let offset = self.clock.local_offset(now);
        let key = match self.store.get_project(project).await? {
            Some(p) => p.key,
            None => return Ok((Vec::new(), Vec::new())),
        };
        let mut live: Vec<(Agent, Session)> = self
            .store
            .list_sessions(Some(project))
            .await?
            .into_iter()
            .filter(|(_, s)| s.last_heartbeat_at >= now - self.presence_stale)
            .collect();
        // The owners of the project's own held tasks are its targets too, wherever their
        // agent lives (a task shared with another project is still this one's to resume).
        for status in [TaskStatus::Claimed, TaskStatus::Planning] {
            for task in self
                .store
                .list_tasks(&TaskFilter {
                    project: Some(project),
                    status: Some(status),
                    ..TaskFilter::default()
                })
                .await?
            {
                let Some(owner) = task.owner_session_id.filter(|_| task.project_id == project)
                else {
                    continue;
                };
                if live.iter().any(|(_, s)| s.id == owner) {
                    continue;
                }
                let Some(session) = self.store.get_session(owner).await? else {
                    continue;
                };
                if session.last_heartbeat_at < now - self.presence_stale {
                    continue;
                }
                if let Some(agent) = self.store.get_agent(session.agent_id).await? {
                    live.push((agent, session));
                }
            }
        }
        let ids: Vec<SessionId> = live.iter().map(|(_, s)| s.id).collect();
        let billing: BTreeMap<SessionId, Billing> = self
            .store
            .session_billing(&ids)
            .await?
            .into_iter()
            .collect();
        let reported: BTreeMap<SessionId, AccountKey> = self
            .store
            .session_accounts(&ids)
            .await?
            .into_iter()
            .collect();
        let mut by_host: BTreeMap<String, Vec<AccountLimit>> = BTreeMap::new();
        let mut accounts: BTreeMap<AccountKey, AccountStatus> = BTreeMap::new();
        let mut gates = Vec::with_capacity(live.len());
        for (agent, session) in &live {
            if !by_host.contains_key(&agent.host) {
                let rows = self.store.account_limits(Some(&agent.host)).await?;
                by_host.insert(agent.host.clone(), rows);
            }
            let rows = &by_host[&agent.host];
            let billing = billing
                .get(&session.id)
                .copied()
                .unwrap_or(Billing::Unknown);
            let who = format!("{key}/{}/{}", agent.host, agent.harness);
            let fallback = format!("{} ({})", limits::harness_name(&agent.harness), agent.host);
            let resolved = match reported.get(&session.id) {
                Some(k) => Resolved::Account(k.clone()),
                None => only_account(rows, agent, now),
            };
            let (account, verdict) = match resolved {
                // An API-key session is held by the API budget only.
                _ if billing == Billing::Api => (
                    None,
                    limits::spend_gate(
                        billing,
                        &who,
                        &fallback,
                        None,
                        api_holds,
                        eff.limit_percent,
                        now,
                        offset,
                    ),
                ),
                Resolved::Ambiguous(count) => (
                    None,
                    GateVerdict::Hold(Hold::AmbiguousAccount {
                        harness: limits::harness_name(&agent.harness),
                        host: agent.host.clone(),
                        count,
                    }),
                ),
                Resolved::None => (
                    None,
                    limits::spend_gate(
                        billing,
                        &who,
                        &fallback,
                        None,
                        api_holds,
                        eff.limit_percent,
                        now,
                        offset,
                    ),
                ),
                Resolved::Account(k) => {
                    let mine: Vec<AccountLimit> =
                        rows.iter().filter(|l| l.key == k).cloned().collect();
                    let verdict = limits::spend_gate(
                        billing,
                        &who,
                        &fallback,
                        Some(&mine),
                        api_holds,
                        eff.limit_percent,
                        now,
                        offset,
                    );
                    let entry = accounts.entry(k.clone()).or_insert_with(|| {
                        let gate = limits::subscription_gate(&mine, eff.limit_percent, now, offset);
                        let line = match &gate {
                            GateVerdict::Hold(h @ Hold::NoReading { .. }) => h.text(),
                            v => limits::account_line(&mine, eff.limit_percent, v.holds(), offset),
                        };
                        AccountStatus {
                            key: k.clone(),
                            label: limits::account_label(&mine).unwrap_or(fallback.clone()),
                            line,
                            verdict: gate,
                            sessions: Vec::new(),
                            limits: mine.clone(),
                        }
                    });
                    entry.sessions.push(session.id);
                    (Some(k), verdict)
                }
            };
            let busy = host.busy.get(&agent.host).copied().unwrap_or(0);
            // A working subagent comes first: the stop reads it, and no other hold may hide it.
            let target = if host.subagents.contains(&session.id) {
                GateVerdict::Hold(Hold::SubagentWorking)
            } else if busy >= host.limit {
                GateVerdict::Hold(Hold::HostBusy {
                    host: agent.host.clone(),
                    busy,
                    limit: host.limit,
                })
            } else {
                verdict.clone()
            };
            gates.push(SessionGate {
                session: session.id,
                host: agent.host.clone(),
                who,
                billing,
                account,
                verdict,
                target,
            });
        }
        Ok((accounts.into_values().collect(), gates))
    }

    /// Live sessions mid-turn or reserved for a wake (about to start one), counted by their
    /// agent's machine: what `work.max_parallel_builds` limits.
    pub async fn busy_by_host(&self, now: OffsetDateTime) -> StoreResult<HashMap<String, u32>> {
        let mut out = HashMap::new();
        for (agent, session) in self.store.list_sessions(None).await? {
            let reserved = session.wake_until.is_some_and(|u| u > now);
            if session.last_heartbeat_at >= now - self.presence_stale
                && (session.turn_state == TurnState::Busy || reserved)
            {
                *out.entry(agent.host).or_insert(0) += 1;
            }
        }
        Ok(out)
    }

    /// The UTC instant today began, at the server's local midnight.
    fn today_starts(&self) -> OffsetDateTime {
        rules::local_midnight(self.clock.local_now(), |at| self.clock.local_offset(at))
    }

    /// API-billed usage since `since` in `project` (all projects for `None`) against
    /// `limit_usd` whole dollars.
    async fn api_budget(
        &self,
        project: Option<ProjectId>,
        limit_usd: u32,
        since: OffsetDateTime,
    ) -> StoreResult<ApiBudget> {
        let filter = UsageFilter {
            from: Some(since),
            project,
            billing: Some(Billing::Api),
            ..UsageFilter::default()
        };
        let total = self
            .store
            .usage_summary(&filter, UsageGroup::Total)
            .await?
            .into_iter()
            .next()
            .unwrap_or_default();
        let unpriced_model = if total.unpriced > 0 {
            let mut models = self
                .store
                .usage_summary(&filter, UsageGroup::Model)
                .await?
                .into_iter()
                .filter(|r| r.unpriced > 0)
                .filter_map(|r| r.key)
                .collect::<Vec<_>>();
            models.sort();
            models.into_iter().next()
        } else {
            None
        };
        Ok(ApiBudget {
            spent_micros: total.cost_micros,
            limit_micros: f64::from(limit_usd) * 1_000_000.0,
            unpriced: total.unpriced,
            unpriced_model,
        })
    }

    /// The project's claimed and planning tasks with resume nudges since their re-arm point.
    async fn nudging(
        &self,
        project: ProjectId,
        idle_minutes: u32,
        max_nudges: u32,
    ) -> StoreResult<Vec<Nudging>> {
        let mut out = Vec::new();
        for status in [TaskStatus::Claimed, TaskStatus::Planning] {
            let tasks = self
                .store
                .list_tasks(&TaskFilter {
                    project: Some(project),
                    status: Some(status),
                    ..TaskFilter::default()
                })
                .await?;
            for task in tasks {
                // Only the project's own tasks: a task shared into it is nudged (and counted)
                // under its home project's settings, as `resume_pass` does.
                if task.project_id != project {
                    continue;
                }
                let Some(owner) = task.owner_agent_id else {
                    continue;
                };
                let marks = self.store.autonomy_marks(task.id, owner).await?;
                let since = marks
                    .progress_at
                    .max(marks.rearm_at)
                    .unwrap_or(task.created_at);
                let q = AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Sent,
                    session: None,
                    task: Some(task.id),
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::AutonomyResume]),
                    since,
                    per_prompt: false,
                };
                let sent = self.store.count_wake_attempts(&q).await?;
                if sent == 0 {
                    continue;
                }
                let last = self
                    .store
                    .wake_attempts(&q, 1)
                    .await?
                    .into_iter()
                    .next()
                    .map(|a| a.at);
                let step = sent.min(max_nudges.max(1));
                out.push(Nudging {
                    task,
                    nudge: sent,
                    of: max_nudges,
                    next_at: last.map(|l| l + rules::gap(idle_minutes, step)),
                    last,
                });
            }
        }
        Ok(out)
    }
}

/// Whether `t` is one of autonomy's own wakes.
pub fn is_autonomy(t: WakeTrigger) -> bool {
    matches!(
        t,
        WakeTrigger::AutonomyResume | WakeTrigger::AutonomyPickup | WakeTrigger::AutonomyChain
    )
}

/// The gates that hold every autonomous wake in a project with settings `eff`: off, then
/// the server-wide pause, then quiet hours (autonomous wakes are never the human's, so
/// `human_mail_only` does not let them through). `local_now` is the server's local time.
pub fn project_gates(eff: &Effective, wake_paused: bool, local_now: OffsetDateTime) -> Vec<Hold> {
    if !Mode::parse(eff.autonomy().mode).resumes() {
        return vec![Hold::Off];
    }
    let mut holds = Vec::new();
    if wake_paused {
        holds.push(Hold::WakePaused);
    }
    let hours = eff.quiet_hours();
    let time = local_now.time();
    if hours.quiet_at(time) {
        holds.push(Hold::QuietHours {
            until: rules::quiet_until(&hours, time),
        });
    }
    holds
}

/// Adds `n` tasks stopped by `hold` to a pass's held counts.
fn count_held(held: &mut HashMap<&'static str, u64>, hold: &Hold, n: usize) {
    *held.entry(hold.code()).or_insert(0) += u64::try_from(n).unwrap_or(u64::MAX);
}

/// The one account seen for `agent`'s host and harness in the last [`limits::LIMIT_KEEP`]
/// (`rows` are the host's), when the session never reported its own.
fn only_account(rows: &[AccountLimit], agent: &Agent, now: OffsetDateTime) -> Resolved {
    let mut keys: Vec<&AccountKey> = rows
        .iter()
        .filter(|l| l.key.harness == agent.harness && l.observed_at >= now - limits::LIMIT_KEEP)
        .map(|l| &l.key)
        .collect();
    keys.sort();
    keys.dedup();
    match keys.as_slice() {
        [] => Resolved::None,
        [one] => Resolved::Account((*one).clone()),
        many => Resolved::Ambiguous(many.len()),
    }
}

/// The holds on API-key sessions: a used-up project or owner-wide budget, and API usage
/// today that has no price (the project's, else, with an owner-wide budget, anyone's).
fn api_holds(project: &ApiBudget, all: Option<&ApiBudget>) -> Vec<Hold> {
    let mut holds = Vec::new();
    if project.reached() {
        holds.push(Hold::ApiBudget {
            spent: project.spent_micros,
            limit: project.limit_micros,
        });
    }
    if let Some(all) = all.filter(|a| a.reached()) {
        holds.push(Hold::ApiBudgetAll {
            spent: all.spent_micros,
            limit: all.limit_micros,
        });
    }
    let unpriced = std::iter::once(project).chain(all).find(|b| b.unpriced > 0);
    if let Some(b) = unpriced {
        holds.push(Hold::ApiUnpriced {
            count: b.unpriced,
            model: b.unpriced_model.clone(),
        });
    }
    holds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;
    use crate::service::identity::{IdentityInput, IdentityService};
    use crate::store::sqlite::SqliteStore;

    /// The kill switch waits for a running pass, so no wake of that pass lands after it.
    #[tokio::test]
    async fn turn_off_waits_for_the_running_pass() {
        let store: Arc<dyn Store> =
            Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
        let clock = Arc::new(TestClock::new(
            time::macros::datetime!(2026-12-01 12:00 UTC),
        ));
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            _ => None,
        })
        .unwrap();
        let token = crate::domain::TokenId::new();
        store
            .insert_token(token, "t", "test-hash", clock.now())
            .await
            .unwrap();
        let a = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some("github.com/acme/a".into()),
                folder: None,
                host: "mbp".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap();
        let project = a.agent.project_id.unwrap();
        let svc = Arc::new(AutonomyService::new(store.clone(), clock, &config));
        let pass = svc.pass.lock().await;
        let off = tokio::spawn({
            let svc = svc.clone();
            async move { svc.turn_off(project).await.unwrap() }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!off.is_finished(), "turn_off returned during a pass");
        drop(pass);
        off.await.unwrap();
        let eff = settings::effective(&*store, Some(project)).await.unwrap();
        assert_eq!(eff.autonomy().mode, "off");
    }
}
