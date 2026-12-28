//! Activity (UI rework, spec D.2): Inbox and History merged into one log of what happened,
//! with one filter bar and tabs that are views of it:
//!
//! - **For you** (the default): the human's unarchived mail, beside a reader. Opening a
//!   message addressed to the human marks it read.
//! - **All messages**: every message, newest first, 50 to a page (`before` cursor).
//! - **Search**: a message tab with `q` set lists the messages matching every word.
//! - **Finished tasks**: every finished task, newest first, 50 to a page (`after` cursor),
//!   filtered by title (`q`); `unseen=auto` lists the auto-acked, unseen set the board links
//!   to, with an "Ack these" form for the rows on the page.
//! - **Events**: the cross-project task event log, newest first, 50 to a page.
//!
//! Every tab follows the project scope (`?project=`, else the remembered one). The old
//! `/ui/inbox` and `/ui/history` URLs redirect here with their query kept.

use super::components::{Nav, PickerOptions, ProjectPicker, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::{Query, RawQuery, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use std::collections::HashMap;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::SessionCtx;
use super::task_page::{MessageView, message_view};
use super::views::{
    BoardQuery, Labels, ProjectLabel, ProjectOption, UiError, UiResult, ago, board_filter, html,
    picker_over, project_options,
};
use crate::domain::{
    Actor, Address, Message, MessageId, ProjectId, Task, TaskEventKind, TaskId, TaskStatus,
    ack_state,
};
use crate::http::AppState;
use crate::service::messages::InboxFilter;
use crate::service::settings;
use crate::service::tasks::Caller;
use crate::store::{DoneFilter, TaskFilter, TaskOrder};

/// Activity's own path.
pub const ACTIVITY: &str = "/ui/activity";
/// Messages per page of the all-messages feed.
pub const FEED_PER_PAGE: u32 = 50;
/// Most unarchived messages the For you tab lists at once (oldest first, like agents').
pub const INBOX_LIMIT: u32 = 100;
/// Most search results shown.
pub const SEARCH_LIMIT: u32 = 50;
/// Agents the compose "To" picker starts with (most recently active); typing searches the
/// rest on the server.
pub const COMPOSE_AGENTS: u32 = 20;
/// Finished tasks per page.
pub const FINISHED_PAGE: u32 = 50;
/// Events per page.
pub const EVENTS_PAGE: u32 = 50;

#[derive(Deserialize, Default)]
pub struct ActivityQuery {
    /// `for-you` (the default; `inbox` is the old name), `all` or `finished`.
    #[serde(default)]
    pub view: Option<String>,
    /// A project id or key; blank is All projects. Absent: the remembered scope.
    #[serde(default)]
    pub project: Option<String>,
    /// Message search words, or a finished task's title.
    #[serde(default)]
    pub q: Option<String>,
    /// The message open in the reader.
    #[serde(default)]
    pub m: Option<String>,
    /// All-messages cursor: messages older than this one.
    #[serde(default)]
    pub before: Option<String>,
    /// Finished-tasks cursor: the last task id of the previous page.
    #[serde(default)]
    pub after: Option<String>,
    /// `auto`: only the auto-acked, unseen finished tasks. Anything else is ignored.
    #[serde(default)]
    pub unseen: Option<String>,
    /// Events cursor: events older than this event id.
    #[serde(default)]
    pub event_before: Option<String>,
}

/// Where a reply to the open message goes.
pub struct ReplyTarget {
    pub to_kind: &'static str,
    pub to: String,
    pub label: String,
    pub subject: String,
}

pub struct AgentOption {
    pub id: String,
    pub label: String,
}

/// One tab of the page.
pub struct Tab {
    pub label: &'static str,
    /// The For you tab's unread count, shown beside its label as "· 3 unread" and kept live
    /// (`#activity-unread`, `transport::counters_html`); `None` on the other tabs.
    pub unread: Option<u32>,
    pub href: String,
    pub current: bool,
}

/// The message tabs' list and reader.
pub struct Messages {
    /// `inbox`, `all` or `search`.
    pub view: &'static str,
    /// This list's own URL (live re-fetch), without the cursor.
    pub list_href: String,
    pub items: Vec<MessageView>,
    /// The For you tab hit `INBOX_LIMIT`.
    pub truncated: bool,
    pub older: Option<String>,
    pub selected: Option<MessageView>,
    /// The open message is in the human's mail (so it can be archived).
    pub archivable: bool,
    /// The scope Archive, Reply and New message return to: the project, or blank for an
    /// explicit All projects.
    pub scope: Option<String>,
    pub reply: Option<ReplyTarget>,
    pub projects: Vec<ProjectOption>,
    pub agents: Vec<AgentOption>,
}

impl Messages {
    /// The New message "To" picker's choices: every project, then the agents.
    pub fn recipients(&self) -> PickerOptions {
        let o = self.projects.iter().fold(PickerOptions::new(), |o, p| {
            o.grouped(
                super::options::RECIPIENT_PROJECTS,
                format!("project:{}", p.id),
                &p.name,
                p.selected,
            )
        });
        self.agents.iter().fold(o, |o, a| {
            o.grouped(
                super::options::RECIPIENT_AGENTS,
                format!("agent:{}", a.id),
                &a.label,
                false,
            )
        })
    }
}

/// One finished task, on the Finished tasks tab and in Home's Recent.
pub struct FinishedRow {
    pub id: String,
    pub outcome: &'static str,
    pub title: String,
    pub project: ProjectLabel,
    /// The parent `(id, title)` when the task is a subtask.
    pub parent: Option<(String, String)>,
    /// Who finished it (its last holder), when known.
    pub owner: Option<String>,
    /// Its newest PR: `(text, url)`, e.g. `("PR #312 merged", url)`.
    pub pr: Option<(String, String)>,
    /// RFC 3339, from the done timestamp or cancellation event.
    pub finished_at: String,
    pub finished_ago: String,
    /// `unseen`, `acked` or `auto-acked`.
    pub state: &'static str,
}

/// The Finished tasks tab.
pub struct Finished {
    pub auto: bool,
    pub rows: Vec<FinishedRow>,
    /// The next page's full href, filters kept.
    pub next: Option<String>,
    /// This page's URL, where Ack these returns to (and the live re-fetch).
    pub back: String,
    /// The filters without the cursor and `unseen`, to switch the unseen view.
    pub all_href: String,
    pub auto_href: String,
}

/// One row in the cross-project event feed.
pub struct EventRow {
    pub id: String,
    pub task_id: String,
    pub task_title: String,
    pub project: ProjectLabel,
    pub kind: String,
    pub actor: String,
    pub at: String,
    pub ago: String,
    pub note: Option<String>,
}

/// The Events tab.
pub struct Events {
    pub rows: Vec<EventRow>,
    pub older: Option<String>,
}

#[derive(Template)]
#[template(path = "activity.html")]
struct ActivityPage {
    shell: Shell,
    tabs: Vec<Tab>,
    /// `for-you`, `all` or `finished`: the filter form keeps it.
    view: &'static str,
    q: String,
    /// The scope in words: a project's name or "All projects".
    scope_name: String,
    project_picker: ProjectPicker,
    messages: Option<Messages>,
    finished: Option<Finished>,
    events: Option<Events>,
    events_href: String,
}

fn parse_id(raw: Option<&str>, what: &str) -> UiResult<Option<MessageId>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s
            .parse()
            .map(Some)
            .map_err(|_| UiError::Invalid(format!("Bad {what}."))),
        None => Ok(None),
    }
}

fn internal(e: impl std::fmt::Display) -> UiError {
    UiError::Internal(e.to_string())
}

/// `/ui/activity` with `pairs`, in their order, URL-encoded (empty values kept: a blank
/// `project` is an explicit All projects).
pub fn href(pairs: &[(&str, &str)]) -> String {
    let query = serde_urlencoded::to_string(pairs).unwrap_or_default();
    if query.is_empty() {
        ACTIVITY.to_string()
    } else {
        format!("{ACTIVITY}?{query}")
    }
}

/// `GET /ui/inbox`: Activity, with the query as it was (`view=all`, `q`, `m`, `before`).
pub async fn inbox_redirect(RawQuery(q): RawQuery) -> Response {
    let to = match q.filter(|q| !q.is_empty()) {
        Some(q) => format!("{ACTIVITY}?{q}"),
        None => ACTIVITY.to_string(),
    };
    Redirect::permanent(&to).into_response()
}

/// `GET /ui/history`: Activity's Finished tasks tab, with the query as it was (`project`,
/// `q`, `unseen`, `after`).
pub async fn history_redirect(RawQuery(q): RawQuery) -> Response {
    let kept: Vec<&str> = q
        .as_deref()
        .unwrap_or_default()
        .split('&')
        .filter(|kv| !kv.is_empty() && kv.split('=').next() != Some("view"))
        .collect();
    let mut to = format!("{ACTIVITY}?view=finished");
    for kv in kept {
        to.push('&');
        to.push_str(kv);
    }
    Redirect::permanent(&to).into_response()
}

/// `GET /ui/activity`.
pub async fn activity(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(mut q): Query<ActivityQuery>,
) -> UiResult<Response> {
    q.project = super::nav::scoped_project(&state, &session, q.project.take()).await?;
    let project = board_filter(
        &*state.store,
        &BoardQuery {
            project: q.project.clone(),
            expand: None,
            priority: None,
        },
    )
    .await?;
    let project_id = project.as_ref().map(|p| p.id);
    // The scope the page's own links keep: the project, or an explicit All projects.
    let project_param = project_id
        .map(|p| p.to_string())
        .or_else(|| super::nav::explicit_all(q.project.as_deref()).then(String::new));
    let search =
        q.q.as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
    let view: &'static str = match q.view.as_deref() {
        Some("all") => "all",
        Some("finished") => "finished",
        Some("events") => "events",
        _ => "for-you",
    };

    let mut labels = Labels::load(&*state.store).await?;
    // Messages and tasks name their agents: every live agent in one read, not one each.
    labels.prefetch_agents().await?;
    let (messages, finished, events) = match view {
        "finished" => (
            None,
            Some(finished(&state, &mut labels, &q, project_id, &project_param, &search).await?),
            None,
        ),
        "events" => (
            None,
            None,
            Some(events(&state, &mut labels, &q, project_id, &project_param).await?),
        ),
        _ => (
            Some(
                messages(
                    &state,
                    &mut labels,
                    &q,
                    view,
                    project_id,
                    &project_param,
                    &search,
                )
                .await?,
            ),
            None,
            None,
        ),
    };

    // A full page reads the unread count with the top bar's shared counts (one computation,
    // `transport::snapshot`); a boosted one, which has no top bar, counts it alone.
    let (shell, unread) = if session.partial {
        let unread = state
            .messages
            .human_unread_count(None)
            .await
            .map_err(internal)?;
        (Shell::content_only(&session, Nav::Activity), unread)
    } else {
        let snap = super::transport::snapshot(&state).await?;
        (
            Shell::with_pulse(&session, Nav::Activity, snap.pulse.clone()),
            snap.unread,
        )
    };
    let tab = |v: &str| -> String {
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        if v != "for-you" {
            pairs.push(("view", v));
        }
        if let Some(p) = project_param.as_deref() {
            pairs.push(("project", p));
        }
        href(&pairs)
    };
    let tabs = vec![
        Tab {
            label: "For you",
            unread: Some(unread),
            href: tab("for-you"),
            current: view == "for-you",
        },
        Tab {
            label: "All messages",
            unread: None,
            href: tab("all"),
            current: view == "all",
        },
        Tab {
            label: "Finished tasks",
            unread: None,
            href: tab("finished"),
            current: view == "finished",
        },
        Tab {
            label: "Events",
            unread: None,
            href: tab("events"),
            current: view == "events",
        },
    ];

    let recent = super::views::recent_projects(&state, &shell, labels.projects.values()).await?;
    html(&ActivityPage {
        shell,
        tabs,
        view,
        q: search,
        scope_name: project
            .as_ref()
            .map_or_else(|| "All projects".to_string(), |p| p.display_name.clone()),
        project_picker: picker_over(
            ProjectPicker::new("activity-project", "project", "Project")
                .with_all("All projects")
                .hidden_label()
                .recent(recent),
            &project_options(&labels, project_id),
        ),
        messages,
        finished,
        events,
        events_href: {
            let mut pairs = vec![("view", "events")];
            if let Some(p) = project_param.as_deref() {
                pairs.push(("project", p));
            }
            if let Some(cursor) = q
                .event_before
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                pairs.push(("event_before", cursor));
            }
            href(&pairs)
        },
    })
}

async fn events(
    state: &AppState,
    labels: &mut Labels<'_>,
    q: &ActivityQuery,
    project: Option<ProjectId>,
    project_param: &Option<String>,
) -> UiResult<Events> {
    let before = q
        .event_before
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse()
                .map_err(|_| UiError::Invalid("Bad event cursor.".into()))
        })
        .transpose()?;
    let mut rows = state
        .store
        .task_events_activity_page(project, before, EVENTS_PAGE + 1)
        .await?;
    let has_older = rows.len() > EVENTS_PAGE as usize;
    rows.truncate(EVENTS_PAGE as usize);
    let older = if has_older {
        rows.last().map(|last| {
            let mut pairs = vec![("view", "events")];
            if let Some(p) = project_param.as_deref() {
                pairs.push(("project", p));
            }
            let cursor = last.event.id.to_string();
            pairs.push(("event_before", cursor.as_str()));
            href(&pairs)
        })
    } else {
        None
    };
    let now = state.clock.now();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let at = row
            .event
            .at
            .format(&Rfc3339)
            .map_err(|e| UiError::Internal(e.to_string()))?;
        let kind = format!("{:?}", row.event.kind);
        let kind = kind
            .chars()
            .flat_map(|c| {
                if c.is_uppercase() {
                    vec![' ', c.to_ascii_lowercase()]
                } else {
                    vec![c]
                }
            })
            .collect::<String>()
            .trim()
            .to_string();
        items.push(EventRow {
            id: row.event.id.to_string(),
            task_id: row.event.task_id.to_string(),
            task_title: row.task_title,
            project: labels.project(row.project_id),
            kind,
            actor: labels.task_event_actor_label(&row.event).await?,
            at,
            ago: ago(now, row.event.at),
            note: row.event.note,
        });
    }
    Ok(Events { rows: items, older })
}

/// The message tabs: For you, All messages, or search results.
async fn messages(
    state: &AppState,
    labels: &mut Labels<'_>,
    q: &ActivityQuery,
    view: &'static str,
    project: Option<ProjectId>,
    project_param: &Option<String>,
    search: &str,
) -> UiResult<Messages> {
    let now = state.clock.now();
    let store = &*state.store;
    let view = if !search.is_empty() { "search" } else { view };
    let selected_id = parse_id(q.m.as_deref(), "message id")?;
    let before = parse_id(q.before.as_deref(), "cursor")?;

    // Open first, so the list below already shows it read.
    let selected_msg = match selected_id {
        Some(id) => Some(
            store
                .get_message(id)
                .await?
                .ok_or(UiError::NotFound("No such message."))?,
        ),
        None => None,
    };
    if let Some(m) = &selected_msg
        && m.to == Address::Human
    {
        state
            .messages
            .mark_read(Caller::Human, &[m.id])
            .await
            .map_err(internal)?;
    }

    // This view's URL with `extra` pairs after its own.
    let base = |extra: &[(&str, &str)]| -> String {
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        match view {
            "search" => {
                if q.view.as_deref() == Some("all") {
                    pairs.push(("view", "all"));
                }
                pairs.push(("q", search));
            }
            "all" => pairs.push(("view", "all")),
            _ => {}
        }
        if let Some(p) = project_param.as_deref() {
            pairs.push(("project", p));
        }
        pairs.extend_from_slice(extra);
        href(&pairs)
    };
    // The messages first, then their views: every thread title in one read.
    let mut listed: Vec<(Message, bool)> = Vec::new();
    let mut truncated = false;
    let mut older = None;
    match view {
        "inbox" | "for-you" => {
            let mut got = state
                .messages
                .human_inbox(InboxFilter {
                    // In a project scope, that project's mail: filtered before the limit,
                    // so other projects' mail never crowds it out.
                    project,
                    limit: Some(INBOX_LIMIT),
                    ..InboxFilter::default()
                })
                .await
                .map_err(internal)?;
            truncated = got.len() == INBOX_LIMIT as usize;
            got.reverse();
            for item in got {
                let unread = item.read_at.is_none();
                listed.push((item.message, unread));
            }
        }
        "all" => {
            let mut page = store
                .list_messages(project, before, FEED_PER_PAGE + 1)
                .await?;
            if page.len() > FEED_PER_PAGE as usize {
                page.truncate(FEED_PER_PAGE as usize);
                older = page.last().map(|m| base(&[("before", &m.id.to_string())]));
            }
            listed.extend(page.into_iter().map(|m| (m, false)));
        }
        _ => {
            let found = state
                .messages
                .search(search, project, SEARCH_LIMIT)
                .await
                .map_err(internal)?;
            listed.extend(found.into_iter().map(|m| (m, false)));
        }
    }
    let thread_of = |m: &Message| {
        let to = match m.to {
            Address::Task(t) => Some(t),
            _ => None,
        };
        m.task_id.into_iter().chain(to)
    };
    let threads: Vec<TaskId> = listed
        .iter()
        .flat_map(|(m, _)| thread_of(m))
        .chain(selected_msg.iter().flat_map(thread_of))
        .collect();
    labels.prefetch_titles(&threads).await?;
    let mut items = Vec::with_capacity(listed.len());
    for (m, unread) in &listed {
        let mut v = message_view(labels, now, m).await?;
        v.unread = *unread;
        items.push(v);
    }
    let ids: Vec<MessageId> = items.iter().filter_map(|v| v.id.parse().ok()).collect();
    let receipts = store.message_receipts(&ids).await?;
    let cursor = before.map(|b| b.to_string());
    for (v, r) in items.iter_mut().zip(receipts) {
        v.receipt = Some(r.state());
        let mut extra: Vec<(&str, &str)> = Vec::new();
        if let Some(c) = cursor.as_deref() {
            extra.push(("before", c));
        }
        extra.push(("m", &v.id));
        v.href = base(&extra);
    }

    let (selected, reply, archivable) = match &selected_msg {
        Some(m) => {
            let mut v = message_view(labels, now, m).await?;
            v.receipt = store
                .message_receipts(&[m.id])
                .await?
                .first()
                .map(|r| r.state());
            let reply = reply_target(m).map(|mut r| {
                r.label = match (m.task_id, &v.task) {
                    (Some(_), Some((_, title))) => format!("thread: {title}"),
                    (Some(_), None) => "the thread".into(),
                    (None, _) => v.from.clone(),
                };
                r
            });
            (Some(v), reply, m.to == Address::Human)
        }
        None => (None, None, false),
    };

    // Compose targets: every project and the `COMPOSE_AGENTS` most recently active agents;
    // the picker searches the server (`/ui/options/recipients`) for the rest.
    let mut agents: Vec<AgentOption> = Vec::new();
    let top = store
        .agent_options(&crate::store::OptionSearch {
            project: None,
            text: None,
            limit: COMPOSE_AGENTS,
        })
        .await?;
    for m in top {
        let agent = m.agent;
        let project = agent
            .project_id
            .map(|p| format!(" · {}", labels.project(p).name))
            .unwrap_or_default();
        agents.push(AgentOption {
            id: agent.id.to_string(),
            label: format!(
                "{}{project}",
                super::options::agent_label(&agent.harness, &agent.host)
            ),
        });
    }
    agents.sort_by(|a, b| a.label.cmp(&b.label));
    let open = selected_id.map(|m| m.to_string());

    Ok(Messages {
        view,
        list_href: match open.as_deref() {
            Some(m) => base(&[("m", m)]),
            None => base(&[]),
        },
        items,
        truncated,
        older,
        selected,
        archivable,
        scope: project_param.clone(),
        reply,
        projects: project_options(labels, project),
        agents,
    })
}

/// The Finished tasks tab.
async fn finished(
    state: &AppState,
    labels: &mut Labels<'_>,
    q: &ActivityQuery,
    project: Option<ProjectId>,
    project_param: &Option<String>,
    search: &str,
) -> UiResult<Finished> {
    let now = state.clock.now();
    let auto = q.unseen.as_deref() == Some("auto");
    // The store answers an unknown cursor with an empty page; a bad one is a 404 here.
    let after_raw = q.after.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let after: Option<TaskId> = match after_raw {
        Some(raw) => {
            let id: TaskId = raw
                .parse()
                .map_err(|_| UiError::NotFound("No such page."))?;
            // The cursor must be a finished task in the filtered project, like every page's last row.
            match state.store.get_task(id).await? {
                Some(t)
                    if matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled)
                        && project.is_none_or(|p| p == t.project_id) => {}
                _ => return Err(UiError::NotFound("No such page.")),
            }
            Some(id)
        }
        None => None,
    };

    // Each task's auto-ack window is its own project's `done.auto_ack_days`.
    let all = settings::all_effective(&*state.store).await?;
    let mut filter = TaskFilter {
        project,
        // The auto-acked view is specifically about done tasks; the ordinary finished view
        // includes both done and cancelled outcomes.
        status: auto.then_some(TaskStatus::Done),
        title: (!search.is_empty()).then(|| search.to_string()),
        order: TaskOrder::FinishedNewest,
        after,
        limit: Some(FINISHED_PAGE + 1),
        done: DoneFilter::Any,
        ..TaskFilter::default()
    };
    if auto {
        all.done_filter(&mut filter, true, now);
    }
    let mut tasks = state.store.list_tasks(&filter).await?;
    let more = tasks.len() > FINISHED_PAGE as usize;
    tasks.truncate(FINISHED_PAGE as usize);

    let link = |auto: bool, after: Option<&str>| -> String {
        let mut pairs: Vec<(&str, &str)> = vec![("view", "finished")];
        if auto {
            pairs.push(("unseen", "auto"));
        }
        if let Some(p) = project_param.as_deref() {
            pairs.push(("project", p));
        }
        if !search.is_empty() {
            pairs.push(("q", search));
        }
        if let Some(a) = after {
            pairs.push(("after", a));
        }
        href(&pairs)
    };
    let next = match (more, tasks.last()) {
        (true, Some(last)) => Some(link(auto, Some(&last.id.to_string()))),
        _ => None,
    };
    let rows = finished_rows(labels, &tasks, now, |t| {
        ack_state(t, all.done_cutoff(Some(t.project_id), now)).map_or("unseen", |s| s.as_str())
    })
    .await?;
    Ok(Finished {
        auto,
        rows,
        next,
        back: link(auto, after_raw),
        all_href: link(false, None),
        auto_href: link(true, None),
    })
}

/// Rows for finished `tasks`: parents' titles, owners and PRs in one read each.
pub(super) async fn finished_rows(
    labels: &mut Labels<'_>,
    tasks: &[Task],
    now: OffsetDateTime,
    state_of: impl Fn(&Task) -> &'static str,
) -> UiResult<Vec<FinishedRow>> {
    let parents: Vec<TaskId> = tasks.iter().filter_map(|t| t.parent_id).collect();
    labels.prefetch_titles(&parents).await?;
    let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
    let cancelled_ids: Vec<TaskId> = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Cancelled)
        .map(|t| t.id)
        .collect();
    let cancelled_at: HashMap<TaskId, OffsetDateTime> = if cancelled_ids.is_empty() {
        HashMap::new()
    } else {
        let (cancelled_events, declined_events) = tokio::try_join!(
            labels
                .store
                .latest_task_events(&cancelled_ids, TaskEventKind::Cancelled),
            labels
                .store
                .latest_task_events(&cancelled_ids, TaskEventKind::RequestDeclined),
        )?;
        let mut at_by_task = HashMap::new();
        for event in cancelled_events.into_iter().chain(declined_events) {
            at_by_task
                .entry(event.task_id)
                .and_modify(|at: &mut OffsetDateTime| {
                    if event.at > *at {
                        *at = event.at;
                    }
                })
                .or_insert(event.at);
        }
        at_by_task
    };
    let prs = if ids.is_empty() {
        Vec::new()
    } else {
        labels.task_prs(&ids).await?
    };
    let mut rows = Vec::with_capacity(tasks.len());
    for t in tasks {
        let parent = match t.parent_id {
            Some(p) => labels
                .task_title(p)
                .await?
                .map(|title| (p.to_string(), title)),
            None => None,
        };
        let owner = match t.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        // The task's current PR (`current_pr`), as Board cards show it: a closed PR that a
        // replacement superseded sorts last, so the newest link alone is not the answer.
        let stack: Vec<crate::domain::TaskPr> =
            prs.iter().filter(|p| p.task_id == t.id).cloned().collect();
        let pr = crate::store::current_pr(&stack).map(|p| {
            let state = match p.state {
                crate::domain::PrState::Merged => " merged",
                crate::domain::PrState::Closed => " closed",
                _ => "",
            };
            let text = match p.number {
                Some(n) => format!("PR #{n}{state}"),
                None => format!("PR{state}"),
            };
            (text, p.url.clone())
        });
        let finished_at = match t.status {
            TaskStatus::Done => t
                .done_at
                .ok_or_else(|| UiError::Internal(format!("done task {} has no done_at", t.id)))?,
            TaskStatus::Cancelled => *cancelled_at.get(&t.id).ok_or_else(|| {
                UiError::Internal(format!("cancelled task {} has no cancellation event", t.id))
            })?,
            status => {
                return Err(UiError::Internal(format!(
                    "task {} has unfinished status {}",
                    t.id,
                    status.as_str()
                )));
            }
        };
        rows.push(FinishedRow {
            id: t.id.to_string(),
            outcome: t.status.as_str(),
            title: t.title.clone(),
            project: labels.project(t.project_id),
            parent,
            owner,
            pr,
            finished_at: finished_at.format(&Rfc3339).unwrap_or_default(),
            finished_ago: ago(now, finished_at),
            state: state_of(t),
        });
    }
    Ok(rows)
}

/// Where the human's reply to `m` goes: its task thread, else its sending agent (with an
/// empty `label` for the caller to fill). `None` for the human's own messages.
pub(super) fn reply_target(m: &Message) -> Option<ReplyTarget> {
    match (m.task_id, m.from) {
        (Some(t), _) => Some(ReplyTarget {
            to_kind: "task",
            to: t.to_string(),
            label: String::new(),
            subject: String::new(),
        }),
        (None, Actor::Agent(agent, _)) => Some(ReplyTarget {
            to_kind: "agent",
            to: agent.to_string(),
            label: String::new(),
            subject: reply_subject(m.subject.as_deref()),
        }),
        // The human's own message: no one to reply to.
        (None, Actor::Human) => None,
    }
}

use crate::service::messages::reply_subject;

#[cfg(test)]
mod tests {
    use super::reply_subject;

    #[test]
    fn reply_subjects_are_not_doubled() {
        assert_eq!(reply_subject(Some("Hi")), "Re: Hi");
        assert_eq!(reply_subject(Some("re: Hi")), "re: Hi");
        assert_eq!(reply_subject(None), "");
    }
}
