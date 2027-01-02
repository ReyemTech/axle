//! Chat (`/ui/chat`): the human's conversations with agents, one per agent across its
//! sessions, over `service::chat`. The list of agents is a left rail on wide screens and a
//! switcher sheet on phones; a conversation is bubbles (the human's on the right), a sticky
//! header naming the agent and a sticky input bar. Live through the existing `/ui/live`
//! stream: `inbox` (a message) appends new bubbles, `chat` (a wake) and a slow poll
//! refresh the agent's state.

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use time::OffsetDateTime;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::task_page::Stamp;
use super::views::{Labels, ProjectLabel, UiError, UiResult, ago, html};
use crate::domain::{AgentId, MessageId, short_id};
use crate::http::AppState;
use crate::service::chat::{
    ChatChannel, ChatError, ChatMessage, ChatPeer, Direction, Page, WebChannel,
};

fn chat_error(e: ChatError) -> UiError {
    match e {
        ChatError::NoAgent => UiError::NotFound("No such agent."),
        ChatError::Message(e) => super::actions::message_error(e),
        ChatError::Store(e) => e.into(),
    }
}

fn parse_agent(raw: &str) -> UiResult<AgentId> {
    raw.trim()
        .parse()
        .map_err(|_| UiError::NotFound("No such agent."))
}

fn parse_message(raw: Option<&str>) -> UiResult<Option<MessageId>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s
            .parse()
            .map(Some)
            .map_err(|_| UiError::Invalid("Bad message cursor.".into())),
        None => Ok(None),
    }
}

/// Who the human talks to, as the header and the rail name it.
pub struct PeerView {
    pub id: String,
    /// `project · host · harness`.
    pub name: String,
    pub project: Option<ProjectLabel>,
    pub state: &'static str,
    pub aspect: &'static str,
    pub working: bool,
    /// A message sent now waits for the agent's next step.
    pub queues: bool,
    pub task: Option<(String, String, String)>,
    pub seen: Option<String>,
}

/// One row of the rail.
pub struct RowView {
    pub peer: PeerView,
    pub last: Option<String>,
    pub last_ago: Option<String>,
    pub unread: u32,
    pub current: bool,
}

/// One item of the log: a day separator or a bubble.
pub enum Item {
    Day { key: String, text: String },
    Bubble(Box<BubbleView>),
}

pub struct BubbleView {
    pub id: String,
    pub mine: bool,
    /// Who wrote it, as the frame names it.
    pub from: String,
    pub subject: Option<String>,
    pub html: String,
    pub at: Stamp,
    /// `(id, short id, title)` of the task it is about.
    pub task: Option<(String, String, String)>,
    /// A thread post answering the human's message `answers`.
    pub answers: Option<String>,
    pub options: Vec<String>,
    /// The agent's question was settled without the human's reply: its note, cut short.
    pub settled: Option<String>,
    /// The human's message, in words: sent, delivered, read, or queued.
    pub receipt: Option<&'static str>,
    /// A live update re-renders this bubble already shown in place (out of band).
    pub oob: bool,
}

fn peer_view(labels: &Labels<'_>, now: OffsetDateTime, p: &ChatPeer) -> PeerView {
    let project = p.agent.project_id.map(|id| labels.project(id));
    let mut parts: Vec<String> = Vec::new();
    if let Some(pr) = &project {
        parts.push(match crate::domain::project_org(&pr.key) {
            Some(org) => crate::domain::label_name(org, &pr.name).to_string(),
            None => pr.name.clone(),
        });
    }
    parts.push(p.agent.host.clone());
    parts.push(p.agent.harness.clone());
    PeerView {
        id: p.agent.id.to_string(),
        name: parts.join(" · "),
        project,
        state: p.state.label(),
        aspect: p.state.aspect(),
        working: p.state == crate::service::chat::AgentState::Working,
        queues: p.state.queues(),
        task: p
            .task
            .as_ref()
            .map(|(id, title)| (id.to_string(), short_id(*id), title.clone())),
        seen: p.last_seen.map(|at| ago(now, at)),
    }
}

/// The human's message's receipt in words; a message not fetched yet from a busy or offline
/// agent is queued.
fn receipt_text(r: crate::service::chat::Receipt, queues: bool) -> &'static str {
    match r {
        crate::service::chat::Receipt::Sent if queues => "queued, delivered at its next step",
        r => r.as_str(),
    }
}

fn day(at: OffsetDateTime) -> (String, String) {
    let utc = at.to_offset(time::UtcOffset::UTC);
    (
        format!("{}", utc.date()),
        format!(
            "{} {} {} {}",
            utc.weekday(),
            utc.day(),
            utc.month(),
            utc.year()
        ),
    )
}

/// The log's items for `messages` (oldest first), with a day separator before each day's
/// first message (`static/chat.js` drops a repeat where two pages meet).
async fn items(
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
    peer: &PeerView,
    messages: &[ChatMessage],
) -> UiResult<Vec<Item>> {
    let mut out = Vec::with_capacity(messages.len() + 4);
    let mut last_day = String::new();
    for (i, m) in messages.iter().enumerate() {
        let (key, text) = day(m.at);
        if key != last_day {
            out.push(Item::Day {
                key: key.clone(),
                text,
            });
            last_day = key;
        }
        let task = match m.task {
            Some(t) => labels
                .task_title(t)
                .await?
                .map(|title| (t.to_string(), short_id(t), title)),
            None => None,
        };
        let mine = m.direction == Direction::ToAgent;
        // Quick replies stay until the human writes after the question.
        let answered = messages[i + 1..]
            .iter()
            .any(|n| n.direction == Direction::ToAgent);
        out.push(Item::Bubble(Box::new(BubbleView {
            id: m.id.to_string(),
            mine,
            from: if mine {
                "you".into()
            } else {
                peer.name.clone()
            },
            subject: m.subject.clone(),
            html: super::markdown::render(&m.text, None),
            at: Stamp::new(now, m.at),
            task,
            answers: m.answers.map(|a| a.to_string()),
            options: if answered || m.settled.is_some() {
                Vec::new()
            } else {
                m.options.clone()
            },
            settled: m.settled.as_deref().map(|n| {
                let mut cut: String = n.chars().take(200).collect();
                if cut.len() < n.len() {
                    cut.push('…');
                }
                cut
            }),
            receipt: m.receipt.map(|r| receipt_text(r, peer.queues)),
            oob: false,
        })));
    }
    Ok(out)
}

async fn rows(
    state: &AppState,
    labels: &mut Labels<'_>,
    current: Option<AgentId>,
) -> UiResult<Vec<RowView>> {
    let now = state.clock.now();
    let list = state.chat().list().await.map_err(chat_error)?;
    Ok(list
        .iter()
        .map(|s| RowView {
            current: current == Some(s.peer.agent.id),
            peer: peer_view(labels, now, &s.peer),
            last: s.last.as_ref().map(|m| {
                let flat: String = super::markdown::plain(&m.text).chars().take(90).collect();
                match m.direction {
                    Direction::ToAgent => format!("You: {flat}"),
                    Direction::FromAgent => flat,
                }
            }),
            last_ago: s.last.as_ref().map(|m| ago(now, m.at)),
            unread: s.unread,
        })
        .collect())
}

/// The rail (or the phone's switcher list): agents, recent first.
#[derive(Template)]
#[template(path = "_chat_rail.html")]
pub struct Rail {
    rows: Vec<RowView>,
    /// The agent open, whose page the rail re-fetches for.
    current: String,
}

impl askama::filters::HtmlSafe for Rail {}

#[derive(Template)]
#[template(path = "chat.html")]
struct ChatPage {
    shell: Shell,
    rail: Rail,
    peer: Option<PeerView>,
    items: Vec<Item>,
    older: Option<String>,
    /// The newest message shown: the live poll's cursor.
    last: String,
}

/// The header naming the agent (re-fetched live).
#[derive(Template)]
#[template(path = "_chat_head.html")]
struct Head {
    peer: PeerView,
}

/// Older messages, or the newest ones after a cursor (live).
#[derive(Template)]
#[template(path = "_chat_items.html")]
struct Items {
    peer: PeerView,
    items: Vec<Item>,
    older: Option<String>,
    /// For a live update: the poll element again with the new cursor (out of band).
    poll: Option<String>,
    /// For a live update: the receipts of your messages already shown, `(id, words)`.
    receipts: Vec<(String, &'static str)>,
    token: String,
}

/// `GET /ui/chat`: the list of agents (the React page unless `?classic=1`).
pub async fn chat_list(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> UiResult<Response> {
    if let Some(react) = super::react::page(
        &state,
        &session,
        &headers,
        "/ui/chat",
        raw.as_deref(),
        "Chat",
    )
    .await
    {
        return react;
    }
    let mut labels = Labels::load(&*state.store).await?;
    let rows = rows(&state, &mut labels, None).await?;
    html(&ChatPage {
        shell: Shell::load(&state, &session, Nav::Chat).await?,
        rail: Rail {
            rows,
            current: String::new(),
        },
        peer: None,
        items: Vec::new(),
        older: None,
        last: String::new(),
    })
}

/// `GET /ui/chat/rail?current=`: the rail alone, for its live refresh.
pub async fn rail(State(state): State<AppState>, Query(q): Query<RailQuery>) -> UiResult<Response> {
    let current = q
        .current
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_agent)
        .transpose()?;
    let mut labels = Labels::load(&*state.store).await?;
    html(&Rail {
        rows: rows(&state, &mut labels, current).await?,
        current: current.map(|c| c.to_string()).unwrap_or_default(),
    })
}

#[derive(Deserialize)]
pub struct RailQuery {
    #[serde(default)]
    current: Option<String>,
}

/// `GET /ui/chat/{agent}`: the conversation; marks the agent's messages read (the React
/// page unless `?classic=1`, which marks them read itself).
pub async fn chat_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    Path(agent): Path<String>,
) -> UiResult<Response> {
    let agent = parse_agent(&agent)?;
    let path = format!("/ui/chat/{agent}");
    if let Some(react) =
        super::react::page(&state, &session, &headers, &path, raw.as_deref(), "Chat").await
    {
        return react;
    }
    let chat = state.chat();
    let peer = chat
        .peer(agent)
        .await
        .map_err(chat_error)?
        .ok_or(UiError::NotFound("No such agent."))?;
    if chat.mark_read(agent).await.map_err(chat_error)? > 0 {
        state.ui.pulse.invalidate();
    }
    let now = state.clock.now();
    let mut labels = Labels::load(&*state.store).await?;
    let peer = peer_view(&labels, now, &peer);
    let conv = chat
        .conversation(agent, Page::Latest)
        .await
        .map_err(chat_error)?;
    let last = conv
        .messages
        .last()
        .map(|m| m.id.to_string())
        .unwrap_or_default();
    let items = items(&mut labels, now, &peer, &conv.messages).await?;
    let rows = rows(&state, &mut labels, Some(agent)).await?;
    html(&ChatPage {
        shell: Shell::load(&state, &session, Nav::Chat).await?,
        rail: Rail {
            rows,
            current: agent.to_string(),
        },
        older: conv.older.map(|o| o.to_string()),
        peer: Some(peer),
        items,
        last,
    })
}

/// `GET /ui/chat/{agent}/head`: the header, for its live refresh.
pub async fn head(State(state): State<AppState>, Path(agent): Path<String>) -> UiResult<Response> {
    let agent = parse_agent(&agent)?;
    let peer = state
        .chat()
        .peer(agent)
        .await
        .map_err(chat_error)?
        .ok_or(UiError::NotFound("No such agent."))?;
    let labels = Labels::load(&*state.store).await?;
    html(&Head {
        peer: peer_view(&labels, state.clock.now(), &peer),
    })
}

#[derive(Deserialize)]
pub struct ItemsQuery {
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    after: Option<String>,
}

/// `GET /ui/chat/{agent}/messages?before=` (older messages, with the next "Older
/// messages" link) or `?after=` (what came since, with the poll's new cursor out of band;
/// marks it read).
pub async fn messages(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(agent): Path<String>,
    Query(q): Query<ItemsQuery>,
) -> UiResult<Response> {
    let agent = parse_agent(&agent)?;
    let before = parse_message(q.before.as_deref())?;
    let after = parse_message(q.after.as_deref())?;
    let chat = state.chat();
    let peer = chat
        .peer(agent)
        .await
        .map_err(chat_error)?
        .ok_or(UiError::NotFound("No such agent."))?;
    let page = match (before, after) {
        (Some(b), _) => Page::Before(b),
        (None, Some(a)) => Page::After(a),
        (None, None) => Page::Latest,
    };
    if !matches!(page, Page::Before(_)) && chat.mark_read(agent).await.map_err(chat_error)? > 0 {
        state.ui.pulse.invalidate();
    }
    // A live update reads the newest page: what came after the cursor is appended, and the
    // receipts of your messages already shown are swapped in place.
    let mut conv = chat
        .conversation(
            agent,
            if matches!(page, Page::Before(_)) {
                page
            } else {
                Page::Latest
            },
        )
        .await
        .map_err(chat_error)?;
    // An older page the human loaded is read too, so more than a page of unread clears.
    if matches!(page, Page::Before(_))
        && chat.mark_seen(&conv.messages).await.map_err(chat_error)? > 0
    {
        state.ui.pulse.invalidate();
    }
    let now = state.clock.now();
    let mut labels = Labels::load(&*state.store).await?;
    let peer = peer_view(&labels, now, &peer);
    let mut receipts = Vec::new();
    let mut refreshed = Vec::new();
    if let Some(cursor) = after
        && let Some(at) = conv.messages.iter().position(|m| m.id == cursor)
    {
        receipts = conv.messages[..=at]
            .iter()
            .filter_map(|m| {
                m.receipt
                    .map(|r| (m.id.to_string(), receipt_text(r, peer.queues)))
            })
            .collect();
        // Settled questions already shown lose their quick replies and show the note.
        // shortcut: re-sends every settled bubble of the page on each poll; track what the
        // page has seen if that ever shows up in the chat timings.
        let settled: Vec<_> = conv.messages[..=at]
            .iter()
            .filter(|m| m.settled.is_some())
            .cloned()
            .collect();
        for item in items(&mut labels, now, &peer, &settled).await? {
            if let Item::Bubble(mut b) = item {
                b.oob = true;
                refreshed.push(Item::Bubble(b));
            }
        }
        conv.messages.drain(..=at);
        conv.older = None;
    }
    let mut items = items(&mut labels, now, &peer, &conv.messages).await?;
    items.splice(0..0, refreshed);
    let poll = match page {
        Page::Before(_) => None,
        _ => Some(
            conv.messages
                .last()
                .map(|m| m.id.to_string())
                .or_else(|| after.map(|a| a.to_string()))
                .unwrap_or_default(),
        ),
    };
    html(&Items {
        peer,
        items,
        older: conv.older.map(|o| o.to_string()),
        poll,
        receipts,
        token: session.csrf.clone(),
    })
}

#[derive(Deserialize)]
pub struct SendForm {
    #[serde(default)]
    body: String,
    /// A quick reply's text.
    #[serde(default)]
    option: String,
    /// The agent's message a quick reply answers.
    #[serde(default)]
    reply_to: String,
}

/// `POST /ui/chat/{agent}`: sends the human's message to the agent (an idle session is
/// woken, a busy one reads it at its next step). With htmx the page appends it from the
/// live poll (`chat-sent`); without, back to the conversation.
pub async fn send(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Form(form): Form<SendForm>,
) -> UiResult<Response> {
    let agent = parse_agent(&agent)?;
    let reply_to = parse_message(Some(&form.reply_to))?;
    let body = match (form.option.trim(), form.body.trim().is_empty()) {
        ("", _) => form.body,
        (option, true) => option.to_string(),
        (option, false) => format!("{option}\n\n{}", form.body),
    };
    if body.trim().is_empty() {
        return Err(UiError::Invalid("Write a message first.".into()));
    }
    let chat = state.chat();
    let sent = match reply_to {
        // A quick reply answers (and archives) the agent's question.
        Some(_) => chat.send(agent, &body, reply_to).await,
        None => WebChannel.on_inbound(&chat, agent, "owner", &body).await,
    }
    .map_err(chat_error)?;
    if super::transport::is_item_request(&headers) {
        let mut res = StatusCode::NO_CONTENT.into_response();
        res.headers_mut()
            .insert("hx-trigger", HeaderValue::from_static("chat-sent"));
        return Ok(res);
    }
    Ok(Redirect::to(&format!("/ui/chat/{agent}#msg-{}", sent.id)).into_response())
}
