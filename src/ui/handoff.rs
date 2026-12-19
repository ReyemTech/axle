//! Session handoff in the UI: the state and reason in words, the context chip, the history
//! lines read from a handoff's row, the per-session state panel (overview agent row and task
//! page) and the handoff page (`GET /ui/handoffs/{id}`).

use super::components::{Nav, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::{Path, State};
use axum::response::Response;
use time::{Duration, OffsetDateTime};

use super::SessionCtx;
use super::task_page::Stamp;
use super::views::{Labels, ProjectLabel, UiError, UiResult, ago, html};
use crate::domain::{
    HandoffBy, HandoffId, HandoffOrigin, HandoffState, HandoffTrigger, ResetMode, SessionId,
};
use crate::http::AppState;
use crate::service::handoff::rules::CONTINUE_WINDOW;
use crate::service::handoff::text;
use crate::store::{Handoff, HandoffQuery, StoreResult, handed_off_note};

/// How long an ended handoff (consumed, cancelled, expired) still shows on its session's
/// panel.
const ENDED_SHOWN: Duration = CONTINUE_WINDOW;

/// A handoff's state on a chip, in words ("Handoff: <word>").
pub fn state_word(state: HandoffState) -> &'static str {
    use HandoffState::*;
    match state {
        Requested => "asked",
        Composing => "writing",
        Saved => "saved",
        Resetting => "saved — clearing",
        AwaitingClear => "ready — type /clear",
        Consumed => "loaded",
        Cancelled => "cancelled",
        Expired => "expired",
    }
}

/// Why it was asked for, in words: "context 72%", "task axl-… finished", "asked by you".
pub fn reason(h: &Handoff) -> String {
    match h.origin {
        Some(HandoffOrigin::User) => return "started by the agent at your request".to_string(),
        Some(HandoffOrigin::Context) => {
            return match h.context_percent {
                Some(p) => format!("started by the agent: context {}%", p.round()),
                None => "started by the agent: context full".to_string(),
            };
        }
        None => {}
    }
    match h.trigger {
        HandoffTrigger::Context => match h.context_percent {
            Some(p) => format!("context {}%", p.round()),
            None => "context full".to_string(),
        },
        HandoffTrigger::TaskDone => match h.task_id {
            Some(t) => format!("task {} finished", crate::domain::short_id(t)),
            None => "task finished".to_string(),
        },
        HandoffTrigger::Human => match h.requested_by {
            HandoffBy::Human => "asked by you".to_string(),
            HandoffBy::Axle => "asked by Axle".to_string(),
        },
    }
}

/// A server-written detail as the tail of a sentence ("Not saved" → "not saved").
fn tail(detail: Option<&str>, default: &str) -> String {
    let d = detail.unwrap_or(default);
    let mut chars = d.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => default.to_string(),
    }
}

/// The handoff's history, oldest first, from the times its row keeps: why it was asked, the
/// save, how the reset went, the load into a session, or why it ended.
pub fn lines(h: &Handoff, agent: &str) -> Vec<(OffsetDateTime, String)> {
    let mut out = Vec::new();
    out.push((
        h.created_at,
        match (h.origin, h.trigger) {
            (Some(HandoffOrigin::User), _) => {
                format!("Handoff started by {agent} at your request")
            }
            (Some(HandoffOrigin::Context), _) => match h.context_percent {
                Some(p) => format!(
                    "Handoff started by {agent}: its context was full ({}%)",
                    p.round()
                ),
                None => format!("Handoff started by {agent}: its context was full"),
            },
            (None, trigger) => match trigger {
                HandoffTrigger::Human => match h.requested_by {
                    HandoffBy::Human => "Handoff asked by you".to_string(),
                    HandoffBy::Axle => "Handoff asked by Axle".to_string(),
                },
                _ => format!("Handoff asked ({})", reason(h)),
            },
        },
    ));
    // A handoff asked again keeps that as its detail until something else replaces it.
    let reasked = h.detail.as_deref() == Some(text::REASKED);
    if reasked {
        out.push((h.created_at, text::REASKED.to_string()));
    }
    if let Some(at) = h.saved_at {
        out.push((at, format!("Handoff saved by {agent}")));
    }
    let ended = matches!(h.state, HandoffState::Cancelled | HandoffState::Expired);
    if let Some(at) = h.reset_at {
        let by = h.driver.map_or("the pane driver", |d| d.as_str());
        match h.reset_mode {
            // Cleared only once a session loaded it; a reset that ended otherwise was asked
            // for, not confirmed (the bridge refuses one no longer wanted).
            Some(ResetMode::Driver) => out.push((
                at,
                match h.state {
                    HandoffState::Resetting => format!("Clearing in place by {by}"),
                    HandoffState::Consumed => format!("Cleared in place by {by}"),
                    _ => format!("Asked {by} to clear it in place"),
                },
            )),
            Some(ResetMode::Human) => out.push((
                at,
                match h.detail.as_deref().filter(|_| !ended && !reasked) {
                    Some(why) => format!("Waiting for you to type /clear ({why})"),
                    None => "Waiting for you to type /clear".to_string(),
                },
            )),
            None => {}
        }
    }
    if let Some(at) = h.consumed_at {
        out.push((at, handed_off_note(h.to_session_id == Some(h.session_id))));
    }
    match h.state {
        HandoffState::Cancelled => out.push((
            h.updated_at,
            format!(
                "Handoff cancelled: {}",
                tail(h.detail.as_deref(), "no reason given")
            ),
        )),
        HandoffState::Expired => out.push((
            h.updated_at,
            format!(
                "Handoff expired: {}",
                tail(h.detail.as_deref(), "timed out")
            ),
        )),
        _ => {}
    }
    out
}

/// A session's handoff, as its panel shows it: the live one, else one that ended or was
/// loaded into it within `ENDED_SHOWN`.
pub struct HandoffPanel {
    pub id: String,
    /// "Handoff: <word>".
    pub chip: String,
    /// `reason`.
    pub why: String,
    /// The newest history line.
    pub line: String,
    /// Cancel handoff applies.
    pub live: bool,
    /// It has a body to view.
    pub viewable: bool,
}

/// The context chip: "Context 72%", with " · high" (warn) at or over the threshold.
pub struct ContextChip {
    pub text: String,
    pub high: bool,
    /// The source and age, for the tooltip.
    pub title: String,
}

fn source_words(source: &str) -> &str {
    match source {
        "claude_transcript" => "Claude Code transcript",
        "claude_statusline" => "Claude Code status line",
        "claude_statusline_file" => "Claude Code status line (third-party file)",
        "codex_app_server" => "Codex app server",
        "codex_rollout" => "Codex rollout",
        other => other,
    }
}

/// The context chip of `session`, against `threshold` (`handoff.context_percent`).
pub async fn context_chip(
    state: &AppState,
    session: SessionId,
    threshold: u32,
    now: OffsetDateTime,
) -> StoreResult<Option<ContextChip>> {
    let runtime = state.store.session_runtime(&[session]).await?;
    Ok(context_chip_from(runtime.first(), threshold, now))
}

/// `context_chip` from the session's runtime row, already read.
pub fn context_chip_from(
    runtime: Option<&crate::store::SessionRuntime>,
    threshold: u32,
    now: OffsetDateTime,
) -> Option<ContextChip> {
    let c = runtime?.context.clone()?;
    let high = c.percent >= f64::from(threshold);
    let pct = c.percent.round();
    Some(ContextChip {
        text: if high {
            format!("Context {pct}% · high")
        } else {
            format!("Context {pct}%")
        },
        high,
        title: format!(
            "How full the context window is: from the {}, {}. A handoff is asked at {threshold}%.",
            source_words(&c.source),
            ago(now, c.at)
        ),
    })
}

/// The handoff `session` shows (see [`HandoffPanel`]); `agent` names it in the lines.
pub async fn session_panel(
    state: &AppState,
    agent: crate::domain::AgentId,
    session: SessionId,
    label: &str,
    now: OffsetDateTime,
) -> StoreResult<Option<HandoffPanel>> {
    // The live one first: sibling sessions of the same agent never push it out of a list.
    let found = match state.store.live_handoff(session).await? {
        Some(h) => Some(h),
        None => {
            // Else the newest that ended just now: one this session sent, or one it received
            // (another session's, so looked for among the agent's latest).
            let sent = state
                .store
                .list_handoffs(&HandoffQuery {
                    session: Some(session),
                    limit: 1,
                    ..HandoffQuery::default()
                })
                .await?
                .into_iter()
                .next();
            let received = state
                .store
                .list_handoffs(&HandoffQuery {
                    agent: Some(agent),
                    states: vec![HandoffState::Consumed],
                    limit: 20,
                    ..HandoffQuery::default()
                })
                .await?
                .into_iter()
                .find(|h| h.to_session_id == Some(session) && h.session_id != session);
            sent.into_iter()
                .chain(received)
                .filter(|h| now - h.updated_at <= ENDED_SHOWN)
                .max_by_key(|h| h.updated_at)
        }
    };
    Ok(found.map(|h| panel_of(&h, label)))
}

/// `session_panel` from `rows`, every handoff the session sent or received
/// (`Store::handoffs_of_sessions`, newest first), so a page of agents reads them once. The
/// handoff it received counts when the agent's own consumed handoff points at it, as in
/// `session_panel` (which looks among the agent's latest 20 only).
pub fn session_panel_from(
    rows: &[Handoff],
    agent: crate::domain::AgentId,
    session: SessionId,
    label: &str,
    now: OffsetDateTime,
) -> Option<HandoffPanel> {
    let found = match rows
        .iter()
        .find(|h| h.session_id == session && h.state.is_live())
    {
        Some(h) => Some(h),
        None => {
            // Newest first: the first of this session's is the newest it sent.
            let sent = rows.iter().find(|h| h.session_id == session);
            let received = rows.iter().find(|h| {
                h.agent_id == agent
                    && h.state == HandoffState::Consumed
                    && h.to_session_id == Some(session)
                    && h.session_id != session
            });
            sent.into_iter()
                .chain(received)
                .filter(|h| now - h.updated_at <= ENDED_SHOWN)
                .max_by_key(|h| h.updated_at)
        }
    };
    found.map(|h| panel_of(h, label))
}

fn panel_of(h: &Handoff, label: &str) -> HandoffPanel {
    let line = lines(h, label).pop().map(|(_, l)| l).unwrap_or_default();
    HandoffPanel {
        id: h.id.to_string(),
        chip: format!("Handoff: {}", state_word(h.state)),
        why: reason(h),
        line,
        live: h.state.is_live(),
        viewable: h.body.is_some(),
    }
}

pub struct LineView {
    pub at: Stamp,
    pub text: String,
}

#[derive(Template)]
#[template(path = "handoff.html")]
struct HandoffPage {
    shell: Shell,
    id: String,
    agent: String,
    project: ProjectLabel,
    chip: String,
    why: String,
    live: bool,
    created: Stamp,
    lines: Vec<LineView>,
    body: Option<String>,
    task: Option<(String, String)>,
}

impl HandoffPage {
    /// The body as safe HTML from its markdown (raw HTML shows as text).
    fn body_html(&self) -> String {
        self.body
            .as_deref()
            .map(|b| super::markdown::render(b, Some(&format!("handoff-{}", self.id))))
            .unwrap_or_default()
    }
}

/// `GET /ui/handoffs/{id}`: one handoff, its history lines and its agent-written body.
pub async fn handoff_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id: HandoffId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such handoff."))?;
    let h = state
        .store
        .get_handoff(id)
        .await?
        .ok_or(UiError::NotFound("No such handoff."))?;
    let now = state.clock.now();
    let mut labels = Labels::load(&*state.store).await?;
    let agent = labels.agent_label(h.agent_id).await?;
    let task = match h.task_id {
        Some(t) => labels
            .task_title(t)
            .await?
            .map(|title| (t.to_string(), title)),
        None => None,
    };
    let page = HandoffPage {
        shell: Shell::load(&state, &session, Nav::Home).await?,
        id: h.id.to_string(),
        project: labels.project(h.project_id),
        chip: format!("Handoff: {}", state_word(h.state)),
        why: reason(&h),
        live: h.state.is_live(),
        created: Stamp::new(now, h.created_at),
        lines: lines(&h, &agent)
            .into_iter()
            .map(|(at, text)| LineView {
                at: Stamp::new(now, at),
                text,
            })
            .collect(),
        body: h.body.clone(),
        task,
        agent,
    };
    html(&page)
}

/// The task page's handoff controls beside the owner: its session's panel, and Hand off
/// while that session is live.
pub struct OwnerHandoff {
    pub session_id: String,
    pub label: String,
    pub live: bool,
    pub panel: Option<HandoffPanel>,
}

impl OwnerHandoff {
    /// The live handoff's id (what Cancel handoff acts on).
    pub fn live_handoff(&self) -> Option<&str> {
        self.panel
            .as_ref()
            .filter(|h| h.live)
            .map(|h| h.id.as_str())
    }
}

/// The owner session's handoff controls of `task`, when it has an owner session.
pub(super) async fn owner_handoff(
    state: &AppState,
    labels: &mut Labels<'_>,
    task: &crate::domain::Task,
    now: OffsetDateTime,
) -> StoreResult<Option<OwnerHandoff>> {
    let Some(session) = task.owner_session_id else {
        return Ok(None);
    };
    let Some(s) = state.store.get_session(session).await? else {
        return Ok(None);
    };
    let label = labels.agent_label(s.agent_id).await?;
    let panel = session_panel(state, s.agent_id, session, &label, now).await?;
    Ok(Some(OwnerHandoff {
        session_id: session.to_string(),
        live: s.last_heartbeat_at >= now - state.config.presence_stale,
        label,
        panel,
    }))
}
