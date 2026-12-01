//! Autonomy: Axle keeps a project's agents working until its tasks are done (resume, pick
//! up, chain), inside the subscription gate, the API budget and every existing wake gate.
//! See `docs/superpowers/specs/2026-12-01-autonomy-design.md`.
//!
//! This release only reads: [`AutonomyService::status`] evaluates a project's mode, its
//! gates, its API budget and each live session's spend gate (the subscription limits of its
//! account, or the API budget) from the store, the same evaluation the autonomy pass will
//! act on. Nothing here wakes a session yet.

pub mod limits;
pub mod rules;
pub mod text;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use time::{Duration, OffsetDateTime};

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::domain::{
    Agent, Billing, ProjectId, Session, SessionId, Task, TaskStatus, TurnState, WakeKind,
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
}

/// Whether one live session may take an autonomous turn, by its billing.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionGate {
    pub session: SessionId,
    /// `<project>/<host>/<harness>`.
    pub who: String,
    pub billing: Billing,
    /// The account it resolves to, when its billing needs one.
    pub account: Option<AccountKey>,
    /// Its spend gate: the subscription limits of its account, or the API budget.
    pub verdict: GateVerdict,
    /// Whether an autonomous wake may go to it at all (every autonomous wake checks this):
    /// its machine under `work.max_parallel_builds` busy sessions, no subagent of it still
    /// open (a worker is never cut off), then its spend gate.
    pub target: GateVerdict,
}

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

pub struct AutonomyService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    /// Sessions whose last heartbeat is older than this are not live.
    presence_stale: Duration,
}

impl AutonomyService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, cfg: &ServerConfig) -> Self {
        Self {
            store,
            clock,
            presence_stale: cfg.presence_stale,
        }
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
        Ok(ProjectStatus {
            project,
            mode,
            holds,
            api_holds,
            api_budget,
            api_budget_all,
            nudging,
            not_offered: Vec::new(),
            accounts,
            sessions,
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
        let live: Vec<(Agent, Session)> = self
            .store
            .list_sessions(Some(project))
            .await?
            .into_iter()
            .filter(|(_, s)| s.last_heartbeat_at >= now - self.presence_stale)
            .collect();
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
                        }
                    });
                    entry.sessions.push(session.id);
                    (Some(k), verdict)
                }
            };
            let busy = host.busy.get(&agent.host).copied().unwrap_or(0);
            let target = if busy >= host.limit {
                GateVerdict::Hold(Hold::HostBusy {
                    host: agent.host.clone(),
                    busy,
                    limit: host.limit,
                })
            } else if host.subagents.contains(&session.id) {
                GateVerdict::Hold(Hold::SubagentWorking)
            } else {
                verdict.clone()
            };
            gates.push(SessionGate {
                session: session.id,
                who,
                billing,
                account,
                verdict,
                target,
            });
        }
        Ok((accounts.into_values().collect(), gates))
    }

    /// Live sessions mid-turn, counted by their agent's machine: what
    /// `work.max_parallel_builds` limits.
    pub async fn busy_by_host(&self, now: OffsetDateTime) -> StoreResult<HashMap<String, u32>> {
        let mut out = HashMap::new();
        for (agent, session) in self.store.list_sessions(None).await? {
            if session.last_heartbeat_at >= now - self.presence_stale
                && session.turn_state == TurnState::Busy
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
                });
            }
        }
        Ok(out)
    }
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
