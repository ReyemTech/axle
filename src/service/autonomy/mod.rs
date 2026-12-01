//! Autonomy: Axle keeps a project's agents working until its tasks are done (resume, pick
//! up, chain), inside the subscription gate, the API budget and every existing wake gate.
//! See `docs/superpowers/specs/2026-12-01-autonomy-design.md`.
//!
//! This release only reads: [`AutonomyService::status`] evaluates a project's mode, its
//! gates and its API budget from the store, the same evaluation the autonomy pass will act
//! on. Nothing here wakes a session yet.

pub mod limits;
pub mod rules;

use std::sync::Arc;

use time::OffsetDateTime;

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::domain::{Billing, ProjectId, Task, TaskStatus, WakeKind, WakeOutcome, WakeTrigger};
use crate::service::settings::{self, AllEffective};
use crate::settings::Effective;
use crate::store::{AttemptQuery, Store, StoreResult, TaskFilter, UsageFilter, UsageGroup};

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
}

pub struct AutonomyService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
}

impl AutonomyService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, _cfg: &ServerConfig) -> Self {
        Self { store, clock }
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
        Ok(ProjectStatus {
            project,
            mode,
            holds,
            api_holds,
            api_budget,
            api_budget_all,
            nudging,
            not_offered: Vec::new(),
        })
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
