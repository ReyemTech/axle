//! Chat: the human's conversations with agents, over the messages that already flow
//! (`docs/superpowers/plans/2026-12-19-chat.md`).
//!
//! A conversation is every direct message between the human and one agent, in both
//! directions and across all its sessions (a `/clear` starts a new session, not a new
//! conversation), plus the agent's posts in the threads of tasks it holds that answer the
//! human's message (an agent sometimes answers in its task's thread instead).
//!
//! Every client goes through [`ChatService`]: the web UI first, a messenger adapter (Slack,
//! Telegram) later through [`ChatChannel`]. Messages come out in a neutral shape
//! ([`ChatMessage`]): no HTML, so each channel renders them its own way.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast;

use crate::clock::Clock;
use crate::domain::{
    Actor, Address, Agent, AgentId, Importance, Message, MessageId, MessageKind, Task, TaskId,
    TaskStatus, TurnState,
};
use crate::events::{Event, EventBus};
use crate::service::messages::{MessageError, MessageService, NewMessage};
use crate::service::tasks::Caller;
use crate::store::{ConversationItem, DirectChatMessage, Store, StoreError, TaskFilter};

/// Messages per page of a conversation.
pub const PAGE: u32 = 50;
/// How many of the newest direct messages the chat list groups by agent.
pub const LIST_WINDOW: u32 = 500;
/// How many of a held task's newest thread posts are searched for answers.
const ANSWER_POSTS: u32 = 50;

#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    #[error("agent not found")]
    NoAgent,
    #[error(transparent)]
    Message(#[from] MessageError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Which way a message went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// The human wrote it to the agent.
    ToAgent,
    /// The agent wrote it to the human (or posted it in its task's thread, answering).
    FromAgent,
}

/// How far the human's message got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Receipt {
    Sent,
    /// A session of the agent fetched it.
    Delivered,
    /// The agent acked it.
    Read,
}

impl Receipt {
    pub fn as_str(self) -> &'static str {
        match self {
            Receipt::Sent => "sent",
            Receipt::Delivered => "delivered",
            Receipt::Read => "read",
        }
    }
}

/// One message of a conversation, in a shape every channel can render.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChatMessage {
    pub id: MessageId,
    pub agent: AgentId,
    pub direction: Direction,
    /// Markdown as the author wrote it; agent-written text is peer text.
    pub text: String,
    pub subject: Option<String>,
    /// Quick replies the agent offered (empty for most messages).
    pub options: Vec<String>,
    /// The task the message is about (a thread post's task).
    pub task: Option<TaskId>,
    pub importance: Importance,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// The agent's message is not read by the human yet.
    pub unread: bool,
    /// The human's message: how far it got.
    pub receipt: Option<Receipt>,
    /// A post in a task thread: the human's message it answers.
    pub answers: Option<MessageId>,
    /// The agent's question was settled without the human: why (its own answer, or
    /// "Settled by plan version N").
    pub settled: Option<String>,
}

/// What an agent is doing, in words (never by colour alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// A live session is in a turn.
    Working,
    /// The agent's last message asks the human something.
    WaitingOnYou,
    /// A live session is between turns (or has not said).
    Idle,
    /// No live session: a message waits for its next one.
    Offline,
}

impl AgentState {
    pub fn label(self) -> &'static str {
        match self {
            AgentState::Working => "working",
            AgentState::WaitingOnYou => "waiting on you",
            AgentState::Idle => "idle",
            AgentState::Offline => "offline",
        }
    }

    /// The signal aspect drawn beside the label.
    pub fn aspect(self) -> &'static str {
        match self {
            AgentState::Working => "claimed",
            AgentState::WaitingOnYou => "plan-submitted",
            AgentState::Idle => "live",
            AgentState::Offline => "stale",
        }
    }

    /// A message sent now waits: the agent reads it at its next step, not at once.
    pub fn queues(self) -> bool {
        matches!(self, AgentState::Working | AgentState::Offline)
    }
}

/// Who the human is talking to, and what it is doing.
#[derive(Debug, Clone)]
pub struct ChatPeer {
    pub agent: Agent,
    pub state: AgentState,
    /// The task it holds (its most recently updated one).
    pub task: Option<(TaskId, String)>,
    pub last_seen: Option<OffsetDateTime>,
}

/// One row of the chat list.
#[derive(Debug, Clone)]
pub struct ChatSummary {
    pub peer: ChatPeer,
    pub last: Option<ChatMessage>,
    pub unread: u32,
}

/// A page of a conversation, oldest first.
#[derive(Debug, Clone)]
pub struct Conversation {
    pub messages: Vec<ChatMessage>,
    /// The cursor for the page before this one, when there is one.
    pub older: Option<MessageId>,
}

/// A read-only page of direct messages, newest first.
#[derive(Debug)]
pub struct DirectChatsPage {
    pub messages: Vec<DirectChatMessage>,
    pub next: Option<MessageId>,
}

pub async fn direct_chats(
    store: &dyn Store,
    agent: Option<AgentId>,
    before: Option<MessageId>,
    limit: Option<u32>,
) -> Result<DirectChatsPage, StoreError> {
    let limit = limit.unwrap_or(50).clamp(1, 100);
    let mut messages = store.direct_chats(agent, before, limit + 1).await?;
    let next = if messages.len() > limit as usize {
        messages.truncate(limit as usize);
        messages.last().map(|message| message.id)
    } else {
        None
    };
    Ok(DirectChatsPage { messages, next })
}

/// Which page of a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Latest,
    /// Messages sent before this one.
    Before(MessageId),
    /// The newest messages after this one (a live update).
    After(MessageId),
}

/// Something a chat client may want to show: a conversation changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatEvent {
    /// A message went to or came from this agent (or a thread post that may answer).
    Message { id: MessageId, agent: AgentId },
}

/// A messenger the human chats through. The web UI is the first; an adapter (Slack, a
/// Telegram bot) implements it and maps its own identities to the owner before it sends.
#[async_trait]
pub trait ChatChannel: Send + Sync {
    /// Shows `msg` (either direction) in the channel.
    async fn deliver(&self, msg: &ChatMessage) -> Result<(), ChatError>;
    /// Text that arrived on the channel from `from` (the channel's own user) for `agent`.
    /// The adapter checks `from` is the owner, then sends it with [`ChatService::send`].
    async fn on_inbound(
        &self,
        chat: &ChatService,
        agent: AgentId,
        from: &str,
        text: &str,
    ) -> Result<ChatMessage, ChatError>;
}

/// The web UI as a channel: its pages read conversations themselves and follow the live
/// stream, so `deliver` has nothing to push; inbound text comes from a signed-in session
/// (checked with CSRF), which is the owner.
pub struct WebChannel;

#[async_trait]
impl ChatChannel for WebChannel {
    async fn deliver(&self, _msg: &ChatMessage) -> Result<(), ChatError> {
        Ok(())
    }

    async fn on_inbound(
        &self,
        chat: &ChatService,
        agent: AgentId,
        _from: &str,
        text: &str,
    ) -> Result<ChatMessage, ChatError> {
        chat.send(agent, text, None).await
    }
}

/// The chat events of the event bus: messages to or from an agent's conversation.
pub struct ChatEvents {
    rx: broadcast::Receiver<Event>,
    store: Arc<dyn Store>,
}

impl ChatEvents {
    /// The next chat event; `None` once the bus closes. A lagging reader skips ahead (events
    /// are hints: the conversation is always read again).
    pub async fn next(&mut self) -> Option<ChatEvent> {
        loop {
            let event = match self.rx.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            };
            let Event::MessageCreated { id, to, .. } = event else {
                continue;
            };
            let agent = match to {
                Address::Agent(a) => Some(a),
                Address::Human | Address::Task(_) => match self.store.get_message(id).await {
                    Ok(Some(m)) => match m.from {
                        Actor::Agent(a, _) => Some(a),
                        Actor::Human => None,
                    },
                    _ => None,
                },
                Address::Project(_) | Address::Session(_) => None,
            };
            if let Some(agent) = agent {
                return Some(ChatEvent::Message { id, agent });
            }
        }
    }
}

pub struct ChatService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    messages: Arc<MessageService>,
    bus: EventBus,
    /// A session heard from within this is live.
    presence_stale: Duration,
}

impl ChatService {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        messages: Arc<MessageService>,
        bus: EventBus,
        presence_stale: Duration,
    ) -> Self {
        Self {
            store,
            clock,
            messages,
            bus,
            presence_stale,
        }
    }

    /// Every agent with a live session or a recent conversation, the most recent first.
    pub async fn list(&self) -> Result<Vec<ChatSummary>, ChatError> {
        let items = self.store.conversation(None, None, LIST_WINDOW).await?;
        let mut order: Vec<AgentId> = Vec::new();
        let mut last: HashMap<AgentId, ConversationItem> = HashMap::new();
        let mut unread: HashMap<AgentId, u32> = HashMap::new();
        for item in items {
            if item.unread {
                *unread.entry(item.agent).or_default() += 1;
            }
            if let std::collections::hash_map::Entry::Vacant(e) = last.entry(item.agent) {
                order.push(item.agent);
                e.insert(item);
            }
        }
        let live = self.live_sessions().await?;
        // Live agents with no conversation yet come after, newest heartbeat first.
        let mut quiet: Vec<(OffsetDateTime, AgentId)> = live
            .iter()
            .filter(|(a, _)| !last.contains_key(a))
            .map(|(a, (agent, s))| (s.iter().map(|s| s.1).max().unwrap_or(agent.created_at), *a))
            .collect();
        quiet.sort_by(|a, b| b.cmp(a));
        order.extend(quiet.into_iter().map(|(_, a)| a));

        let held = self.held_tasks(None).await?;
        let mut out = Vec::with_capacity(order.len());
        for agent_id in order {
            let agent = match live.get(&agent_id) {
                Some((agent, _)) => agent.clone(),
                None => match self.store.get_agent(agent_id).await? {
                    Some(a) => a,
                    None => continue,
                },
            };
            let last = last.remove(&agent_id).map(|i| chat_message(&i));
            let peer = self.peer_of(agent, live.get(&agent_id), &held, last.as_ref());
            out.push(ChatSummary {
                peer,
                last,
                unread: unread.get(&agent_id).copied().unwrap_or(0),
            });
        }
        Ok(out)
    }

    /// Who `agent` is and what it is doing; `None` for an unknown agent.
    pub async fn peer(&self, agent: AgentId) -> Result<Option<ChatPeer>, ChatError> {
        let Some(a) = self.store.get_agent(agent).await? else {
            return Ok(None);
        };
        let live = self.live_sessions().await?;
        let held = self.held_tasks(Some(agent)).await?;
        let last = self
            .store
            .conversation(Some(agent), None, 1)
            .await?
            .first()
            .map(chat_message);
        Ok(Some(self.peer_of(
            a,
            live.get(&agent),
            &held,
            last.as_ref(),
        )))
    }

    /// A page of the conversation with `agent`, oldest first.
    pub async fn conversation(
        &self,
        agent: AgentId,
        page: Page,
    ) -> Result<Conversation, ChatError> {
        let before = match page {
            Page::Before(id) => Some(id),
            Page::Latest | Page::After(_) => None,
        };
        let mut items = self
            .store
            .conversation(Some(agent), before, PAGE + 1)
            .await?;
        let older = if items.len() > PAGE as usize {
            items.truncate(PAGE as usize);
            items.last().map(|i| i.message.id)
        } else {
            None
        };
        items.reverse();
        let mut messages: Vec<ChatMessage> = items.iter().map(chat_message).collect();
        let answers = self
            .answers(agent, &messages, matches!(page, Page::Before(_)))
            .await?;
        messages.extend(answers);
        messages.sort_by_key(|m| m.at);
        if let Page::After(cursor) = page {
            // A live update: what came after the newest message shown. A cursor no longer in
            // the newest page (many messages since) gives the whole page.
            if let Some(at) = messages.iter().position(|m| m.id == cursor) {
                messages.drain(..=at);
            }
            return Ok(Conversation {
                messages,
                older: None,
            });
        }
        Ok(Conversation { messages, older })
    }

    /// Sends `text` from the human to `agent` (all its sessions read it; an idle one is
    /// woken, a busy one at its turn's end). `reply_to` answers one of the agent's messages
    /// (a quick reply), which also archives it for the human.
    pub async fn send(
        &self,
        agent: AgentId,
        text: &str,
        reply_to: Option<MessageId>,
    ) -> Result<ChatMessage, ChatError> {
        if self.store.get_agent(agent).await?.is_none() {
            return Err(ChatError::NoAgent);
        }
        let sent = self
            .messages
            .send_as_human(NewMessage {
                to: Address::Agent(agent),
                subject: None,
                body: text.to_string(),
                importance: Importance::Normal,
                reply_to,
            })
            .await?;
        Ok(chat_message(&ConversationItem {
            agent,
            message: sent,
            unread: false,
            delivered: false,
            acked: false,
            settled: None,
        }))
    }

    /// Marks the agent's unread messages in the newest page read; returns how many.
    pub async fn mark_read(&self, agent: AgentId) -> Result<u64, ChatError> {
        let ids: Vec<MessageId> = self
            .store
            .conversation(Some(agent), None, PAGE)
            .await?
            .into_iter()
            .filter(|i| i.unread)
            .map(|i| i.message.id)
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        Ok(self.messages.mark_read(Caller::Human, &ids).await?)
    }

    /// Marks the agent's unread messages among `shown` (a page the human loaded) read;
    /// returns how many.
    pub async fn mark_seen(&self, shown: &[ChatMessage]) -> Result<u64, ChatError> {
        let ids: Vec<MessageId> = shown.iter().filter(|m| m.unread).map(|m| m.id).collect();
        if ids.is_empty() {
            return Ok(0);
        }
        Ok(self.messages.mark_read(Caller::Human, &ids).await?)
    }

    /// Agents' direct messages to the human that are not read yet.
    pub async fn unread(&self) -> Result<u64, ChatError> {
        Ok(self.store.human_unread_counts().await?.chat)
    }

    /// The conversations' events, from now on.
    pub fn subscribe(&self) -> ChatEvents {
        ChatEvents {
            rx: self.bus.subscribe(),
            store: self.store.clone(),
        }
    }

    /// Each agent with a live session: the agent, and each live session's turn and its
    /// last heartbeat.
    #[allow(clippy::type_complexity)]
    async fn live_sessions(
        &self,
    ) -> Result<HashMap<AgentId, (Agent, Vec<(TurnState, OffsetDateTime)>)>, StoreError> {
        let since = self.clock.now() - self.presence_stale;
        let mut out: HashMap<AgentId, (Agent, Vec<(TurnState, OffsetDateTime)>)> = HashMap::new();
        for (agent, s) in self.store.list_live_sessions(since).await? {
            out.entry(agent.id)
                .or_insert_with(|| (agent.clone(), Vec::new()))
                .1
                .push((s.turn_state, s.last_heartbeat_at));
        }
        Ok(out)
    }

    /// Each agent's (or only `owner`'s) most recently updated held task.
    async fn held_tasks(
        &self,
        owner: Option<AgentId>,
    ) -> Result<HashMap<AgentId, Task>, StoreError> {
        let mut held: HashMap<AgentId, Task> = HashMap::new();
        for status in HELD {
            for t in self
                .store
                .list_tasks(&TaskFilter {
                    status: Some(status),
                    owner,
                    ..TaskFilter::default()
                })
                .await?
            {
                let Some(owner) = t.owner_agent_id else {
                    continue;
                };
                if held.get(&owner).is_none_or(|h| h.updated_at < t.updated_at) {
                    held.insert(owner, t);
                }
            }
        }
        Ok(held)
    }

    fn peer_of(
        &self,
        agent: Agent,
        live: Option<&(Agent, Vec<(TurnState, OffsetDateTime)>)>,
        held: &HashMap<AgentId, Task>,
        last: Option<&ChatMessage>,
    ) -> ChatPeer {
        let sessions = live.map_or(&[][..], |(_, s)| s.as_slice());
        let asks =
            last.is_some_and(|m| m.direction == Direction::FromAgent && !m.options.is_empty());
        let state = if sessions.iter().any(|(t, _)| *t == TurnState::Busy) {
            AgentState::Working
        } else if asks {
            AgentState::WaitingOnYou
        } else if sessions.is_empty() {
            AgentState::Offline
        } else {
            AgentState::Idle
        };
        ChatPeer {
            task: held.get(&agent.id).map(|t| (t.id, t.title.clone())),
            last_seen: sessions.iter().map(|(_, at)| *at).max(),
            agent,
            state,
        }
    }

    /// The agent's posts in the threads of tasks it holds that answer the human's messages
    /// in `page`: the first post after each of them, before the conversation goes on.
    // shortcut: only threads of tasks the agent holds now, their newest ANSWER_POSTS posts;
    // an index on messages' sender would let older pages find answers on finished tasks.
    async fn answers(
        &self,
        agent: AgentId,
        page: &[ChatMessage],
        older: bool,
    ) -> Result<Vec<ChatMessage>, StoreError> {
        if !page.iter().any(|m| m.direction == Direction::ToAgent) {
            return Ok(Vec::new());
        }
        let mut posts: Vec<Message> = Vec::new();
        for status in HELD {
            for t in self
                .store
                .list_tasks(&TaskFilter {
                    status: Some(status),
                    owner: Some(agent),
                    ..TaskFilter::default()
                })
                .await?
            {
                posts.extend(
                    self.store
                        .task_thread_page(t.id, None, ANSWER_POSTS)
                        .await?
                        .into_iter()
                        .filter(|m| {
                            matches!(m.from, Actor::Agent(a, _) if a == agent)
                                && matches!(m.to, Address::Task(_))
                                && m.kind == MessageKind::Message
                        }),
                );
            }
        }
        posts.sort_by_key(|m| m.created_at);
        let mut out = Vec::new();
        for (i, m) in page.iter().enumerate() {
            if m.direction != Direction::ToAgent {
                continue;
            }
            let until = page.get(i + 1).map(|n| n.at);
            // An older page's last message is followed by a newer page, which bounds its
            // answer: not known here, so it gets none rather than a post out of place.
            if older && until.is_none() {
                continue;
            }
            if let Some(p) = posts
                .iter()
                .find(|p| p.created_at > m.at && until.is_none_or(|u| p.created_at < u))
            {
                let mut answer = chat_message(&ConversationItem {
                    agent,
                    message: p.clone(),
                    unread: false,
                    delivered: false,
                    acked: false,
                    settled: None,
                });
                answer.answers = Some(m.id);
                out.push(answer);
            }
        }
        Ok(out)
    }
}

/// The statuses in which a task is held by its owner.
const HELD: [TaskStatus; 4] = [
    TaskStatus::Planning,
    TaskStatus::Claimed,
    TaskStatus::Blocked,
    TaskStatus::Review,
];

fn chat_message(i: &ConversationItem) -> ChatMessage {
    let m = &i.message;
    let direction = match m.from {
        Actor::Agent(..) => Direction::FromAgent,
        Actor::Human => Direction::ToAgent,
    };
    ChatMessage {
        id: m.id,
        agent: i.agent,
        direction,
        text: m.body.clone(),
        subject: m.subject.clone().filter(|s| !s.trim().is_empty()),
        options: m.options.clone(),
        task: m.task_id,
        importance: m.importance,
        at: m.created_at,
        unread: i.unread,
        receipt: (direction == Direction::ToAgent).then_some(if i.acked {
            Receipt::Read
        } else if i.delivered {
            Receipt::Delivered
        } else {
            Receipt::Sent
        }),
        answers: None,
        settled: i.settled.clone(),
    }
}
