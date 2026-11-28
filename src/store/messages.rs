//! Message, inbox and receipt types shared by both backends.

use crate::domain::{Address, AgentId, Importance, MessageId, ProjectId, SessionId, TaskId};

use super::{StoreError, StoreResult};

/// How far a message has got, from its recipient rows (spec §9 receipts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageReceipt {
    pub id: MessageId,
    /// Recipient rows so far (project and task messages get theirs when read).
    pub recipients: u32,
    pub delivered: u32,
    pub read: u32,
    /// Some message has `reply_to` = this one.
    pub replied: bool,
}

impl MessageReceipt {
    /// The furthest stage reached: `sent`, `delivered`, `read` or `replied`.
    pub fn state(&self) -> &'static str {
        if self.replied {
            "replied"
        } else if self.read > 0 {
            "read"
        } else if self.delivered > 0 {
            "delivered"
        } else {
            "sent"
        }
    }
}

/// Whose inbox an operation works on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recipient {
    /// Sees its agent's rows (agent-, project- and task-addressed mail) and its session's.
    Agent {
        agent: AgentId,
        session: SessionId,
    },
    Human,
}

impl Recipient {
    /// `(agent, session)` bind values; both `None` for the human.
    pub fn ids(&self) -> (Option<AgentId>, Option<SessionId>) {
        match *self {
            Recipient::Agent { agent, session } => (Some(agent), Some(session)),
            Recipient::Human => (None, None),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct InboxFilter {
    /// Only messages whose `project_id` is this.
    pub project: Option<ProjectId>,
    pub task: Option<TaskId>,
    /// Only messages of exactly this importance.
    pub importance: Option<Importance>,
    /// Only messages of at least this importance (applied before `limit`, so mail that
    /// matters is never hidden behind a page of ordinary mail).
    pub min_importance: Option<Importance>,
    /// `None`: no limit.
    pub limit: Option<u32>,
}

/// The `messages.options` column for a message's quick replies: a JSON array, or NULL when
/// there are none.
pub fn options_to(options: &[String]) -> Option<String> {
    if options.is_empty() {
        return None;
    }
    Some(serde_json::to_string(options).expect("strings serialize"))
}

/// Reads `messages.options` back (NULL is no options).
pub fn options_from(column: Option<String>) -> StoreResult<Vec<String>> {
    match column {
        None => Ok(Vec::new()),
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| StoreError::Corrupt(format!("message options: {e}"))),
    }
}

/// The recipient row a message gets at send time, if any: `(agent, session)`.
pub fn send_time_recipient(to: &Address) -> Option<(Option<AgentId>, Option<SessionId>)> {
    match *to {
        Address::Agent(a) => Some((Some(a), None)),
        Address::Session(s) => Some((None, Some(s))),
        Address::Human => Some((None, None)),
        Address::Project(_) | Address::Task(_) => None,
    }
}
