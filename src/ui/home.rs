//! Home (UI rework, spec D.1): an attention-first dashboard that answers, in order: is
//! anything waiting on me, is anything stuck that is not on me, which project is healthy,
//! who is working on what, and what just finished.
//!
//! - **Needs you**: the decisions waiting on the human (plans, requests, replies, blocked on
//!   you, ...), the first five as rows with their primary action, from the shared snapshot
//!   the top bar is counted from (`transport::snapshot`), so Home builds no Needs you of its
//!   own.
//! - **Stuck**: what is stuck or broken and not the human's decision: the problem cards of
//!   Needs you (CI failing, PR conflict, stalled, ...), tasks blocked on something other than
//!   the human, claims whose lease ran out, and projects whose autonomy is held.
//! - **Projects**: one row per project with its counts by state (each links to the board),
//!   live agents, autonomy and delivery health.
//! - **Agents**: live first; stale ones behind a labelled toggle.
//! - **Recent**: tasks finished in the last two hours.
//! - **Delivery health**: one line above Projects, the last 30 days' follow-up rate, owner
//!   wait and first push to deployed (`service::process_metrics::summary`), linking to
//!   Metrics; left out while the scope has none of them.
//!
//! Everything follows the project scope (`?project=`, else the remembered one). Two regions
//! re-fetch themselves: Needs you and Stuck on each pushed `pulse` (the snapshot is current
//! then) and the rest on `overview`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use askama::Template;
use axum::Extension;
use axum::extract::{Query, State};
use axum::response::Response;
use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use super::SessionCtx;
use super::activity::{FinishedRow, finished_rows};
use super::components::{ConfirmDialog, Nav, Shell};
use super::needs::{Class, NeedCard};
use super::transport::Snapshot;
use super::views::{
    AGENT_WINDOW, BoardQuery, Labels, ProjectLabel, UiResult, ago, board_filter, html,
};
use crate::domain::{AgentId, ProjectId, SessionId, Task, TaskId, TaskStatus, WaitingOn};
use crate::http::AppState;
use crate::service::settings;
use crate::store::{DoneFilter, TaskFilter, TaskOrder};

/// Needs you rows Home shows; the rest are a link away.
pub const NEEDS_SHOWN: usize = 5;
/// Stuck rows Home shows.
pub const STUCK_SHOWN: usize = 6;
/// Recent lists tasks finished within this window ...
pub const RECENT_WINDOW: Duration = Duration::hours(2);
/// ... at most this many.
pub const RECENT_LIMIT: u32 = 8;

#[derive(Deserialize, Default)]
pub struct HomeQuery {
    /// A project id or key; blank is All projects. Absent: the remembered scope.
    #[serde(default)]
    pub project: Option<String>,
}

/// The scope Home shows.
struct Scope {
    id: Option<ProjectId>,
    key: Option<String>,
    /// The project's name, or "All projects".
    name: String,
    /// What the page's own URLs carry as `project=`: the id, blank for an explicit All
    /// projects, `None` when nothing chose a scope.
    param: Option<String>,
}

impl Scope {
    async fn of(state: &AppState, session: &SessionCtx, url: Option<String>) -> UiResult<Self> {
        let chosen = super::nav::scoped_project(state, session, url).await?;
        let project = board_filter(
            &*state.store,
            &BoardQuery {
                project: chosen.clone(),
                expand: None,
                priority: None,
            },
        )
        .await?;
        let param = project
            .as_ref()
            .map(|p| p.id.to_string())
            .or_else(|| super::nav::explicit_all(chosen.as_deref()).then(String::new));
        Ok(Self {
            id: project.as_ref().map(|p| p.id),
            key: project.as_ref().map(|p| p.key.clone()),
            name: project.map_or_else(|| "All projects".into(), |p| p.display_name),
            param,
        })
    }

    /// `path` with this scope's `project=`.
    fn url(&self, path: &str) -> String {
        match &self.param {
            None => path.to_string(),
            Some(p) => format!(
                "{path}?{}",
                serde_urlencoded::to_string([("project", p.as_str())]).unwrap_or_default()
            ),
        }
    }

    fn holds(&self, project: Option<ProjectId>) -> bool {
        self.id.is_none_or(|id| project == Some(id))
    }
}

// ---------------------------------------------------------------- attention

/// A stuck thing, in words: what is wrong, what it is about, for how long, and where to act.
pub struct StuckRow {
    /// "Blocked", "Lease expired", "CI failing", "Autonomy held", ...
    pub what: &'static str,
    pub aspect: &'static str,
    pub title: String,
    pub href: String,
    pub project: Option<ProjectLabel>,
    /// One line of detail: "waiting on: CI green", "held by codex@mac".
    pub detail: Option<String>,
    pub waited: String,
    /// RFC 3339; blank when it has no start.
    pub since: String,
    at: Option<OffsetDateTime>,
    /// The one action: `(href, label, opens another site)`.
    pub action: Option<(String, &'static str, bool)>,
}

/// Needs you and Stuck: the region that re-fetches on each pushed `pulse`.
#[derive(Template)]
#[template(path = "_home_attention.html")]
pub struct Attention {
    csrf: Option<String>,
    snap: Arc<Snapshot>,
    /// The decisions in scope: `(number on the scoped Needs you page, index in the
    /// snapshot's cards)`.
    decisions: Vec<(usize, usize)>,
    /// Every card in scope (decisions and problems).
    total: usize,
    stuck: Vec<StuckRow>,
    /// Where card actions return: Home in this scope.
    back: String,
    /// This region's own URL.
    region: String,
    needs_href: String,
    board_href: String,
}

impl askama::filters::HtmlSafe for Attention {}

impl Attention {
    /// The first decisions, with their number on the Needs you page.
    fn top(&self) -> Vec<(usize, &NeedCard)> {
        self.decisions
            .iter()
            .take(NEEDS_SHOWN)
            .map(|(n, i)| (*n, &self.snap.cards.cards[*i]))
            .collect()
    }

    fn decisions_more(&self) -> usize {
        self.decisions.len().saturating_sub(NEEDS_SHOWN)
    }

    fn problems(&self) -> usize {
        self.total - self.decisions.len()
    }

    fn stuck_shown(&self) -> &[StuckRow] {
        &self.stuck[..self.stuck.len().min(STUCK_SHOWN)]
    }

    fn stuck_more(&self) -> usize {
        self.stuck.len().saturating_sub(STUCK_SHOWN)
    }
}

/// Builds the Needs you and Stuck region in `scope`.
async fn attention_of(
    state: &AppState,
    labels: &mut Labels<'_>,
    scope: &Scope,
    csrf: String,
) -> UiResult<Attention> {
    let now = state.clock.now();
    let snap = super::transport::snapshot(state).await?;
    // A project scope keeps that project's cards and those about no project (mail to you
    // from an agent with none), as the Needs you page's scope does, so Home's count matches
    // the page its link opens.
    let in_scope = |c: &NeedCard| match (&scope.key, &c.project) {
        (None, _) | (_, None) => true,
        (Some(key), Some(p)) => &p.key == key,
    };
    let mut decisions = Vec::new();
    let mut total = 0;
    let mut stuck = Vec::new();
    // Tasks a card already speaks for (blocked on you, no progress): not stuck again.
    let mut spoken: HashSet<TaskId> = HashSet::new();
    for (i, c) in snap.cards.cards.iter().enumerate() {
        if let Some(t) = c.about.or(c.subject) {
            spoken.insert(t);
        }
        if !in_scope(c) {
            continue;
        }
        total += 1;
        if c.class == Class::Decision {
            decisions.push((total, i));
        } else {
            stuck.push(problem_row(c));
        }
    }
    // Blocked on something other than the human.
    for t in labels.tasks_in(TaskStatus::Blocked).await? {
        if !scope.holds(Some(t.project_id)) || spoken.contains(&t.id) {
            continue;
        }
        let Some(b) = &t.block else { continue };
        let waiting = match &b.waiting_on {
            Some(WaitingOn::Human) => continue,
            Some(WaitingOn::Task(other)) => match labels.task_title(*other).await? {
                Some(title) => format!("waiting on: {title}"),
                None => "waiting on another task".into(),
            },
            Some(WaitingOn::External(what)) => format!("waiting on: {what}"),
            None => format!("why: {}", b.reason),
        };
        let at = b.since.unwrap_or(t.updated_at);
        stuck.push(task_row(
            labels,
            &t,
            "Blocked",
            "blocked",
            Some(waiting),
            at,
        ));
    }
    // Claims whose lease ran out: the holder went quiet.
    for status in [TaskStatus::Claimed, TaskStatus::Planning] {
        for t in labels.tasks_in(status).await? {
            let Some(until) = t.lease_expires_at else {
                continue;
            };
            if until >= now || !scope.holds(Some(t.project_id)) || spoken.contains(&t.id) {
                continue;
            }
            let holder = match t.owner_agent_id {
                Some(a) => Some(format!("held by {}", labels.agent_label(a).await?)),
                None => None,
            };
            stuck.push(task_row(
                labels,
                &t,
                "Lease expired",
                "stale",
                holder,
                until,
            ));
        }
    }
    // Projects whose autonomy is on but held.
    for (project, chip, held) in &snap.pulse.autonomy {
        if !*held || !scope.holds(Some(*project)) {
            continue;
        }
        let label = labels.project(*project);
        stuck.push(StuckRow {
            what: "Autonomy held",
            aspect: "blocked",
            title: label.name.clone(),
            href: format!("/ui/projects/{project}#autonomy"),
            project: Some(label),
            detail: Some(chip.clone()),
            waited: String::new(),
            since: String::new(),
            at: None,
            action: Some((
                format!("/ui/projects/{project}#autonomy"),
                "Open its autonomy",
                false,
            )),
        });
    }
    // Longest stuck first; rows with no start (autonomy) last.
    stuck.sort_by_key(|r| r.at.map_or(i128::MAX, |t| t.unix_timestamp_nanos()));
    for r in &mut stuck {
        if let Some(at) = r.at {
            r.waited = super::needs::waited(now, at);
            r.since = at.format(&Rfc3339).unwrap_or_default();
        }
    }
    Ok(Attention {
        csrf: Some(csrf),
        snap,
        decisions,
        total,
        stuck,
        back: scope.url("/ui/"),
        region: scope.url("/ui/home/attention"),
        needs_href: scope.url("/ui/needs"),
        board_href: scope.url("/ui/board"),
    })
}

/// A problem card of Needs you as a Stuck row.
fn problem_row(c: &NeedCard) -> StuckRow {
    let action = match (&c.pr_url, &c.stall) {
        (Some(u), _) => Some((u.clone(), "Open the PR", true)),
        _ => Some((c.href.clone(), "Open the task", false)),
    };
    StuckRow {
        what: c.need.label(),
        aspect: c.aspect,
        title: c.title.clone(),
        href: c.href.clone(),
        project: c.project.as_ref().map(|p| ProjectLabel {
            name: p.name.clone(),
            key: p.key.clone(),
            line: p.line,
        }),
        detail: c.agent.as_ref().map(|a| format!("from {a}")),
        waited: String::new(),
        since: String::new(),
        at: OffsetDateTime::parse(&c.since, &Rfc3339).ok(),
        action,
    }
}

fn task_row(
    labels: &Labels<'_>,
    t: &Task,
    what: &'static str,
    aspect: &'static str,
    detail: Option<String>,
    at: OffsetDateTime,
) -> StuckRow {
    let href = format!("/ui/tasks/{}", t.id);
    StuckRow {
        what,
        aspect,
        title: t.title.clone(),
        href: href.clone(),
        project: Some(labels.project(t.project_id)),
        detail,
        waited: String::new(),
        since: String::new(),
        at: Some(at),
        action: Some((href, "Open the task", false)),
    }
}

// ---------------------------------------------------------------- panel

/// One project's line in the Projects strip.
pub struct ProjectRow {
    pub id: String,
    pub label: ProjectLabel,
    /// `(aspect, word, count, board link)` per state.
    pub counts: Vec<(&'static str, &'static str, usize, String)>,
    pub live: usize,
    /// "Autonomy: pick up", "Autonomy held · quiet hours", "Autonomy: off".
    pub autonomy: String,
    pub autonomy_held: bool,
    /// "Delivery: ok", "Delivery: GitHub token rejected", "Delivery: no GitHub source".
    pub delivery: String,
    pub delivery_problem: bool,
}

/// One agent's line in Agents.
pub struct AgentRow {
    pub id: String,
    pub project: Option<ProjectLabel>,
    pub label: String,
    /// The latest session's machine account (`AXL_ACCOUNT`); `None` for the normal login.
    pub account: Option<String>,
    pub current_task: Option<String>,
    pub live: bool,
    pub last_seen: String,
    pub last_seen_at: String,
    /// `woken 2m ago · <task>` from the session's latest wake that was sent.
    pub woken: Option<String>,
    /// `last activity 3m ago · Bash`.
    pub activity: String,
    /// The latest session's handoff (live, or ended or loaded just now).
    pub handoff: Option<super::handoff::HandoffPanel>,
    /// How full the latest session's context is.
    pub context: Option<super::handoff::ContextChip>,
    /// Hand off, or Cancel handoff while one is live.
    pub action: Option<ConfirmDialog>,
    /// The enabled standing jobs that pin this agent, by name ("Issue intake, Release
    /// captain"); `None` when none does.
    pub handles: Option<String>,
    /// The skills the latest session was served, each with its digest and source commit
    /// ("review 1a2b3c4d5e6f from acme/skills@b1c2d3e"); `None` when it was served none.
    pub skills: Option<String>,
}

/// Projects, Agents and Recent: the region that re-fetches on `overview`.
#[derive(Template)]
#[template(path = "_home_panel.html")]
pub struct Panel {
    projects: Vec<ProjectRow>,
    live: Vec<AgentRow>,
    stale: Vec<AgentRow>,
    recent: Vec<FinishedRow>,
    activity_href: String,
    /// The delivery-health line (`DeliverySummary::words`) and its Metrics link.
    delivery: Option<(String, String)>,
}

impl askama::filters::HtmlSafe for Panel {}

async fn panel_of(
    state: &AppState,
    labels: &mut Labels<'_>,
    scope: &Scope,
    csrf: &str,
    pulse: Option<&crate::ui::views::Pulse>,
) -> UiResult<Panel> {
    let now = state.clock.now();
    let live_since = now - state.config.presence_stale;
    // Only sessions heard from recently enough to count: live ones for the project rows, and
    // those within `AGENT_WINDOW` for the agent rows (each agent's latest session decides,
    // and it is the one with the newest heartbeat, so the older ones are never needed).
    let sessions = state
        .store
        .list_live_sessions(live_since.min(now - AGENT_WINDOW))
        .await?;

    // Tasks by state, per home project.
    let mut counts: HashMap<ProjectId, [usize; 5]> = HashMap::new();
    let columns = [
        (TaskStatus::Open, 0),
        (TaskStatus::Planning, 1),
        (TaskStatus::Claimed, 1),
        (TaskStatus::Blocked, 2),
        (TaskStatus::Review, 3),
        (TaskStatus::Delivering, 4),
    ];
    // Each agent's most recently updated held task.
    let mut held: HashMap<AgentId, (OffsetDateTime, String)> = HashMap::new();
    for (status, col) in columns {
        for t in labels.tasks_in(status).await? {
            counts.entry(t.project_id).or_default()[col] += 1;
            if status == TaskStatus::Open || status == TaskStatus::Delivering {
                continue;
            }
            let Some(owner) = t.owner_agent_id else {
                continue;
            };
            match held.get(&owner) {
                Some((at, _)) if *at > t.updated_at => {}
                _ => {
                    held.insert(owner, (t.updated_at, t.title));
                }
            }
        }
    }

    // Live agents per project.
    let mut live_by: HashMap<ProjectId, HashSet<AgentId>> = HashMap::new();
    for (agent, s) in &sessions {
        if s.last_heartbeat_at >= live_since
            && let Some(p) = agent.project_id
        {
            live_by.entry(p).or_default().insert(agent.id);
        }
    }

    let health = super::delivery::SourceHealth::of(state).await?;
    let autonomy: HashMap<ProjectId, (String, bool)> = match pulse {
        Some(p) => p
            .autonomy
            .iter()
            .map(|(id, chip, held)| (*id, (chip.clone(), *held)))
            .collect(),
        None => super::transport::snapshot(state)
            .await?
            .pulse
            .autonomy
            .iter()
            .map(|(id, chip, held)| (*id, (chip.clone(), *held)))
            .collect(),
    };
    let mut ids: Vec<ProjectId> = labels
        .projects
        .keys()
        .copied()
        .filter(|id| scope.holds(Some(*id)))
        .collect();
    ids.sort_by_key(|id| {
        let p = &labels.projects[id];
        (p.display_name.to_lowercase(), p.key.clone())
    });
    let mut projects = Vec::with_capacity(ids.len());
    for id in ids {
        let c = counts.get(&id).copied().unwrap_or_default();
        let board = |expand: Option<&str>| match expand {
            Some(e) => format!("/ui/board?project={id}&expand={e}"),
            None => format!("/ui/board?project={id}"),
        };
        let (autonomy, autonomy_held) = autonomy
            .get(&id)
            .cloned()
            .unwrap_or_else(|| ("Autonomy: off".into(), false));
        let (delivery, delivery_problem) = match health.problem(id) {
            Some(p) => (format!("Delivery: {p}"), true),
            None if health.uses_github(id) => ("Delivery: ok".into(), false),
            None => ("Delivery: no GitHub source".into(), false),
        };
        projects.push(ProjectRow {
            id: id.to_string(),
            label: labels.project(id),
            counts: vec![
                ("open", "open", c[0], board(Some("open"))),
                ("claimed", "claimed", c[1], board(Some("claimed"))),
                ("blocked", "blocked", c[2], board(Some("blocked"))),
                ("review", "review", c[3], board(Some("review"))),
                ("delivering", "shipping", c[4], board(None)),
            ],
            live: live_by.get(&id).map_or(0, HashSet::len),
            autonomy,
            autonomy_held,
            delivery,
            delivery_problem,
        });
    }

    let (live, stale) = agents(state, labels, scope, csrf, &sessions, held, now).await?;

    // Finished in the last two hours.
    let mut recent = state
        .store
        .list_tasks(&TaskFilter {
            project: scope.id,
            status: Some(TaskStatus::Done),
            order: TaskOrder::DoneNewest,
            limit: Some(RECENT_LIMIT),
            done: DoneFilter::Any,
            ..TaskFilter::default()
        })
        .await?;
    recent.retain(|t| t.done_at.is_some_and(|d| d >= now - RECENT_WINDOW));
    let recent = finished_rows(labels, &recent, now, |_| "done").await?;
    let delivery = crate::service::process_metrics::summary(&*state.store, scope.id, now)
        .await?
        .words()
        .map(|w| (w, scope.url("/ui/metrics")));

    Ok(Panel {
        projects,
        live,
        stale,
        recent,
        activity_href: {
            let mut pairs = vec![("view", "finished")];
            if let Some(p) = scope.param.as_deref() {
                pairs.push(("project", p));
            }
            super::activity::href(&pairs)
        },
        delivery,
    })
}

/// Agents seen within `AGENT_WINDOW` in scope, one row each (its latest session): live, then
/// stale.
async fn agents(
    state: &AppState,
    labels: &mut Labels<'_>,
    scope: &Scope,
    csrf: &str,
    sessions: &[(crate::domain::Agent, crate::domain::Session)],
    mut held: HashMap<AgentId, (OffsetDateTime, String)>,
    now: OffsetDateTime,
) -> UiResult<(Vec<AgentRow>, Vec<AgentRow>)> {
    let live_since = now - state.config.presence_stale;
    let mut latest: HashMap<AgentId, (&crate::domain::Agent, OffsetDateTime, SessionId)> =
        HashMap::new();
    let mut active_at: HashMap<SessionId, OffsetDateTime> = HashMap::new();
    let mut account: HashMap<SessionId, &str> = HashMap::new();
    for (agent, session) in sessions {
        if !scope.holds(agent.project_id) {
            continue;
        }
        let seen = session.last_heartbeat_at;
        active_at.insert(session.id, session.last_tool_call_at);
        if let Some(name) = &session.account_name {
            account.insert(session.id, name);
        }
        let entry = latest.entry(agent.id).or_insert((agent, seen, session.id));
        if seen > entry.1 {
            entry.1 = seen;
            entry.2 = session.id;
        }
    }
    let mut recent: Vec<_> = latest
        .into_values()
        .filter(|(_, seen, _)| *seen >= now - AGENT_WINDOW)
        .collect();
    recent.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.harness.cmp(&b.0.harness))
            .then_with(|| a.0.host.cmp(&b.0.host))
    });
    let ids: Vec<SessionId> = recent.iter().map(|(_, _, s)| *s).collect();
    if ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let tools: HashMap<SessionId, String> = state
        .store
        .session_tools(&ids)
        .await?
        .into_iter()
        .map(|t| (t.session, t.tool))
        .collect();
    let wakes: HashMap<SessionId, crate::domain::WakeAttempt> = state
        .store
        .last_wakes_sent(&ids)
        .await?
        .into_iter()
        .filter_map(|w| Some((w.session_id?, w)))
        .collect();
    let runtime: HashMap<SessionId, crate::store::SessionRuntime> = state
        .store
        .session_runtime(&ids)
        .await?
        .into_iter()
        .map(|r| (r.session_id, r))
        .collect();
    let handoffs = state.store.handoffs_of_sessions(&ids).await?;
    let mut served: HashMap<SessionId, Vec<String>> = HashMap::new();
    for x in state.store.session_skills(&ids).await? {
        let commit = &x.commit[..x.commit.len().min(7)];
        served.entry(x.session).or_default().push(format!(
            "{} {} from {}@{commit}",
            x.name, x.digest, x.source
        ));
    }
    let wake_tasks: Vec<TaskId> = wakes.values().filter_map(|w| w.task_id).collect();
    labels.prefetch_titles(&wake_tasks).await?;
    let all = settings::all_effective(&*state.store).await?;
    // One read for every row's "handles" (enabled jobs with a pin are few).
    let jobs = state.store.list_pinned_standing_jobs().await?;

    let (mut live, mut stale) = (Vec::new(), Vec::new());
    for (agent, seen, session) in recent {
        labels.know_agent(agent);
        let activity = match (active_at.get(&session), tools.get(&session)) {
            (Some(at), Some(tool)) => format!("last activity {} · {tool}", ago(now, *at)),
            (Some(at), None) => format!("last activity {}", ago(now, *at)),
            (None, _) => String::new(),
        };
        let woken = match wakes.get(&session) {
            Some(w) => {
                let task = match w.task_id {
                    Some(t) => labels.task_title(t).await?,
                    None => None,
                };
                Some(match task {
                    Some(title) => format!("woken {} · {title}", ago(now, w.at)),
                    None => format!("woken {}", ago(now, w.at)),
                })
            }
            None => None,
        };
        let label = labels.agent_label(agent.id).await?;
        let handoff = super::handoff::session_panel_from(&handoffs, agent.id, session, &label, now);
        let threshold = all.get(agent.project_id).handoff().context_percent;
        let context = super::handoff::context_chip_from(runtime.get(&session), threshold, now);
        let is_live = seen >= live_since;
        let action = match handoff.as_ref().filter(|h| h.live) {
            Some(h) => Some(
                ConfirmDialog::new(
                    format!("cancel-handoff-{}", h.id),
                    "Cancel handoff",
                    format!("Cancel {label}'s handoff?"),
                    "The session keeps its context and goes on working.",
                    format!("/ui/handoffs/{}/cancel", h.id),
                    "Cancel handoff",
                    csrf,
                )
                .field("back", "/ui/"),
            ),
            None if is_live => Some(ConfirmDialog::new(
                format!("handoff-{session}"),
                "Hand off",
                format!("Ask {label} to hand off?"),
                "Axle asks the agent to write a session handoff, then it continues in a fresh session.",
                format!("/ui/sessions/{session}/handoff"),
                "Hand off",
                csrf,
            )),
            None => None,
        };
        let row = AgentRow {
            id: agent.id.to_string(),
            project: agent.project_id.map(|p| labels.project(p)),
            label,
            account: account.get(&session).map(|n| n.to_string()),
            current_task: held.remove(&agent.id).map(|(_, title)| title),
            live: is_live,
            last_seen: ago(now, seen),
            last_seen_at: seen.format(&Rfc3339).unwrap_or_default(),
            woken,
            activity,
            handoff,
            context,
            action,
            handles: {
                let names: Vec<&str> = jobs
                    .iter()
                    .filter(|j| {
                        Some(j.project_id) == agent.project_id
                            && super::standing_jobs::pins(j, &agent.host, &agent.harness)
                    })
                    .map(|j| j.name.as_str())
                    .collect();
                (!names.is_empty()).then(|| names.join(", "))
            },
            skills: served.remove(&session).map(|v| v.join(", ")),
        };
        if is_live {
            live.push(row);
        } else {
            stale.push(row);
        }
    }
    Ok((live, stale))
}

// ---------------------------------------------------------------- handlers

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    shell: Shell,
    scope_name: String,
    attention: Attention,
    panel: Panel,
    panel_url: String,
    /// Home with the scope it shows, All projects included (`?project=`): what its live
    /// counters are counted in, whatever scope is remembered later.
    counters_page: String,
}

/// `GET /ui/`: Home.
pub async fn home(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<HomeQuery>,
) -> UiResult<Response> {
    let scope = Scope::of(&state, &session, q.project).await?;
    let mut labels = Labels::load(&*state.store).await?;
    let attention = attention_of(&state, &mut labels, &scope, session.csrf.clone()).await?;
    let pulse = attention.snap.pulse.clone();
    let panel = panel_of(&state, &mut labels, &scope, &session.csrf, Some(&pulse)).await?;
    let shell = if session.partial {
        Shell::content_only(&session, Nav::Home)
    } else {
        Shell::with_pulse(&session, Nav::Home, pulse)
    };
    html(&HomePage {
        shell,
        scope_name: scope.name.clone(),
        attention,
        panel,
        panel_url: scope.url("/ui/home/panel"),
        counters_page: format!(
            "/ui/?{}",
            serde_urlencoded::to_string([("project", scope.param.as_deref().unwrap_or_default())])
                .unwrap_or_default()
        ),
    })
}

/// `GET /ui/home/attention`: Needs you and Stuck, for their live re-fetch.
pub async fn attention(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<HomeQuery>,
) -> UiResult<Response> {
    let scope = Scope::of(&state, &session, q.project).await?;
    let mut labels = Labels::load(&*state.store).await?;
    html(&attention_of(&state, &mut labels, &scope, session.csrf.clone()).await?)
}

/// `GET /ui/home/panel`: Projects, Agents and Recent, for their live re-fetch.
pub async fn panel(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<HomeQuery>,
) -> UiResult<Response> {
    let scope = Scope::of(&state, &session, q.project).await?;
    let mut labels = Labels::load(&*state.store).await?;
    html(&panel_of(&state, &mut labels, &scope, &session.csrf, None).await?)
}
