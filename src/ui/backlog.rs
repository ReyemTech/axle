//! The Backlog (`/ui/backlog`): tasks parked until the human presses Start, per project (or
//! every project, grouped), ranked by the owner and grouped by epic. Agents never claim, are
//! woken for or are offered a backlog task; only the owner's buttons here and on the task
//! page move one on: **Plan this** (`service::tasks::TaskService::plan_this`), **Start**
//! (`start`) and **Move to backlog** (`move_to_backlog`). Ranking reuses the Queue's rank
//! endpoint and drag script (`/ui/tasks/{id}/rank`, static/queue.js).
//!
//! The read is `service::backlog::sections`, which the operator API's `GET backlog` shares;
//! this module puts it in the page's words.

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path, Query, RawQuery, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use time::OffsetDateTime;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{BoardQuery, Labels, ProjectLabel, UiError, UiResult, ago, board_filter, html};
use crate::domain::{Priority, ProjectId, TaskId, short_id};
use crate::http::AppState;
use crate::service::tasks::{BulkAction, BulkOutcome, TaskError, bulk_ids};
use crate::service::{backlog, rank};

/// One task on the Backlog page.
pub struct BacklogRow {
    pub id: String,
    pub short: String,
    pub title: String,
    /// Its status word (`backlog`, or where a started epic or a planned task is now).
    pub status: &'static str,
    /// "High priority" and the like; `None` for normal.
    pub priority: Option<&'static str>,
    /// The plan in words ("No plan", "Plan waiting for you", …).
    pub plan: String,
    /// "Blocked by axl-1a2b3c4d · in backlog", one per unsatisfied blocker.
    pub blockers: Vec<String>,
    /// The doc names it links (names only).
    pub docs: Vec<String>,
    pub by: String,
    pub age: String,
    /// "Epic · 2 of 6 started" for a task with children.
    pub epic: Option<String>,
    /// Axle parked it here: agents kept releasing it with no work.
    pub parked_by_axle: bool,
    pub children: Vec<BacklogRow>,
    /// Plan this applies (in the backlog, no approved plan).
    pub can_plan: bool,
    /// How many tasks Start moves (0: Start does not apply).
    pub starts: usize,
    /// Of those, how many wait on a blocker still in the backlog outside them.
    pub gated: usize,
    /// It may be ranked here (in the backlog).
    pub rankable: bool,
    pub ranked: bool,
    /// Move up's `(after, before)` neighbours (blank: none); `None` at the top.
    pub up: Option<(String, String)>,
    /// Move down's `(after, before)`; `None` at the bottom.
    pub down: Option<(String, String)>,
}

impl BacklogRow {
    /// The Start confirmation's consequence, for a Start that moves more than this task.
    pub fn start_consequence(&self) -> String {
        let mut s = format!(
            "Starts {} tasks: each subtask without subtasks of its own becomes work agents can \
             claim, as the wake queue places it under the usual caps; a task with subtasks \
             waits as their container.",
            self.starts
        );
        if self.gated > 0 {
            s.push_str(&format!(
                " {} {} blocked by tasks still in the backlog and wait for them.",
                self.gated,
                if self.gated == 1 { "is" } else { "are" }
            ));
        }
        s
    }
}

/// One project's backlog.
pub struct ProjectSection {
    pub id: String,
    pub project: ProjectLabel,
    /// The heading shows when every project is listed.
    pub show_head: bool,
    /// Started epics with children still in the backlog, and tasks being planned from it.
    pub active: Vec<BacklogRow>,
    /// The parked top-level items, in backlog order.
    pub rows: Vec<BacklogRow>,
    /// Top-level items left out past `PAGE`.
    pub more: usize,
}

#[derive(Template)]
#[template(path = "backlog.html")]
struct BacklogPage {
    shell: Shell,
    sections: Vec<ProjectSection>,
    /// The project filter's id, blank for every project.
    project: String,
    all: bool,
    status: Option<String>,
}

/// One project's section, re-rendered after a rank change, with the announcement.
#[derive(Template)]
#[template(path = "_backlog_project.html")]
struct SectionFragment {
    csrf: Option<String>,
    section: ProjectSection,
    project: String,
    status: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct BacklogQuery {
    #[serde(default)]
    project: Option<String>,
    /// Non-blank: every top-level item, past the page size.
    #[serde(default)]
    all: Option<String>,
}

fn priority_words(p: Priority) -> Option<&'static str> {
    match p {
        Priority::Urgent => Some("Urgent priority"),
        Priority::High => Some("High priority"),
        Priority::Normal => None,
        Priority::Low => Some("Low priority"),
    }
}

/// The service's row in the page's words.
fn row_view(now: OffsetDateTime, r: backlog::Row) -> BacklogRow {
    let t = &r.task;
    let id = |v: Option<TaskId>| v.map(|i| i.to_string()).unwrap_or_default();
    let pair = |p: Option<(Option<TaskId>, Option<TaskId>)>| p.map(|(a, b)| (id(a), id(b)));
    BacklogRow {
        id: t.id.to_string(),
        short: short_id(t.id),
        title: t.title.clone(),
        status: t.status.as_str(),
        priority: priority_words(t.priority),
        plan: r.plan.clone(),
        blockers: r
            .blockers
            .iter()
            .map(|(b, parked)| {
                if *parked {
                    format!("Blocked by {} · in backlog", short_id(*b))
                } else {
                    format!("Blocked by {}", short_id(*b))
                }
            })
            .collect(),
        docs: t.docs.clone(),
        by: r.by.clone(),
        age: ago(now, t.created_at),
        epic: r
            .epic
            .map(|(started, total)| format!("Epic · {started} of {total} started")),
        parked_by_axle: r.parked_by_axle,
        ranked: r.ranked(),
        can_plan: r.can_plan,
        starts: r.starts,
        gated: r.gated,
        rankable: r.rankable,
        up: pair(r.up),
        down: pair(r.down),
        children: r.children.into_iter().map(|c| row_view(now, c)).collect(),
    }
}

async fn sections(
    state: &AppState,
    project: Option<ProjectId>,
    all: bool,
    home_only: bool,
) -> UiResult<Vec<ProjectSection>> {
    let now = state.clock.now();
    let labels = Labels::load(&*state.store).await?;
    let show_head = project.is_none();
    Ok(backlog::sections(&*state.store, project, all, home_only)
        .await?
        .into_iter()
        .map(|s| ProjectSection {
            id: s.project.to_string(),
            project: labels.project(s.project),
            show_head,
            active: s.active.into_iter().map(|r| row_view(now, r)).collect(),
            rows: s.rows.into_iter().map(|r| row_view(now, r)).collect(),
            more: s.more,
        })
        .collect())
}

/// `GET /ui/backlog`: follows the top bar's project scope, like the board. With the React UI
/// on (and no `classic=1`), the React page instead.
pub(super) async fn backlog_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    Query(q): Query<BacklogQuery>,
) -> UiResult<Response> {
    if let Some(react) = super::react::page(
        &state,
        &session,
        &headers,
        "/ui/backlog",
        raw.as_deref(),
        "Backlog",
    )
    .await
    {
        return react;
    }
    let mut bq = BoardQuery {
        project: super::nav::scoped_project(&state, &session, q.project).await?,
        expand: None,
        priority: None,
    };
    let project = board_filter(&*state.store, &bq).await?.map(|p| p.id);
    bq.project = project.map(|p| p.to_string());
    let all = q.all.as_deref().is_some_and(|a| !a.trim().is_empty());
    html(&BacklogPage {
        shell: Shell::load(&state, &session, Nav::Backlog).await?,
        sections: sections(&state, project, all, false).await?,
        project: bq.project.unwrap_or_default(),
        all,
        status: None,
    })
}

/// Where a backlog action returns: the page it came from when that is the Backlog, else
/// the task page.
fn back(raw: &str, id: TaskId) -> String {
    if is_backlog_link(raw) {
        raw.to_string()
    } else {
        format!("/ui/tasks/{id}")
    }
}

fn is_backlog_link(raw: &str) -> bool {
    raw.strip_prefix("/ui/backlog")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['?', '/']))
        && !raw.contains("//")
        && raw.bytes().all(|b| b.is_ascii_graphic())
}

#[test]
fn a_return_link_stays_on_the_backlog() {
    assert!(is_backlog_link("/ui/backlog?project="));
    assert!(is_backlog_link("/ui/backlog"));
    assert!(!is_backlog_link("/ui/backlogevil"));
    assert!(!is_backlog_link("/ui/backlog//evil.example"));
}

#[derive(Deserialize, Default)]
pub struct BacklogForm {
    /// The page to return to (`/ui/backlog…`); blank: the task page.
    #[serde(default)]
    back: String,
}

fn task_id(raw: &str) -> UiResult<TaskId> {
    raw.parse().map_err(|_| UiError::NotFound("No such task."))
}

fn refused(e: TaskError) -> UiError {
    match e {
        TaskError::NotFound => UiError::NotFound("No such task."),
        TaskError::Store(e) => e.into(),
        e => UiError::Conflict(capitalised(&e.to_string())),
    }
}

/// `POST /ui/tasks/{id}/plan-this`.
pub(super) async fn plan_this(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<BacklogForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state.tasks.plan_this(id).await.map_err(refused)?;
    Ok(Redirect::to(&back(&form.back, id)).into_response())
}

/// `POST /ui/tasks/{id}/start`.
pub(super) async fn start(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<BacklogForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state.tasks.start(id).await.map_err(refused)?;
    Ok(Redirect::to(&back(&form.back, id)).into_response())
}

/// `POST /ui/tasks/{id}/backlog`: Move to backlog (from the task page).
pub(super) async fn move_to_backlog(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<BacklogForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state.tasks.move_to_backlog(id).await.map_err(refused)?;
    Ok(Redirect::to(&back(&form.back, id)).into_response())
}

/// The rank change of a backlog task (from `queue::set_rank`): moved among its siblings, or
/// its rank cleared. An htmx request gets its project's section again and the new position
/// for the status region; a plain form goes back to the Backlog.
#[allow(clippy::too_many_arguments)]
pub(super) async fn set_rank(
    state: &AppState,
    session: SessionCtx,
    headers: &HeaderMap,
    id: TaskId,
    after: Option<TaskId>,
    before: Option<TaskId>,
    clear: bool,
    project: &str,
) -> UiResult<Response> {
    let Some(task) = state.store.get_task(id).await? else {
        return Err(UiError::NotFound("No such task."));
    };
    let (scope, page_scope) =
        backlog::rank_scope(&*state.store, &task, project.parse::<ProjectId>().ok()).await?;
    let result = if clear {
        rank::clear(&*state.store, id).await
    } else {
        rank::move_in_backlog(&*state.store, id, after, before, page_scope).await
    };
    let task = match result {
        Ok(task) => task,
        Err(rank::RankError::NotFound) => return Err(UiError::NotFound("No such task.")),
        Err(rank::RankError::Store(e)) => return Err(e.into()),
        Err(e) if super::transport::is_item_request(headers) => {
            return Ok(super::transport::item_refused(&capitalised(&e.to_string())));
        }
        Err(e) => return Err(UiError::Conflict(capitalised(&e.to_string()))),
    };
    state
        .bus
        .emit(crate::events::Event::QueueRanked { ranked: id })
        .await;
    if !super::transport::is_item_request(headers) {
        let back = if page_scope.is_some() {
            scope.to_string()
        } else {
            String::new()
        };
        return Ok(Redirect::to(&format!("/ui/backlog?project={back}")).into_response());
    }
    // On the all-projects page a section holds its home project's own tasks only.
    let section = sections(state, Some(scope), true, page_scope.is_none())
        .await?
        .into_iter()
        .next()
        .ok_or(UiError::NotFound("No such task."))?;
    let siblings: Vec<&BacklogRow> = match task.parent_id {
        None => section.rows.iter().collect(),
        Some(p) => section
            .rows
            .iter()
            .chain(section.active.iter())
            .find(|r| r.id == p.to_string())
            .map(|r| r.children.iter().filter(|c| c.rankable).collect())
            .unwrap_or_default(),
    };
    let status = siblings
        .iter()
        .position(|r| r.id == id.to_string())
        .map(|i| {
            let what = if clear {
                "Cleared the rank of"
            } else {
                "Moved"
            };
            format!(
                "{what} “{}”: now {} of {} in the backlog.",
                task.title,
                i + 1,
                siblings.len()
            )
        });
    html(&SectionFragment {
        csrf: Some(session.csrf),
        section: ProjectSection {
            show_head: project.is_empty(),
            ..section
        },
        project: project.to_string(),
        status,
    })
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => format!("{}{}.", f.to_uppercase(), c.as_str()),
        None => String::new(),
    }
}

/// One task on the bulk review or result page.
pub struct BulkLine {
    pub id: String,
    pub short: String,
    /// Blank for an id that names no task.
    pub title: String,
    /// What will happen, why it is skipped, or what happened.
    pub note: String,
}

/// `GET /ui/backlog/bulk` (the review) and `POST /ui/backlog/bulk` (the result).
#[derive(Template)]
#[template(path = "backlog_bulk.html")]
struct BulkPage {
    shell: Shell,
    action: &'static str,
    done: bool,
    heading: String,
    wake: &'static str,
    /// Review: the tasks the action applies to; result: every task with its outcome.
    acts: Vec<BulkLine>,
    skipped: Vec<BulkLine>,
    button: String,
    summary: String,
    back: String,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The bulk form's fields: the action, the selected ids, and where to return.
fn bulk_fields(
    fields: &[(String, String)],
    back_key: &str,
) -> UiResult<(BulkAction, Vec<TaskId>, String)> {
    let field = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let action = field("action")
        .and_then(BulkAction::parse)
        .ok_or(UiError::BadRequest("Choose Start or Plan this."))?;
    let ids = bulk_ids(fields.iter().filter(|(n, _)| n == "id").map(|(_, v)| v))
        .map_err(|e| UiError::Invalid(format!("{e}.")))?;
    let raw = field(back_key).unwrap_or_default();
    let back = if back_key == "project" {
        format!("/ui/backlog?project={}", urlencoding(raw))
    } else if is_backlog_link(raw) {
        raw.to_string()
    } else {
        "/ui/backlog".to_string()
    };
    Ok((action, ids, back))
}

/// A project id or blank: only id characters go into the return link.
fn urlencoding(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect()
}

fn wake_words(action: BulkAction) -> &'static str {
    match action {
        BulkAction::Start => {
            "Started tasks become work agents can claim. Nobody is woken directly: the wake \
             queue places each on the next idle session, under the usual caps."
        }
        BulkAction::Plan => {
            "Each becomes plan-only work: Axle wakes an agent to write its plan, under the usual \
             wake caps, and approving the plan returns the task to the backlog."
        }
    }
}

/// `GET /ui/backlog/bulk?action=start|plan&id=…&project=`: what the action would do to each
/// selected task. Changes nothing.
pub(super) async fn bulk_review(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<Vec<(String, String)>>,
) -> UiResult<Response> {
    let (action, ids, back) = bulk_fields(&q, "project")?;
    let items = state
        .tasks
        .bulk_preview(action, &ids)
        .await
        .map_err(refused)?;
    let (mut acts, mut skipped) = (Vec::new(), Vec::new());
    for i in items {
        let title = i.task.as_ref().map(|t| t.title.clone()).unwrap_or_default();
        let line = |note: String| BulkLine {
            id: i.id.to_string(),
            short: short_id(i.id),
            title: title.clone(),
            note,
        };
        match i.skip {
            Some(reason) => skipped.push(line(reason.to_string())),
            None => {
                let mut notes = Vec::new();
                if i.starts > 1 {
                    notes.push(format!(
                        "Starts {}, subtasks included",
                        plural(i.starts as usize, "task", "tasks")
                    ));
                }
                if i.gated > 0 {
                    notes.push(format!(
                        "{} blocked by tasks still in the backlog",
                        plural(i.gated as usize, "is", "are")
                    ));
                }
                if i.plan_first {
                    notes.push("It requires a plan: an agent plans it first".into());
                }
                acts.push(line(notes.join(" · ")));
            }
        }
    }
    let n = acts.len();
    let (heading, button) = match action {
        BulkAction::Start => (
            format!("Start {}?", plural(n, "task", "tasks")),
            format!("Start {}", plural(n, "task", "tasks")),
        ),
        BulkAction::Plan => (
            format!("Request {}?", plural(n, "plan", "plans")),
            format!("Request {}", plural(n, "plan", "plans")),
        ),
    };
    html(&BulkPage {
        shell: Shell::load(&state, &session, Nav::Backlog).await?,
        action: action.as_str(),
        done: false,
        heading,
        wake: wake_words(action),
        acts,
        skipped,
        button,
        summary: String::new(),
        back,
    })
}

/// `POST /ui/backlog/bulk`: runs the action on each selected task and says what happened to
/// each (200, not a redirect: the outcomes are the answer).
pub(super) async fn bulk_apply(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Form(form): Form<Vec<(String, String)>>,
) -> UiResult<Response> {
    let (action, ids, back) = bulk_fields(&form, "back")?;
    let done = state
        .tasks
        .bulk_apply(action, &ids)
        .await
        .map_err(refused)?;
    let summary = bulk_summary(action, done.iter().map(|d| &d.outcome));
    let acts = done
        .into_iter()
        .map(|d| BulkLine {
            id: d.id.to_string(),
            short: short_id(d.id),
            title: d.title.unwrap_or_else(|| d.id.to_string()),
            note: d.outcome.to_string(),
        })
        .collect();
    html(&BulkPage {
        shell: Shell::load(&state, &session, Nav::Backlog).await?,
        action: action.as_str(),
        done: true,
        heading: match action {
            BulkAction::Start => "Started from the backlog".into(),
            BulkAction::Plan => "Plans requested from the backlog".into(),
        },
        wake: wake_words(action),
        acts,
        skipped: Vec::new(),
        button: String::new(),
        summary,
        back,
    })
}

/// "3 started, 2 skipped": the counts that are not zero (the action's own always).
fn bulk_summary<'a>(action: BulkAction, outcomes: impl Iterator<Item = &'a BulkOutcome>) -> String {
    let (mut acted, mut skipped, mut failed) = (0, 0, 0);
    for o in outcomes {
        match o {
            BulkOutcome::Skipped { .. } => skipped += 1,
            BulkOutcome::Failed => failed += 1,
            _ => acted += 1,
        }
    }
    let mut parts = vec![match action {
        BulkAction::Start => format!("{acted} started"),
        BulkAction::Plan => format!("{} requested", plural(acted, "plan", "plans")),
    }];
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    parts.join(", ")
}
