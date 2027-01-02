//! The board's Queue view (`/ui/board/queue`): open tasks grouped by priority, in the pick
//! order autonomy offers them, each with its reason; the owner ranks a task within its
//! priority by dragging it (static/queue.js) or with its Move up / Move down buttons, both
//! posting `/ui/tasks/{id}/rank` (`service::rank`).

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{BoardQuery, Labels, ProjectLabel, UiError, UiResult, board_filter, html};
use crate::domain::{Priority, ProjectId, TaskId, short_id};
use crate::http::AppState;
use crate::service::rank::{self, QueueGroup, RankError};

/// One task row.
pub struct QueueRow {
    pub id: String,
    pub short: String,
    pub title: String,
    pub project: ProjectLabel,
    pub reason: String,
    pub ranked: bool,
    /// Move up's `(after, before)` neighbours (blank: none); `None` for the first row.
    pub up: Option<(String, String)>,
    /// Move down's `(after, before)`; `None` for the last row.
    pub down: Option<(String, String)>,
}

/// One priority's rows.
pub struct GroupView {
    pub priority: &'static str,
    pub label: &'static str,
    pub rows: Vec<QueueRow>,
}

fn label(p: Priority) -> &'static str {
    match p {
        Priority::Urgent => "Urgent",
        Priority::High => "High",
        Priority::Normal => "Normal",
        Priority::Low => "Low",
    }
}

fn group_view(labels: &Labels<'_>, g: &QueueGroup) -> GroupView {
    let ids: Vec<String> = g.picks.iter().map(|p| p.task.id.to_string()).collect();
    let id_at = |i: Option<usize>| i.and_then(|i| ids.get(i)).cloned().unwrap_or_default();
    let rows = g
        .picks
        .iter()
        .enumerate()
        .map(|(i, p)| QueueRow {
            id: ids[i].clone(),
            short: short_id(p.task.id),
            title: p.task.title.clone(),
            project: labels.project(p.task.project_id),
            reason: p.reason(),
            ranked: p.rank.is_some(),
            up: (i > 0).then(|| (id_at(i.checked_sub(2)), id_at(Some(i - 1)))),
            down: (i + 1 < ids.len()).then(|| (id_at(Some(i + 1)), id_at(Some(i + 2)))),
        })
        .collect();
    GroupView {
        priority: g.priority.as_str(),
        label: label(g.priority),
        rows,
    }
}

#[derive(Template)]
#[template(path = "queue.html")]
struct QueuePage {
    shell: Shell,
    groups: Vec<GroupView>,
    /// The project filter's id, blank for every project (the rank forms carry it back).
    project: String,
    board_href: String,
    /// Always `None` on the page: the status region starts empty.
    status: Option<String>,
}

/// One group, re-rendered after a rank change, with the announcement for the status region.
#[derive(Template)]
#[template(path = "_queue_group.html")]
struct GroupFragment {
    csrf: Option<String>,
    group: GroupView,
    project: String,
    status: Option<String>,
}

/// `path` scoped as the Queue showed it; every project is an explicit `project=` (blank), so
/// a remembered project scope does not come back.
fn with_project(path: &str, project: Option<ProjectId>) -> String {
    let p = project.map(|p| p.to_string()).unwrap_or_default();
    format!("{path}?project={p}")
}

/// `GET /ui/board/queue`.
pub(super) async fn queue_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    Query(mut q): Query<BoardQuery>,
) -> UiResult<Response> {
    if let Some(react) = super::react::page(
        &state,
        &session,
        &headers,
        "/ui/board/queue",
        raw.as_deref(),
        "Queue",
    )
    .await
    {
        return react;
    }
    q.project = super::nav::scoped_project(&state, &session, q.project.take()).await?;
    let project = board_filter(&*state.store, &q).await?.map(|p| p.id);
    let labels = Labels::load(&*state.store).await?;
    let groups = rank::queue(&*state.store, project).await?;
    html(&QueuePage {
        shell: Shell::load(&state, &session, Nav::Board).await?,
        groups: groups.iter().map(|g| group_view(&labels, g)).collect(),
        project: project.map(|p| p.to_string()).unwrap_or_default(),
        board_href: with_project("/ui/board", project),
        status: None,
    })
}

#[derive(Deserialize)]
pub struct RankForm {
    /// The task now above it (blank: none).
    #[serde(default)]
    after: String,
    /// The task now below it (blank: none).
    #[serde(default)]
    before: String,
    /// Non-blank: clear the rank instead.
    #[serde(default)]
    clear: String,
    /// The Queue's project filter, so the group re-renders as shown.
    #[serde(default)]
    project: String,
}

fn opt_task(raw: &str) -> UiResult<Option<TaskId>> {
    match raw.trim() {
        "" => Ok(None),
        s => s
            .parse()
            .map(Some)
            .map_err(|_| UiError::Invalid("Not a task id.".into())),
    }
}

/// `POST /ui/tasks/{id}/rank`: the human moves an open task within its priority (between
/// `after` and `before`) or clears its rank. An htmx request gets the task's re-rendered
/// group and the new position for the status region; a plain form goes back to the Queue.
pub(super) async fn set_rank(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<RankForm>,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let project: Option<ProjectId> = match form.project.trim() {
        "" => None,
        s => Some(
            s.parse()
                .map_err(|_| UiError::Invalid("Not a project id.".into()))?,
        ),
    };
    let clear = !form.clear.trim().is_empty();
    // A backlog task ranks among its siblings on the Backlog page, whatever its priority.
    if state
        .store
        .get_task(id)
        .await?
        .is_some_and(|t| t.status == crate::domain::TaskStatus::Backlog)
    {
        return super::backlog::set_rank(
            &state,
            session,
            &headers,
            id,
            opt_task(&form.after)?,
            opt_task(&form.before)?,
            clear,
            form.project.trim(),
        )
        .await;
    }
    let result = if clear {
        rank::clear(&*state.store, id).await
    } else {
        rank::move_task(
            &*state.store,
            id,
            opt_task(&form.after)?,
            opt_task(&form.before)?,
        )
        .await
    };
    let task = match result {
        Ok(task) => task,
        Err(RankError::NotFound) => return Err(UiError::NotFound("No such task.")),
        Err(RankError::Store(e)) => return Err(e.into()),
        Err(e) if super::transport::is_item_request(&headers) => {
            return Ok(super::transport::item_refused(&capitalised(&e.to_string())));
        }
        Err(e) => return Err(UiError::Conflict(capitalised(&e.to_string()))),
    };
    // Other open Queues re-read; agents read the rank when they next pick.
    state
        .bus
        .emit(crate::events::Event::QueueRanked { ranked: id })
        .await;
    if !super::transport::is_item_request(&headers) {
        return Ok(Redirect::to(&with_project("/ui/board/queue", project)).into_response());
    }
    let labels = Labels::load(&*state.store).await?;
    let group = rank::queue(&*state.store, project)
        .await?
        .into_iter()
        .find(|g| g.priority == task.priority)
        .unwrap_or(QueueGroup {
            priority: task.priority,
            picks: Vec::new(),
        });
    let view = group_view(&labels, &group);
    let status = view
        .rows
        .iter()
        .position(|r| r.id == id.to_string())
        .map(|i| {
            let what = if clear {
                "Cleared the rank of"
            } else {
                "Moved"
            };
            format!(
                "{what} “{}”: now {} of {} in {} priority.",
                task.title,
                i + 1,
                view.rows.len(),
                view.label.to_lowercase()
            )
        });
    html(&GroupFragment {
        csrf: Some(session.csrf),
        group: view,
        project: form.project.trim().to_string(),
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
