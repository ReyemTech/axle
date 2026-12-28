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

pub mod fleet;
pub mod limits;
pub mod pick;
pub mod rules;
pub mod snapshot;
pub mod summary;
pub mod text;
mod world;

use crate::http::Shutdown;
use crate::service::tasks::TaskService;
use crate::service::wake::{NudgeOutcome, RouteOpts, RouteOutcome, WakeService};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use time::{Duration, OffsetDateTime};

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::domain::{
    Agent, Billing, Priority, ProjectId, Session, SessionId, Task, TaskId, TaskStatus, TurnState,
    WakeKind, WakeOutcome, WakeTrigger,
};
use crate::service::capacity::{self, Candidate};
use crate::service::settings::{self, AllEffective};
use crate::settings::Effective;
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
    /// Open tasks pick up offered that are still unclaimed and wait out the backoff before
    /// their next offer, with when (the name is kept for `/v1/autonomy`).
    pub not_offered: Vec<(Task, String)>,
    /// Open tasks pick up would offer that a hold keeps from every session, with why: what
    /// Needs you shows as "N tasks waiting on agents". `None` while they are being offered.
    pub waiting: Option<Waiting>,
    /// One line per harness account the project's live sessions use.
    pub accounts: Vec<AccountStatus>,
    /// Each live session of the project and its spend gate.
    pub sessions: Vec<SessionGate>,
    /// `work.autonomy_limit_percent`: the share of a window that holds.
    pub limit_percent: u32,
}

/// Open tasks no agent is being offered, and why (see [`ProjectStatus::waiting`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Waiting {
    pub count: u32,
    /// "Usage cap until 14:00", "No live session", "Build cap: …", "Quiet hours until 08:00".
    pub reason: String,
    /// When the oldest of them was created.
    pub since: OffsetDateTime,
}

/// Why the open `tasks` wait on agents in a project that picks up, given its project
/// `holds` and its live `sessions`: the first project hold; no live session; or, when no
/// session may be woken, the usage cap (until its reset, in `offset`), else the build cap,
/// else the first session's hold; or, when those that may be woken are on other machines or
/// harnesses than every task allows, that. `None` while some session may take one.
pub fn waiting_reason(
    tasks: &[&Task],
    holds: &[Hold],
    sessions: &[SessionGate],
    offset: time::UtcOffset,
) -> Option<String> {
    if let Some(h) = holds.first() {
        return Some(h.text());
    }
    if sessions.is_empty() {
        return Some("No live session".into());
    }
    let free: Vec<&SessionGate> = sessions
        .iter()
        .filter(|g| g.target == GateVerdict::Ok)
        .collect();
    if free
        .iter()
        .any(|g| tasks.iter().any(|t| fits(t, &g.host, &g.harness)))
    {
        return None;
    }
    if !free.is_empty() {
        return Some("No live session on a machine and harness the tasks allow".into());
    }
    let held = |want: fn(&Hold) -> bool| {
        sessions.iter().find_map(|g| match &g.target {
            GateVerdict::Hold(h) if want(h) => Some(h),
            _ => None,
        })
    };
    if let Some(Hold::Limit { until, .. }) = held(|h| matches!(h, Hold::Limit { .. })) {
        return Some(match until {
            Some(t) => {
                let t = t.to_offset(offset);
                format!("Usage cap until {:02}:{:02}", t.hour(), t.minute())
            }
            None => "Usage cap".into(),
        });
    }
    if let Some(h) = held(|h| matches!(h, Hold::HostBusy { .. })) {
        return Some(format!("Build cap: {}", h.text()));
    }
    held(|_| true).map(Hold::text)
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
    pub agent: crate::domain::AgentId,
    /// Its agent's machine.
    pub host: String,
    /// Its agent's harness.
    pub harness: String,
    /// `<project>/<host>/<harness>`.
    pub who: String,
    pub billing: Billing,
    /// The account it resolves to, when its billing needs one.
    pub account: Option<AccountKey>,
    /// Its spend gate: the subscription limits of its account, or the API budget.
    pub verdict: GateVerdict,
    /// Whether an autonomous wake may go to it at all (every autonomous wake checks this):
    /// fewer than `work.max_parallel_builds` subagents of it still open, its machine under
    /// `work.max_parallel_builds` busy sessions, then its spend gate.
    pub target: GateVerdict,
    /// Its open subagents (delegations). The resume pass holds on any one: a worker is never
    /// nudged over or cut off.
    pub subagents: u32,
}

/// The most open tasks pick up reads per project and pass.
const OPEN_TASKS_READ: u32 = 1000;
/// The most recently finished tasks chain reads per project and pass.
const OFFER_MAX: usize = 50;

/// What the target check reads about machines: busy sessions per host, the project's
/// limit, and each session's open subagents.
struct HostLoad {
    busy: HashMap<String, u32>,
    limit: u32,
    subagents: HashMap<SessionId, u32>,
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
    /// Each pass completes released tasks through it (`complete_released`), so a server
    /// without the delivery engine (no GitHub credential) still runs the sweep.
    delivery: Option<Arc<crate::service::delivery::DeliveryService>>,
    /// One pass at a time: an overrunning pass makes the next one skip.
    pass: tokio::sync::Mutex<()>,
    /// When `account_limits` was last swept (once a day).
    swept: std::sync::Mutex<Option<OffsetDateTime>>,
    /// Each pass's holds and actions (`axl_autonomy_*`).
    metrics: Arc<crate::metrics::Metrics>,
    /// The kill switch's `SettingsChanged` goes out on it.
    events: Option<crate::events::EventBus>,
    /// The published status snapshot this process serves (`snapshot`).
    hub: snapshot::SnapshotHub,
    /// The lifecycle policy (the resume decision).
    lifecycle: Arc<crate::service::lifecycle::Lifecycle>,
    /// `AXL_SECRET_KEY`: fleet dispatch counts vault API keys only with it.
    secret_key: Option<crate::delivery::seal::SecretKey>,
}

impl AutonomyService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, cfg: &ServerConfig) -> Self {
        Self {
            store,
            clock,
            presence_stale: cfg.presence_stale,
            wake: None,
            tasks: None,
            delivery: None,
            pass: tokio::sync::Mutex::new(()),
            swept: std::sync::Mutex::new(None),
            metrics: Arc::new(crate::metrics::Metrics::new()),
            events: None,
            hub: snapshot::SnapshotHub::default(),
            lifecycle: Arc::default(),
            secret_key: cfg.secret_key.clone(),
        }
    }

    /// Makes the resume decision through `lifecycle`; the built-in policy by default.
    pub fn with_lifecycle(mut self, lifecycle: Arc<crate::service::lifecycle::Lifecycle>) -> Self {
        self.lifecycle = lifecycle;
        self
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

    /// Each pass runs `delivery.complete_released()`.
    pub fn with_delivery(
        mut self,
        delivery: Arc<crate::service::delivery::DeliveryService>,
    ) -> Self {
        self.delivery = Some(delivery);
        self
    }

    /// Runs `tick` every [`rules::AUTONOMY_TICK`] until `shutdown` fires; a failed pass is
    /// logged and the next one runs as usual. Each pass publishes the status snapshot, so
    /// while this runs the process serves its own (`snapshot`).
    pub fn spawn_ticker(self: Arc<Self>, shutdown: Shutdown) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run_ticker(shutdown))
    }

    pub(crate) async fn run_ticker(self: Arc<Self>, shutdown: Shutdown) {
        let period = std::time::Duration::from_secs(
            u64::try_from(rules::AUTONOMY_TICK.whole_seconds()).unwrap_or(30),
        );
        let mut every = tokio::time::interval(period);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        self.set_publishing(true);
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
        self.set_publishing(false);
    }

    /// One autonomy pass: the daily sweep of old limit readings, then, for every project
    /// whose `work.autonomy` resumes and whose project gates (wake-ups paused, quiet hours)
    /// do not hold, the resume pass. A pass already running makes this one return at once.
    /// A pass that runs replaces `axl_autonomy_held_tasks` with its holds and adds its
    /// report to `axl_autonomy_actions_total`, then publishes the status snapshot
    /// (`snapshot`): computed afresh with the batched `status_on` after the pass, so it
    /// covers every project with autonomy on (the pass evaluates only those with work, one
    /// at a time) and shows the pass's own nudges and blocks.
    pub async fn tick(&self) -> StoreResult<TickReport> {
        let Ok(_pass) = self.pass.try_lock() else {
            return Ok(TickReport::default());
        };
        self.metrics
            .timed_tick(crate::metrics::TickLoop::Autonomy, self.tick_locked())
            .await
    }

    /// The body of [`Self::tick`], under its pass lock.
    async fn tick_locked(&self) -> StoreResult<TickReport> {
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
        if let Err(e) = self.publish().await {
            eprintln!("axl: autonomy snapshot failed: {e}");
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
        // A session stuck `busy` (its turn end lost) would never be nudged again.
        wake.release_stuck_turns().await?;
        tasks.sweep_closed_parents().await?;
        // Logged, not fatal: the rest of the pass does not depend on it.
        if let Some(delivery) = &self.delivery
            && let Err(e) = delivery.complete_released().await
        {
            eprintln!("axl: complete released tasks failed: {e}");
        }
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
            let status = self.status_with(p.id, all.clone(), paused).await?;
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

    /// The open tasks pick up may offer in `project` now, in the pick order
    /// ([`pick::order`]), and those waiting out the backoff before their next offer, with
    /// when. An urgent task sits only [`rules::URGENT_SIT`] instead of the idle minutes.
    /// Spec "Pick up", with the ruling on new-task wakes (#98): a task is first offered only
    /// once it has been **sitting**, open (or a lapsed claim) for at least the idle minutes,
    /// with no wake of any kind sent for it within them, so a task still inside its new-task
    /// fan-out is never woken for again. An offered task that is still open is offered again
    /// on the nudge backoff ([`rules::gap`]: 5, 15, 30, then every 60 minutes, counted since
    /// it last became open) until someone claims it. (`pickup_many` for one project.)
    async fn pickup_candidates(
        &self,
        project: ProjectId,
        eff: &Effective,
        now: OffsetDateTime,
    ) -> StoreResult<world::Pickup> {
        Ok(self
            .pickup_many(&[(project, eff)], now)
            .await?
            .remove(&project)
            .unwrap_or_default())
    }

    /// The pick up pass of `project` (spec "Pick up" and "Chain"): first, in chain mode, each
    /// session that finished a task of the project within [`rules::CHAIN_WINDOW`] and holds
    /// fewer than `work.max_parallel_builds` live claims is handed the first offered task
    /// without waiting out the idle minutes; then the remaining offered tasks, in the pick
    /// order ([`pick::order`]), go to idle sessions under that cap, each idle at least the
    /// idle minutes ([`crate::service::wake::IDLE_SETTLE`] for an urgent task). Only sessions
    /// whose target check passes are routed to, the one with the most subscription headroom
    /// first, and never one with its own work waiting (a deferred wake about a task it holds:
    /// finish before start). Returns how many were routed.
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
        if offer.is_empty() {
            return Ok(0);
        }
        // Offered tasks no idle session took, in pick order: automatic dispatch's.
        let mut left: Vec<(usize, Task)> = Vec::new();
        // Each route starts a turn: the machines' load is tracked through the pass, and a
        // session on a machine at `work.max_parallel_builds` drops out of the allow-list.
        let mut load = self.busy_by_host(now).await?;
        let limit = eff.max_parallel_builds();
        let host_of: HashMap<SessionId, String> = status
            .sessions
            .iter()
            .map(|g| (g.session, g.host.clone()))
            .collect();
        // Rule 1 of the pick order: a session with a fix of its own waiting (a deferred
        // review, CI, conflict, restack or dequeue wake about a task it holds) does that first.
        let own_work: HashSet<SessionId> = self
            .store
            .pending_wakes(None)
            .await?
            .into_iter()
            .filter(|w| w.task.is_some() && own_fix(w.trigger))
            .map(|w| w.session)
            .collect();
        let mut allow: Vec<Candidate<SessionId>> = status
            .sessions
            .iter()
            .filter(|g| g.target == GateVerdict::Ok && !own_work.contains(&g.session))
            .filter(|g| load.get(&g.host).copied().unwrap_or(0) < limit)
            .map(|g| Candidate {
                item: g.session,
                headroom: self.headroom(status, g, now),
            })
            .collect();
        // Only sessions idle now and not reserved: a pass never spends routes on busy ones.
        let ids: Vec<SessionId> = allow.iter().map(|c| c.item).collect();
        let idle: HashSet<SessionId> = if ids.is_empty() {
            HashSet::new()
        } else {
            self.store
                .get_sessions(&ids)
                .await?
                .into_iter()
                .filter(|s| {
                    s.turn_state == TurnState::Idle && s.wake_until.is_none_or(|u| u <= now)
                })
                .map(|s| s.id)
                .collect()
        };
        allow.retain(|c| idle.contains(&c.item));
        // A session holding `work.max_parallel_builds` live claims must finish one before
        // pick up or chain. A plan being drafted (`planning`), blocked and review tasks do not
        // hold for this purpose, and a claim whose lease elapsed no longer reserves its owner.
        let mut held_sessions: HashMap<SessionId, u32> = HashMap::new();
        for task in self.resume_tasks(project.id).await? {
            if let Some(owner) = task
                .owner_session_id
                .filter(|_| task.status == TaskStatus::Claimed)
                .filter(|_| task.lease_expires_at.is_some_and(|until| until > now))
            {
                *held_sessions.entry(owner).or_insert(0) += 1;
            }
        }
        allow.retain(|c| held_sessions.get(&c.item).copied().unwrap_or(0) < limit);
        // The most headroom first; a session with no reading (API key, say) last.
        capacity::rank(&mut allow);
        let mut allow: Vec<SessionId> = allow.into_iter().map(|c| c.item).collect();
        let who: HashMap<SessionId, (&str, &str)> = status
            .sessions
            .iter()
            .map(|g| (g.session, (g.host.as_str(), g.harness.as_str())))
            .collect();
        // Read profiles only for sessions that passed every existing pickup gate. A failed
        // profile read is unknown, which keeps this ranking advisory and fail-open.
        let agents: HashMap<SessionId, crate::domain::AgentId> = status
            .sessions
            .iter()
            .map(|g| (g.session, g.agent))
            .collect();
        let mut profiles = HashMap::new();
        for session in &allow {
            if let Some(agent) = agents.get(session) {
                let profile = self.store.agent_capabilities(*agent).await.ok().flatten();
                profiles.insert(*session, profile.map_or_else(BTreeMap::new, |p| p.states()));
            }
        }
        let eligible_for = |task: &Task, allow: &[SessionId]| {
            allow.iter().any(|s| {
                who.get(s).is_some_and(|(host, harness)| {
                    fits(task, host, harness)
                        && crate::service::task_fit::capability_fit(
                            &task.requirements,
                            profiles.get(s).unwrap_or(&BTreeMap::new()),
                        )
                        .match_state
                            != crate::service::task_fit::RequirementMatch::Incapable
                })
            })
        };
        let fit_for = |task: &Task, session: SessionId| {
            let (host, harness) = who.get(&session)?;
            if !fits(task, host, harness) {
                return None;
            }
            let fit = crate::service::task_fit::capability_fit(
                &task.requirements,
                profiles.get(&session).unwrap_or(&BTreeMap::new()),
            );
            (fit.match_state != crate::service::task_fit::RequirementMatch::Incapable)
                .then(|| crate::service::task_fit::aged_score(fit, task.created_at, now))
        };
        // Fit reorders only within a priority tier (`pick::fit_order`). Advisory ranking only.
        let mut ranked = Vec::new();
        for (index, pick) in offer.drain(..).enumerate() {
            let best = allow.iter().filter_map(|s| fit_for(&pick.task, *s)).max();
            match best {
                Some(score) => ranked.push((pick, score, index)),
                None => left.push((index, pick.task)),
            }
        }
        pick::fit_order(&mut ranked);
        let mut offer: Vec<(usize, pick::Pick)> = ranked
            .into_iter()
            .map(|(pick, _, index)| (index, pick))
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
                let Some((at, _)) = offer
                    .iter()
                    .enumerate()
                    .filter_map(|(at, (_, p))| fit_for(&p.task, session).map(|score| (at, score)))
                    .min_by_key(|(at, score)| {
                        (pick::tier(&offer[*at].1), std::cmp::Reverse(*score), *at)
                    })
                else {
                    continue;
                };
                let pick = offer[at].1.clone();
                let reason = pick.reason();
                let (key, from) = wake.labels(&pick.task).await?;
                let opts = RouteOpts {
                    idle_before: Some(now - crate::service::wake::IDLE_SETTLE),
                    allow_unsanctioned: true,
                    quiet: true,
                    allow: Some(vec![session]),
                    text: Some(text::autonomy_wake_text(
                        WakeTrigger::AutonomyChain,
                        &pick.task,
                        &key,
                        &from,
                        &text::AutonomyDetail::Chain {
                            finished,
                            reason: reason.clone(),
                        },
                    )),
                    autonomy: Some("chain"),
                    reason: Some(reason),
                    ..RouteOpts::default()
                };
                if let RouteOutcome::Routed { .. } = wake
                    .route_with(&pick.task, WakeTrigger::AutonomyChain, None, &opts)
                    .await?
                {
                    routed += 1;
                    offer.remove(at);
                    started(session, &mut allow);
                }
            }
        }
        // A refusal can be about one task (its gap, a session that gave it back), so a task
        // nobody took never stops the later ones: the pass goes on while an idle session is
        // left.
        let mut offer = offer.into_iter();
        while let Some((index, pick)) = offer.next() {
            if allow.is_empty() {
                left.push((index, pick.task));
                left.extend(offer.by_ref().map(|(i, p)| (i, p.task)));
                break;
            }
            let task = &pick.task;
            let urgent = task.priority == Priority::Urgent;
            if !eligible_for(task, &allow) {
                left.push((index, pick.task));
                continue;
            }
            let reason = pick.reason();
            let (key, from) = wake.labels(task).await?;
            // An urgent task goes to a session that has settled, not one idle the idle
            // minutes.
            let idle_before = if urgent {
                now - crate::service::wake::IDLE_SETTLE
            } else {
                now - Duration::minutes(i64::from(a.idle_minutes))
            };
            let task_allow: Vec<SessionId> = allow
                .iter()
                .copied()
                .filter(|session| eligible_for(task, &[*session]))
                .collect();
            let opts = RouteOpts {
                idle_before: Some(idle_before),
                allow_unsanctioned: true,
                quiet: true,
                allow: Some(task_allow),
                text: Some(text::autonomy_wake_text(
                    WakeTrigger::AutonomyPickup,
                    task,
                    &key,
                    &from,
                    &text::AutonomyDetail::Pickup {
                        reason: reason.clone(),
                    },
                )),
                autonomy: Some("pickup"),
                reason: Some(reason),
                ..RouteOpts::default()
            };
            match wake
                .route_with(task, WakeTrigger::AutonomyPickup, None, &opts)
                .await?
            {
                RouteOutcome::Routed { session, .. } => {
                    routed += 1;
                    started(session, &mut allow);
                }
                RouteOutcome::Queued => {}
                // Wake-ups paused or quiet hours: the later tasks wait too, and no run is
                // queued for any of them.
                _ => return Ok(routed),
            }
        }
        left.sort_by_key(|(index, _)| *index);
        let left = left.into_iter().map(|(_, task)| task).collect();
        routed += self.fleet_dispatch(project, eff, status, left, now).await?;
        Ok(routed)
    }

    /// The subscription headroom of `gate`'s account ([`capacity::headroom_of`]), when it has
    /// one.
    fn headroom(
        &self,
        status: &ProjectStatus,
        gate: &SessionGate,
        now: OffsetDateTime,
    ) -> Option<capacity::Headroom> {
        let key = gate.account.as_ref()?;
        let account = status.accounts.iter().find(|a| &a.key == key)?;
        capacity::headroom_of(&account.limits, now)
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
        let candidates = self.resume_tasks(project.id).await?;
        // A parent whose subtasks are being worked on progresses through them: idle time on
        // the parent itself is expected, so it is neither nudged nor stopped. `open` children
        // don't count, so the holder is still nudged to start them.
        let ids: Vec<TaskId> = candidates.iter().map(|t| t.id).collect();
        let busy_parents: HashSet<TaskId> = self
            .store
            .children_of(&ids)
            .await?
            .into_iter()
            .filter(live_child)
            .filter_map(|c| c.parent_id)
            .collect();
        let (mut nudged, mut blocked) = (0, 0);
        // The machines' load as the pass goes: each nudge starts a turn, so a later owner on
        // the same machine sees it (the target verdicts are a snapshot from before the pass).
        let mut load = self.busy_by_host(now).await?;
        let limit = eff.max_parallel_builds();
        for task in candidates {
            if busy_parents.contains(&task.id) {
                continue;
            }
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
            // An owner session that ended while its agent has another live one: the task
            // moves to that session (adopted) and is nudged there.
            let task = if task
                .owner_session_id
                .is_some_and(|o| !status.sessions.iter().any(|g| g.session == o))
            {
                wake.adopt_task(&task).await?.unwrap_or(task)
            } else {
                task
            };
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
            // A failed, held or refused nudge is not a give-up: the next one goes on the
            // backoff below like any unanswered nudge.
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
            let decision = self.lifecycle.resume(
                task.project_id,
                &rules::ResumeInput {
                    now,
                    idle_since: session.turn_state_at.unwrap_or(now),
                    idle_minutes: a.idle_minutes,
                    max_nudges: a.max_nudges,
                    sent,
                    last,
                },
            );
            match decision {
                rules::ResumeAction::Wait => {}
                rules::ResumeAction::Nudge(n) => {
                    if gate.subagents > 0 {
                        count_held(held, &Hold::SubagentWorking, 1);
                        continue;
                    }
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
                    // Read again just before the wake: a subtask taken on during the pass.
                    // shortcut: not in the wake's transaction, so a claim landing in this
                    // instant still lets one nudge through; the stop itself is guarded.
                    if self
                        .store
                        .children_of(&[task.id])
                        .await?
                        .iter()
                        .any(live_child)
                    {
                        continue;
                    }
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
                // Only a custom lifecycle policy stops; the built-in rule keeps nudging.
                rules::ResumeAction::Stop => {
                    if task.status != TaskStatus::Claimed {
                        // A planning task is not blocked: it just stops being nudged.
                        continue;
                    }
                    // A subagent still working is delegated work, not an unanswered nudge:
                    // never block a task (and drop its lease) under a running worker.
                    if gate.subagents > 0 {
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
        self.status_with(project, all, paused).await
    }

    /// Every project's autonomy status, in the order `list_projects` gives them.
    pub async fn status_all(&self) -> StoreResult<Vec<ProjectStatus>> {
        let all = settings::all_effective(&*self.store).await?;
        let paused = self.store.server_settings().await?.wake_paused;
        let ids: Vec<ProjectId> = self
            .store
            .list_projects()
            .await?
            .into_iter()
            .map(|p| p.id)
            .collect();
        let world = self.world(all, paused, None).await?;
        self.statuses(&world, &ids).await
    }

    /// The status of every project whose autonomy is on (an off project is simply off), in
    /// the order `list_projects` gives them. Every project is evaluated in one batch
    /// (`world`), so the reads do not grow with the number of projects.
    pub async fn status_on(&self) -> StoreResult<Vec<ProjectStatus>> {
        let all = settings::all_effective(&*self.store).await?;
        self.status_on_with(&all).await
    }

    /// `status_on` under the settings `all`.
    async fn status_on_with(&self, all: &AllEffective) -> StoreResult<Vec<ProjectStatus>> {
        // `list_projects` orders by key. Autonomy skips hidden and no-longer-visible
        // projects, so they show no status; with no project on, nothing more is read.
        let on: Vec<ProjectId> = self
            .store
            .list_projects()
            .await?
            .into_iter()
            .filter(|p| p.listed() && Mode::parse(all.get(Some(p.id)).autonomy().mode) != Mode::Off)
            .map(|p| p.id)
            .collect();
        if on.is_empty() {
            return Ok(Vec::new());
        }
        let paused = self.store.server_settings().await?.wake_paused;
        let world = self.world(all.clone(), paused, None).await?;
        self.statuses(&world, &on).await
    }

    /// The listed projects whose autonomy resumes, with their idle minutes and nudge
    /// threshold.
    async fn resuming(&self, all: &AllEffective) -> StoreResult<Vec<(ProjectId, u32, u32)>> {
        Ok(self
            .store
            .list_projects()
            .await?
            .into_iter()
            .filter_map(|p| {
                let a = all.get(Some(p.id)).autonomy();
                (p.listed() && Mode::parse(a.mode).resumes()).then_some((
                    p.id,
                    a.idle_minutes,
                    a.max_nudges,
                ))
            })
            .collect())
    }

    /// The nudge reached by each task autonomy is resuming: task → (nudge, of), each under
    /// its home project's mode and threshold. Every resuming project is read, so a card shown
    /// on another project's board (a shared task) still carries its home project's numbers.
    pub async fn nudge_counts(&self) -> StoreResult<HashMap<crate::domain::TaskId, (u32, u32)>> {
        let all = settings::all_effective(&*self.store).await?;
        let resuming = self.resuming(&all).await?;
        if resuming.is_empty() {
            return Ok(HashMap::new());
        }
        let held = self.held_tasks(None).await?;
        Ok(self
            .nudging_in(&held, &resuming)
            .await?
            .into_values()
            .flatten()
            .map(|n| (n.task.id, (n.nudge, n.of)))
            .collect())
    }

    /// Planning and claimed tasks autonomy flags to the human: `work.autonomy_max_nudges`
    /// nudges went out without progress (autonomy keeps nudging them), or a custom lifecycle
    /// policy stopped a planning one. Nothing is blocked, so this is how the UI finds them.
    pub async fn stopped_planning(&self) -> StoreResult<Vec<Nudging>> {
        let all = settings::all_effective(&*self.store).await?;
        let resuming = self.resuming(&all).await?;
        if resuming.is_empty() {
            return Ok(Vec::new());
        }
        let held = self.held_tasks(None).await?;
        let mut nudging = self.nudging_in(&held, &resuming).await?;
        let mut planning: Vec<(Nudging, u32, u32)> = Vec::new();
        for (p, idle_minutes, max_nudges) in &resuming {
            for n in nudging.remove(p).unwrap_or_default() {
                if flaggable(&n.task) && n.task.project_id == *p {
                    planning.push((n, *idle_minutes, *max_nudges));
                }
            }
        }
        self.stopped_of(planning).await
    }

    /// Of `planning` (each nudging planning or claimed task with its home project's idle
    /// minutes and nudge threshold), those flagged ([`rules::flagged`]), and the planning ones
    /// a custom lifecycle policy stopped, at a real intervention point.
    async fn stopped_of(&self, planning: Vec<(Nudging, u32, u32)>) -> StoreResult<Vec<Nudging>> {
        let (flagged, rest): (Vec<_>, Vec<_>) = planning
            .into_iter()
            .partition(|(n, _, max_nudges)| rules::flagged(n.nudge, *max_nudges));
        let mut out: Vec<Nudging> = flagged.into_iter().map(|(n, _, _)| n).collect();
        let planning: Vec<_> = rest
            .into_iter()
            .filter(|(n, _, _)| n.task.status == TaskStatus::Planning)
            .collect();
        if planning.is_empty() {
            return Ok(out);
        }
        let now = self.clock.now();
        let owners: Vec<SessionId> = planning
            .iter()
            .filter_map(|(n, _, _)| n.task.owner_session_id)
            .collect();
        let sessions: HashMap<SessionId, Session> = if owners.is_empty() {
            HashMap::new()
        } else {
            self.store
                .get_sessions(&owners)
                .await?
                .into_iter()
                .map(|s| (s.id, s))
                .collect()
        };
        for (n, idle_minutes, max_nudges) in planning {
            // A real intervention point only: the owner is between turns (not busy, not
            // reserved for a wake about to start one) and the resume rule, with the full
            // idle interval, says stop.
            let Some(s) = n.task.owner_session_id.and_then(|o| sessions.get(&o)) else {
                continue;
            };
            if s.turn_state != TurnState::Idle || s.wake_until.is_some_and(|u| u > now) {
                continue;
            }
            let Some(idle_since) = s.turn_state_at else {
                continue;
            };
            let decision = self.lifecycle.resume(
                n.task.project_id,
                &rules::ResumeInput {
                    now,
                    idle_since,
                    idle_minutes,
                    max_nudges,
                    sent: n.nudge,
                    last: n.last,
                },
            );
            if decision == rules::ResumeAction::Stop {
                out.push(n);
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

    /// Wake now (the Needs you entry "N tasks waiting on agents"): routes every open task
    /// pick up would offer in `project`, those waiting out the backoff too, in the pick order,
    /// as the human's `StartNow`. A human trigger skips the session caps and the task gap,
    /// and autonomy's own holds (usage cap, build cap, API budget) do not apply; paused
    /// wake-ups and quiet hours still hold it as they hold any Start now. Each task goes to
    /// a free, eligible session. Returns how many were routed.
    pub async fn wake_now(&self, project: ProjectId) -> StoreResult<u32> {
        let Some(wake) = &self.wake else {
            return Ok(0);
        };
        let now = self.clock.now();
        let all = settings::all_effective(&*self.store).await?;
        let (mut picks, waiting) = self
            .pickup_candidates(project, all.get(Some(project)), now)
            .await?;
        let ids: Vec<TaskId> = waiting.iter().map(|(t, _)| t.id).collect();
        let unblocks: HashMap<TaskId, u32> = if ids.is_empty() {
            HashMap::new()
        } else {
            self.store
                .autonomy_unblocks(&ids)
                .await?
                .into_iter()
                .collect()
        };
        picks.extend(waiting.into_iter().map(|(t, _)| {
            let n = unblocks.get(&t.id).copied().unwrap_or(0);
            pick::Pick::open(t, n)
        }));
        pick::order(&mut picks);
        let mut routed = 0;
        for p in picks {
            let opts = RouteOpts {
                allow_unsanctioned: true,
                quiet: true,
                reason: Some(format!("Wake now, {}", p.reason())),
                ..RouteOpts::default()
            };
            match wake
                .route_with(&p.task, WakeTrigger::StartNow, None, &opts)
                .await?
            {
                RouteOutcome::Routed { .. } => routed += 1,
                RouteOutcome::Queued => {}
                _ => break,
            }
        }
        Ok(routed)
    }

    /// `project`'s status, evaluated alone.
    async fn status_with(
        &self,
        project: ProjectId,
        all: AllEffective,
        wake_paused: bool,
    ) -> StoreResult<ProjectStatus> {
        let world = self.world(all, wake_paused, Some(project)).await?;
        Ok(self
            .statuses(&world, &[project])
            .await?
            .pop()
            .expect("one status per project"))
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
        self.budget_of(project, total, limit_usd, since).await
    }

    /// The budget of `project` (all projects for `None`) from its API-billed usage since
    /// `since`, `total`: the model of its unpriced usage is read only when it has some.
    async fn budget_of(
        &self,
        project: Option<ProjectId>,
        total: crate::store::UsageRow,
        limit_usd: u32,
        since: OffsetDateTime,
    ) -> StoreResult<ApiBudget> {
        let unpriced_model = if total.unpriced > 0 {
            let filter = UsageFilter {
                from: Some(since),
                project,
                billing: Some(Billing::Api),
                ..UsageFilter::default()
            };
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

/// Whether an agent on `host` with `harness` meets `task`'s eligibility.
fn fits(task: &Task, host: &str, harness: &str) -> bool {
    let e = &task.eligibility;
    e.host.as_deref().is_none_or(|h| h == host) && e.harness.as_deref().is_none_or(|h| h == harness)
}

/// Whether a deferred wake with `trigger` asks its session to fix a task it holds (finish
/// before start: such a session is not offered new work).
fn own_fix(trigger: WakeTrigger) -> bool {
    matches!(
        trigger,
        WakeTrigger::ReviewActivity
            | WakeTrigger::CiFailing
            | WakeTrigger::BlockedClean
            | WakeTrigger::PrConflict
            | WakeTrigger::Restack
            | WakeTrigger::Dequeued
    )
}

/// A task the "No progress" flag can show for: one autonomy resumes.
fn flaggable(t: &Task) -> bool {
    matches!(t.status, TaskStatus::Planning | TaskStatus::Claimed)
}

/// A subtask being worked on: its parent's progress is its own, so the parent is left alone.
/// An `open` one does not count: its holder is still nudged to start it.
fn live_child(c: &Task) -> bool {
    matches!(
        c.status,
        TaskStatus::Planning
            | TaskStatus::Claimed
            | TaskStatus::Blocked
            | TaskStatus::Review
            | TaskStatus::Delivering
    )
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
