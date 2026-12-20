//! The task page's Timeline panel (`GET /ui/tasks/{id}/timeline`): the spans
//! `service::timeline` reads, as an HTML table that is complete without JavaScript. An htmx
//! request (the panel's lazy load, its refresh and its paging) gets the fragment; any other
//! request, the same table on its own page, so the panel's plain link works with scripts off.
//! Each row's bar is sized by app.js from `data-from`/`data-len` (strict CSP: no inline
//! styles); the table carries every span's exact times for the zoomable chart to read.

use askama::Template;
use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde::Deserialize;
use time::OffsetDateTime;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::task_page::Stamp;
use super::views::{UiError, UiResult, html};
use crate::domain::TaskId;
use crate::http::AppState;
use crate::service::process_metrics::duration_words;
use crate::service::timeline::{Timeline, TimelineRequest, read};

#[derive(Debug, Default, Deserialize)]
pub struct TimelineQuery {
    /// The `older` cursor of the page after this one.
    #[serde(default)]
    pub before: Option<String>,
    /// `task` shows only this task's spans; the default includes its descendants'.
    #[serde(default)]
    pub only: Option<String>,
}

pub struct RowView {
    pub task: String,
    pub task_href: String,
    pub task_title: String,
    pub depth: u32,
    pub lane: &'static str,
    pub kind: String,
    pub label: String,
    pub start: Stamp,
    pub end: Option<Stamp>,
    pub end_iso: String,
    pub open: bool,
    pub point: bool,
    pub duration: String,
    pub from: String,
    pub len: String,
}

pub struct TotalView {
    pub lane: &'static str,
    pub kind: String,
    pub time: String,
    pub spans: usize,
}

#[derive(Template)]
#[template(path = "_timeline.html")]
pub struct TimelineFragment {
    pub id: String,
    pub href: String,
    pub rollup: bool,
    /// More than the root has spans or tasks: show the task column.
    pub many: bool,
    pub tasks: usize,
    pub tree_truncated: bool,
    pub paged: bool,
    pub rows: Vec<RowView>,
    pub totals: Vec<TotalView>,
    pub older: Option<String>,
    pub range: Option<(Stamp, Stamp)>,
    pub open: bool,
}

impl askama::filters::HtmlSafe for TimelineFragment {}

#[derive(Template)]
#[template(path = "timeline.html")]
struct TimelinePage {
    shell: Shell,
    title: String,
    id: String,
    timeline: TimelineFragment,
}

/// `GET /ui/tasks/{id}/timeline`.
pub async fn timeline(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Query(q): Query<TimelineQuery>,
    headers: HeaderMap,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    let before = match q.before.as_deref().filter(|b| !b.is_empty()) {
        Some(b) => Some(
            b.parse()
                .map_err(|_| UiError::Invalid("Bad timeline cursor.".into()))?,
        ),
        None => None,
    };
    let rollup = q.only.as_deref() != Some("task");
    let req = TimelineRequest {
        rollup,
        before,
        ..TimelineRequest::default()
    };
    let now = state.clock.now();
    let t = read(&*state.store, &task, &req, now).await?;
    let fragment = view(&t, now, before.is_some());
    let partial = headers.contains_key("hx-request") && !headers.contains_key("hx-boosted");
    if partial {
        return html(&fragment);
    }
    html(&TimelinePage {
        shell: Shell::load(&state, &session, Nav::Board).await?,
        title: task.title,
        id: id.to_string(),
        timeline: fragment,
    })
}

fn view(t: &Timeline, now: OffsetDateTime, paged: bool) -> TimelineFragment {
    let id = t.task.to_string();
    let only = if t.rollup { "" } else { "?only=task" };
    let href = format!("/ui/tasks/{id}/timeline{only}");
    // The bars' range: the page's first start to its last end (now, while one is live).
    let from = t.spans.first().map(|s| s.started_at);
    let to = t
        .spans
        .iter()
        .map(|s| s.ended_at.unwrap_or(now).max(s.started_at))
        .max();
    let width = match (from, to) {
        (Some(a), Some(b)) => (b - a).as_seconds_f64().max(1.0),
        _ => 1.0,
    };
    let titles: std::collections::HashMap<_, _> = t.tasks.iter().map(|x| (x.id, x)).collect();
    let rows = t
        .spans
        .iter()
        .map(|s| {
            let task = titles.get(&s.task_id);
            let end = s.ended_at.unwrap_or(now).max(s.started_at);
            let start = from.map_or(0.0, |a| (s.started_at - a).as_seconds_f64() / width);
            RowView {
                task: task.map(|x| x.short_id.clone()).unwrap_or_default(),
                task_href: format!("/ui/tasks/{}", s.task_id),
                task_title: task.map(|x| x.title.clone()).unwrap_or_default(),
                depth: s.depth.min(4),
                lane: s.lane.as_str(),
                kind: s.kind.replace('_', " "),
                label: s.label.clone(),
                start: Stamp::new(now, s.started_at),
                end: s.ended_at.map(|e| Stamp::new(now, e)),
                end_iso: Stamp::new(now, end).iso,
                open: s.open,
                point: s.point,
                duration: if s.point {
                    "moment".to_string()
                } else {
                    duration_words(s.seconds)
                },
                from: format!("{start:.4}"),
                len: format!("{:.4}", (end - s.started_at).as_seconds_f64() / width),
            }
        })
        .collect();
    let totals = t
        .totals
        .iter()
        .map(|x| TotalView {
            lane: x.lane.as_str(),
            kind: x.kind.replace('_', " "),
            time: duration_words(x.seconds),
            spans: x.spans,
        })
        .collect();
    TimelineFragment {
        href,
        many: t.tasks.len() > 1,
        tasks: t.tasks.len(),
        tree_truncated: t.tree_truncated,
        rollup: t.rollup,
        paged,
        rows,
        totals,
        older: t.older.as_ref().map(|c| {
            let sep = if t.rollup { "?" } else { "&" };
            format!("/ui/tasks/{id}/timeline{only}{sep}before={c}")
        }),
        range: from
            .zip(to)
            .map(|(a, b)| (Stamp::new(now, a), Stamp::new(now, b))),
        open: t.open,
        id,
    }
}
