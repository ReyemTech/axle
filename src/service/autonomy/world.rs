//! One status evaluation over many projects in a fixed number of store reads.
//!
//! [`World`] holds what every project's evaluation shares (the live sessions with their
//! machines' load, the open subagents, the settings, and every project's own claimed and
//! planning tasks), each read once. The per-project reads (API spend, session billing and
//! accounts, resume nudge counts, pick up candidates) are batched across the evaluated
//! projects, so a server with a hundred projects whose autonomy is on costs the same reads as
//! one with ten. Only data-dependent reads remain per item: a held task's owner that is not
//! a live session (one batched read), and the model of unpriced API usage (one read per
//! project that has some).

use std::collections::{BTreeMap, HashMap};

use time::{Duration, OffsetDateTime};

use crate::domain::{
    Agent, Billing, Priority, Project, ProjectId, Session, SessionId, Task, TaskId, TaskStatus,
    TurnState, WakeTrigger,
};
use crate::service::settings::AllEffective;
use crate::settings::{AutonomySettings, Effective};
use crate::store::{AccountKey, AccountLimit, StoreResult, TaskFilter, UsageFilter, UsageGroup};

use super::limits::{self, GateVerdict};
use super::pick::{self, Pick};
use super::rules::{self, Hold, Mode};
use super::{
    AccountStatus, AutonomyService, HostLoad, Nudging, OPEN_TASKS_READ, ProjectStatus, Resolved,
    SessionGate, Waiting, api_holds, only_account, project_gates, waiting_reason,
};

/// What pick up may offer in one project, in the pick order, and the open tasks waiting out
/// the backoff before their next offer, with when.
pub(super) type Pickup = (Vec<Pick>, Vec<(Task, String)>);

/// The reads every project's evaluation shares, each made once.
pub(super) struct World {
    pub now: OffsetDateTime,
    pub all: AllEffective,
    pub wake_paused: bool,
    /// The one project this evaluation is for, when it is for one: the task and spend reads
    /// are then that project's only, so evaluating projects one at a time (the autonomy
    /// pass, which must see each project's wakes before the next) costs what it did.
    pub only: Option<ProjectId>,
    /// Every project (`list_projects`), by id.
    pub projects: HashMap<ProjectId, Project>,
    /// Live sessions (heard from within `presence_stale`) with their agents, oldest first.
    pub live: Vec<(Agent, Session)>,
    /// Live sessions mid-turn or reserved for a wake, by machine.
    pub busy: HashMap<String, u32>,
    /// Open subagents (delegations) per session.
    pub subagents: HashMap<SessionId, u32>,
    /// Each project's own (not shared) claimed, then planning tasks.
    pub held: HashMap<ProjectId, Vec<Task>>,
}

/// Live sessions mid-turn or reserved for a wake (about to start one), counted by their
/// agent's machine, of `sessions` (already live).
pub(super) fn busy_of<'a>(
    sessions: impl Iterator<Item = &'a (Agent, Session)>,
    now: OffsetDateTime,
) -> HashMap<String, u32> {
    let mut out = HashMap::new();
    for (agent, session) in sessions {
        let reserved = session.wake_until.is_some_and(|u| u > now);
        if session.turn_state == TurnState::Busy || reserved {
            *out.entry(agent.host.clone()).or_insert(0) += 1;
        }
    }
    out
}

impl AutonomyService {
    /// The shared reads of one evaluation (of `only`, when set; see `World::only`).
    pub(super) async fn world(
        &self,
        all: AllEffective,
        wake_paused: bool,
        only: Option<ProjectId>,
    ) -> StoreResult<World> {
        let now = self.clock.now();
        let projects = self
            .store
            .list_projects()
            .await?
            .into_iter()
            .map(|p| (p.id, p))
            .collect();
        let live = self
            .store
            .list_live_sessions(now - self.presence_stale)
            .await?;
        let busy = busy_of(live.iter(), now);
        let mut subagents = HashMap::new();
        for d in self.store.open_delegations(now).await? {
            *subagents.entry(d.session_id).or_insert(0) += 1;
        }
        let held = self.held_tasks(only).await?;
        Ok(World {
            now,
            all,
            wake_paused,
            only,
            projects,
            live,
            busy,
            subagents,
            held,
        })
    }

    /// Every project's own claimed, then planning tasks (each in `list_tasks` order), in two
    /// reads; `only`: that project's (and those shared into it, filed under their home). A
    /// task shared with other projects is its home project's only: only that project's
    /// autonomy setting, limits and thresholds apply to it.
    pub(super) async fn held_tasks(
        &self,
        only: Option<ProjectId>,
    ) -> StoreResult<HashMap<ProjectId, Vec<Task>>> {
        let mut out: HashMap<ProjectId, Vec<Task>> = HashMap::new();
        for status in [TaskStatus::Claimed, TaskStatus::Planning] {
            for task in self
                .store
                .list_tasks(&TaskFilter {
                    project: only,
                    status: Some(status),
                    ..TaskFilter::default()
                })
                .await?
            {
                out.entry(task.project_id).or_default().push(task);
            }
        }
        Ok(out)
    }

    /// The status of each of `projects` (in that order) against `world`.
    pub(super) async fn statuses(
        &self,
        world: &World,
        projects: &[ProjectId],
    ) -> StoreResult<Vec<ProjectStatus>> {
        if projects.is_empty() {
            return Ok(Vec::new());
        }
        let now = world.now;
        let local_now = self.clock.local_now();
        let since = self.today_starts();

        // API spend: every project's in one read, the owner-wide budget in one more.
        let spend = self.api_spend(world.only, since).await?;
        let api_budget_all = match world.all.get(None).autonomy_budget_all_usd() {
            Some(usd) => Some(self.api_budget(None, usd, since).await?),
            None => None,
        };
        let mut budgets = HashMap::new();
        for &p in projects {
            let a = world.all.get(Some(p)).autonomy();
            let total = spend.get(&p).cloned().unwrap_or_default();
            let budget = self
                .budget_of(Some(p), total, a.daily_budget_usd, since)
                .await?;
            budgets.insert(p, budget);
        }

        let resuming: Vec<(ProjectId, u32, u32)> = projects
            .iter()
            .filter_map(|&p| {
                let a = world.all.get(Some(p)).autonomy();
                Mode::parse(a.mode)
                    .resumes()
                    .then_some((p, a.idle_minutes, a.max_nudges))
            })
            .collect();
        let mut nudging = self.nudging_in(&world.held, &resuming).await?;

        let gate_in: Vec<(ProjectId, Vec<Hold>)> = projects
            .iter()
            .map(|&p| (p, api_holds(&budgets[&p], api_budget_all.as_ref())))
            .collect();
        let mut gates = self.gates_in(world, &gate_in).await?;

        let picking: Vec<(ProjectId, &Effective)> = projects
            .iter()
            .map(|&p| (p, world.all.get(Some(p))))
            .filter(|(_, eff)| Mode::parse(eff.autonomy().mode).picks_up())
            .collect();
        let mut pickup = self.pickup_many(&picking, now).await?;

        let mut out = Vec::with_capacity(projects.len());
        for (p, api_holds) in gate_in {
            let eff = world.all.get(Some(p));
            let autonomy = eff.autonomy();
            let (accounts, sessions) = gates.remove(&p).unwrap_or_default();
            let holds = project_gates(eff, world.wake_paused, local_now);
            let (offer, not_offered) = pickup.remove(&p).unwrap_or_default();
            let tasks: Vec<&Task> = offer
                .iter()
                .map(|o| &o.task)
                .chain(not_offered.iter().map(|(t, _)| t))
                .collect();
            let waiting = tasks.iter().map(|t| t.created_at).min().and_then(|since| {
                let reason = waiting_reason(&tasks, &holds, &sessions, local_now.offset())?;
                Some(Waiting {
                    count: u32::try_from(offer.len() + not_offered.len()).unwrap_or(u32::MAX),
                    reason,
                    since,
                })
            });
            out.push(ProjectStatus {
                project: p,
                mode: Mode::parse(autonomy.mode),
                holds,
                api_holds,
                api_budget: budgets.remove(&p).expect("every project has a budget"),
                api_budget_all: api_budget_all.clone(),
                nudging: nudging.remove(&p).unwrap_or_default(),
                not_offered,
                waiting,
                accounts,
                sessions,
                limit_percent: autonomy.limit_percent,
            });
        }
        Ok(out)
    }

    /// API-billed usage since `since`, by project (of `only`, when set), in one read.
    async fn api_spend(
        &self,
        only: Option<ProjectId>,
        since: OffsetDateTime,
    ) -> StoreResult<HashMap<ProjectId, crate::store::UsageRow>> {
        let filter = UsageFilter {
            from: Some(since),
            project: only,
            billing: Some(Billing::Api),
            ..UsageFilter::default()
        };
        Ok(self
            .store
            .usage_summary(&filter, UsageGroup::Project)
            .await?
            .into_iter()
            .filter_map(|r| {
                let p = r.key.as_deref()?.parse::<ProjectId>().ok()?;
                Some((p, r))
            })
            .collect())
    }

    /// The live sessions each of `projects` may wake (its agents', then the owners of its
    /// own held tasks wherever their agent lives) and their spend gates, with the accounts
    /// they use; `projects` pairs each with its API holds. One read each for the sessions'
    /// billing and accounts, one per machine for its limit readings (cached), and one for
    /// held tasks' owners that are not live sessions.
    async fn gates_in(
        &self,
        world: &World,
        projects: &[(ProjectId, Vec<Hold>)],
    ) -> StoreResult<HashMap<ProjectId, (Vec<AccountStatus>, Vec<SessionGate>)>> {
        let now = world.now;
        let stale = now - self.presence_stale;
        let live_by_id: HashMap<SessionId, &(Agent, Session)> =
            world.live.iter().map(|e| (e.1.id, e)).collect();
        // A held task's owner that is not a live session here (hidden, or its agent folded):
        // read once for every project, as `get_session` would.
        let mut missing: Vec<SessionId> = Vec::new();
        for (p, _) in projects {
            for task in world.held.get(p).into_iter().flatten() {
                if let Some(owner) = task.owner_session_id
                    && !live_by_id.contains_key(&owner)
                    && !missing.contains(&owner)
                {
                    missing.push(owner);
                }
            }
        }
        let mut others: HashMap<SessionId, (Agent, Session)> = HashMap::new();
        if !missing.is_empty() {
            for session in self.store.get_sessions(&missing).await? {
                if session.last_heartbeat_at < stale {
                    continue;
                }
                if let Some(agent) = self.store.get_agent(session.agent_id).await? {
                    others.insert(session.id, (agent, session));
                }
            }
        }

        let mut targets: Vec<(ProjectId, Vec<(Agent, Session)>)> = Vec::new();
        for (p, _) in projects {
            let mut live: Vec<(Agent, Session)> = world
                .live
                .iter()
                .filter(|(a, _)| a.project_id == Some(*p))
                .cloned()
                .collect();
            for task in world.held.get(p).into_iter().flatten() {
                let Some(owner) = task.owner_session_id else {
                    continue;
                };
                if live.iter().any(|(_, s)| s.id == owner) {
                    continue;
                }
                let found = live_by_id
                    .get(&owner)
                    .map(|e| (*e).clone())
                    .or_else(|| others.get(&owner).cloned());
                if let Some(entry) = found {
                    live.push(entry);
                }
            }
            targets.push((*p, live));
        }

        let mut ids: Vec<SessionId> = targets
            .iter()
            .flat_map(|(_, l)| l.iter().map(|(_, s)| s.id))
            .collect();
        ids.sort();
        ids.dedup();
        let (billing, reported): (
            BTreeMap<SessionId, Billing>,
            BTreeMap<SessionId, AccountKey>,
        ) = if ids.is_empty() {
            (BTreeMap::new(), BTreeMap::new())
        } else {
            (
                self.store
                    .session_billing(&ids)
                    .await?
                    .into_iter()
                    .collect(),
                self.store
                    .session_accounts(&ids)
                    .await?
                    .into_iter()
                    .collect(),
            )
        };
        let mut by_host: BTreeMap<String, Vec<AccountLimit>> = BTreeMap::new();
        for (_, live) in &targets {
            for (agent, _) in live {
                if !by_host.contains_key(&agent.host) {
                    let rows = self.store.account_limits(Some(&agent.host)).await?;
                    by_host.insert(agent.host.clone(), rows);
                }
            }
        }

        let mut out = HashMap::new();
        for ((p, api_holds), (_, live)) in projects.iter().zip(targets) {
            let Some(key) = self.project_key(world, *p).await? else {
                out.insert(*p, (Vec::new(), Vec::new()));
                continue;
            };
            let eff = world.all.get(Some(*p));
            let host = HostLoad {
                busy: world.busy.clone(),
                limit: eff.max_parallel_builds(),
                subagents: world.subagents.clone(),
            };
            let ctx = GateCtx {
                key: &key,
                eff: &eff.autonomy(),
                api_holds,
                host: &host,
                billing: &billing,
                reported: &reported,
                by_host: &by_host,
                now,
                offset: self.clock.local_offset(now),
            };
            out.insert(*p, ctx.gates(&live));
        }
        Ok(out)
    }

    /// `project`'s key: from the shared project list, or read (a project it does not list).
    async fn project_key(&self, world: &World, project: ProjectId) -> StoreResult<Option<String>> {
        if let Some(p) = world.projects.get(&project) {
            return Ok(Some(p.key.clone()));
        }
        Ok(self.store.get_project(project).await?.map(|p| p.key))
    }

    /// The claimed and planning tasks of each of `projects` (with its idle minutes and
    /// nudge threshold) that have resume nudges since their re-arm point, from `held`: two
    /// reads for every project together (the marks, then the nudges).
    pub(super) async fn nudging_in(
        &self,
        held: &HashMap<ProjectId, Vec<Task>>,
        projects: &[(ProjectId, u32, u32)],
    ) -> StoreResult<HashMap<ProjectId, Vec<Nudging>>> {
        // Only a project's own tasks: a task shared into it is nudged (and counted) under its
        // home project's settings, as `resume_pass` does.
        let owned: Vec<(ProjectId, u32, u32, &Task)> = projects
            .iter()
            .flat_map(|&(p, idle, max)| {
                held.get(&p)
                    .into_iter()
                    .flatten()
                    .filter(|t| t.owner_agent_id.is_some())
                    .map(move |t| (p, idle, max, t))
            })
            .collect();
        let mut out: HashMap<ProjectId, Vec<Nudging>> = HashMap::new();
        if owned.is_empty() {
            return Ok(out);
        }
        let pairs: Vec<(TaskId, crate::domain::AgentId)> = owned
            .iter()
            .filter_map(|(_, _, _, t)| t.owner_agent_id.map(|a| (t.id, a)))
            .collect();
        let marks: HashMap<TaskId, crate::store::AutonomyMarks> = self
            .store
            .autonomy_marks_many(&pairs)
            .await?
            .into_iter()
            .collect();
        let since: Vec<(TaskId, OffsetDateTime)> = owned
            .iter()
            .map(|(_, _, _, t)| {
                let m = marks.get(&t.id).copied().unwrap_or_default();
                (t.id, m.progress_at.max(m.rearm_at).unwrap_or(t.created_at))
            })
            .collect();
        let sent: HashMap<TaskId, crate::store::TaskWakes> = self
            .store
            .autonomy_wake_counts(&since, Some(&[WakeTrigger::AutonomyResume]))
            .await?
            .into_iter()
            .map(|w| (w.task, w))
            .collect();
        for (p, _, max_nudges, task) in owned {
            let Some(w) = sent.get(&task.id).filter(|w| w.sent > 0) else {
                continue;
            };
            out.entry(p).or_default().push(Nudging {
                task: task.clone(),
                nudge: w.sent,
                of: max_nudges,
                next_at: Some(w.last + rules::gap(w.sent)),
                last: Some(w.last),
            });
        }
        Ok(out)
    }

    /// The open tasks pick up may offer now in each of `projects` (with its settings), in the
    /// pick order ([`pick::order`]), and those waiting out the backoff before their next
    /// offer: the rules of `pickup_candidates`, in six reads for every project together.
    pub(super) async fn pickup_many(
        &self,
        projects: &[(ProjectId, &Effective)],
        now: OffsetDateTime,
    ) -> StoreResult<HashMap<ProjectId, Pickup>> {
        let mut out: HashMap<ProjectId, Pickup> = HashMap::new();
        if projects.is_empty() {
            return Ok(out);
        }
        let ids: Vec<ProjectId> = projects.iter().map(|(p, _)| *p).collect();
        let mut candidates: HashMap<ProjectId, Vec<Task>> = HashMap::new();
        for (p, task) in self
            .store
            .autonomy_open_tasks_many(&ids, now, OPEN_TASKS_READ)
            .await?
        {
            candidates.entry(p).or_default().push(task);
        }
        let all: Vec<TaskId> = candidates.values().flatten().map(|t| t.id).collect();
        let reopened: HashMap<TaskId, OffsetDateTime> = if all.is_empty() {
            HashMap::new()
        } else {
            self.store
                .autonomy_reopened_at(&all)
                .await?
                .into_iter()
                .collect()
        };
        // Since when each task has been waiting for a taker: its creation, its newest release
        // or approval, or (a lapsed claim) the end of its lease.
        let open_since = |task: &Task| {
            let mut since = task.created_at;
            if let Some(at) = reopened.get(&task.id) {
                since = since.max(*at);
            }
            if matches!(task.status, TaskStatus::Claimed | TaskStatus::Planning)
                && let Some(lapsed) = task.lease_expires_at
            {
                since = since.max(lapsed);
            }
            since
        };
        let sit_of = |task: &Task, idle: Duration| {
            // An urgent task sits only `URGENT_SIT`, not the idle minutes.
            if task.priority == Priority::Urgent {
                rules::URGENT_SIT
            } else {
                idle
            }
        };
        let idle_of = |eff: &Effective| Duration::minutes(i64::from(eff.autonomy().idle_minutes));
        // The wakes of every task that has sat long enough: any sent within its sit, and the
        // pick ups and chains sent since it became open (its offers, which set the backoff).
        let mut recent_q = Vec::new();
        let mut offered_q = Vec::new();
        for (p, eff) in projects {
            for task in candidates.get(p).into_iter().flatten() {
                let sit = sit_of(task, idle_of(eff));
                if now - open_since(task) >= sit {
                    recent_q.push((task.id, now - sit));
                    offered_q.push((task.id, open_since(task)));
                }
            }
        }
        let offers = [WakeTrigger::AutonomyPickup, WakeTrigger::AutonomyChain];
        let count = |rows: Vec<crate::store::TaskWakes>| -> HashMap<TaskId, u32> {
            rows.into_iter().map(|w| (w.task, w.sent)).collect()
        };
        let (recent, recent_offers, offered): (
            HashMap<TaskId, u32>,
            HashMap<TaskId, u32>,
            HashMap<TaskId, crate::store::TaskWakes>,
        ) = if recent_q.is_empty() {
            (HashMap::new(), HashMap::new(), HashMap::new())
        } else {
            (
                count(self.store.autonomy_wake_counts(&recent_q, None).await?),
                count(
                    self.store
                        .autonomy_wake_counts(&recent_q, Some(&offers))
                        .await?,
                ),
                self.store
                    .autonomy_wake_counts(&offered_q, Some(&offers))
                    .await?
                    .into_iter()
                    .map(|w| (w.task, w))
                    .collect(),
            )
        };
        let offset = self.clock.local_offset(now);
        let mut due: HashMap<ProjectId, Vec<Task>> = HashMap::new();
        for (p, eff) in projects {
            let mut waiting = Vec::new();
            for task in candidates.remove(p).unwrap_or_default() {
                if now - open_since(&task) < sit_of(&task, idle_of(eff)) {
                    continue;
                }
                match offered.get(&task.id) {
                    // Never offered since it became open: once no wake of any kind went out
                    // for it within its sit (the new-task fan-out gets the first chance).
                    None => {
                        if recent.get(&task.id).copied().unwrap_or(0) == 0 {
                            due.entry(*p).or_default().push(task);
                        }
                    }
                    // Offered and not claimed: offered again on the nudge backoff, for as
                    // long as it stays open, and never within its sit of another wake for it
                    // (a Start now, the queue).
                    Some(w) => {
                        let next = w.last + rules::gap(w.sent);
                        let others = recent.get(&task.id).copied().unwrap_or(0)
                            > recent_offers.get(&task.id).copied().unwrap_or(0);
                        if others {
                            continue;
                        }
                        if now >= next {
                            due.entry(*p).or_default().push(task);
                        } else {
                            let at = next.to_offset(offset);
                            waiting.push((
                                task,
                                format!(
                                    "Offered {} time{}, not claimed yet; offered again at \
                                     {:02}:{:02}",
                                    w.sent,
                                    if w.sent == 1 { "" } else { "s" },
                                    at.hour(),
                                    at.minute()
                                ),
                            ));
                        }
                    }
                }
            }
            out.insert(*p, (Vec::new(), waiting));
        }
        // Rule 2 of the pick order: how many tasks wait on each, in one read.
        let ids: Vec<TaskId> = due.values().flatten().map(|t| t.id).collect();
        let unblocks: HashMap<TaskId, u32> = if ids.is_empty() {
            HashMap::new()
        } else {
            self.store
                .autonomy_unblocks(&ids)
                .await?
                .into_iter()
                .collect()
        };
        for (p, tasks) in due {
            let mut offer: Vec<Pick> = tasks
                .into_iter()
                .map(|t| {
                    let n = unblocks.get(&t.id).copied().unwrap_or(0);
                    Pick::open(t, n)
                })
                .collect();
            pick::order(&mut offer);
            out.entry(p).or_default().0 = offer;
        }
        Ok(out)
    }
}

/// What one project's spend gates read, shared by its sessions.
struct GateCtx<'a> {
    key: &'a str,
    eff: &'a AutonomySettings,
    api_holds: &'a [Hold],
    host: &'a HostLoad,
    billing: &'a BTreeMap<SessionId, Billing>,
    reported: &'a BTreeMap<SessionId, AccountKey>,
    by_host: &'a BTreeMap<String, Vec<AccountLimit>>,
    now: OffsetDateTime,
    offset: time::UtcOffset,
}

impl GateCtx<'_> {
    /// The spend gate of each of `live` (the project's sessions), and the accounts they use.
    fn gates(&self, live: &[(Agent, Session)]) -> (Vec<AccountStatus>, Vec<SessionGate>) {
        let (eff, now, offset) = (self.eff, self.now, self.offset);
        let mut accounts: BTreeMap<AccountKey, AccountStatus> = BTreeMap::new();
        let mut gates = Vec::with_capacity(live.len());
        let none = Vec::new();
        for (agent, session) in live {
            let rows = self.by_host.get(&agent.host).unwrap_or(&none);
            let billing = self
                .billing
                .get(&session.id)
                .copied()
                .unwrap_or(Billing::Unknown);
            let who = format!("{}/{}/{}", self.key, agent.host, agent.harness);
            let fallback = format!("{} ({})", limits::harness_name(&agent.harness), agent.host);
            let resolved = match self.reported.get(&session.id) {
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
                        self.api_holds,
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
                        self.api_holds,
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
                        self.api_holds,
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
            let busy = self.host.busy.get(&agent.host).copied().unwrap_or(0);
            let subagents = self.host.subagents.get(&session.id).copied().unwrap_or(0);
            // Subagents at the build cap come first, so no other hold may hide them.
            let target = if subagents >= self.host.limit {
                GateVerdict::Hold(Hold::SubagentWorking)
            } else if busy >= self.host.limit {
                GateVerdict::Hold(Hold::HostBusy {
                    host: agent.host.clone(),
                    busy,
                    limit: self.host.limit,
                })
            } else {
                verdict.clone()
            };
            gates.push(SessionGate {
                session: session.id,
                subagents,
                agent: agent.id,
                host: agent.host.clone(),
                harness: agent.harness.clone(),
                who,
                billing,
                account,
                verdict,
                target,
            });
        }
        (accounts.into_values().collect(), gates)
    }
}
