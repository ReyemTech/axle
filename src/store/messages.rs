//! Message, inbox and receipt types shared by both backends.

use crate::domain::{
    Address, AgentId, Importance, Message, MessageId, ProjectId, SessionId, TaskId,
};
use time::OffsetDateTime;

use super::{StoreError, StoreResult};

/// How far behind the newest task message an agent's task-mail watermark
/// (`agents.task_mail_seq`) is set when it reads its inbox: the pending-mail scan reads
/// threads of closed (done or cancelled) tasks only after the watermark, live tasks' threads
/// in full. `seq` is allocated at insert, not at commit, so a post can commit after later
/// ones; the slack keeps it in the scan. Two windows are accepted:
/// 1. a closed-task post is missed if this many later task messages commit before it does;
/// 2. an agent that claims a task that closes before its next inbox read misses the posts
///    from before its claim that are behind its watermark.
///
/// shortcut: a fixed slack, not the oldest in-flight insert; track in-flight seqs (or
/// assign seq at commit) if a post is ever seen missing.
pub const TASK_MAIL_SLACK: i64 = 1000;

/// A free pusher announcement whose eligibility must still hold when it is written.
#[derive(Debug, Clone)]
pub struct PusherNoteRequest {
    pub message: Message,
    pub followup_id: TaskId,
    pub pr_task_id: TaskId,
    pub repo: String,
    pub number: i64,
    pub terminal_tag: String,
    pub now: OffsetDateTime,
}

/// How far a message has got, from its recipient rows (spec §9 receipts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageReceipt {
    pub id: MessageId,
    /// Recipient rows so far (project and task messages get an agent's when it reads them;
    /// the human's row for an agent's post in its task's thread is written at send time).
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

/// One direct message between the human and an agent (`Store::conversation`), with the
/// read state both sides left on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationItem {
    pub message: Message,
    /// The agent the message is to or from.
    pub agent: AgentId,
    /// The agent's message has an open row for the human with no `read_at` (unread chat).
    pub unread: bool,
    /// The human's message: some session of the agent fetched it.
    pub delivered: bool,
    /// The human's message: the agent acked it.
    pub acked: bool,
    /// The agent's question was archived as settled (`settled_note`): by its own answer or
    /// by a newer plan version.
    pub settled: Option<String>,
}

/// A direct chat message and the identity of its agent, with no delivery or session data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectChatMessage {
    pub id: MessageId,
    pub agent_id: AgentId,
    pub project_id: Option<ProjectId>,
    pub host: String,
    pub harness: String,
    pub from_agent: bool,
    pub subject: Option<String>,
    pub body: String,
    pub created_at: OffsetDateTime,
}

/// `Store::human_unread_counts`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HumanUnread {
    /// Unarchived mail from agents (`unread_count` for the human).
    pub open: u64,
    /// Of it, agents' direct mail to the human not read yet.
    pub chat: u64,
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

/// The least importance that makes mail to the human need attention (`human_attention`): by
/// the message's project (a folded project goes by its survivor), `default` for mail with no
/// project or a project not listed. Quick-reply questions qualify whatever their importance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionThresholds {
    pub default: Importance,
    pub projects: Vec<(ProjectId, Importance)>,
}

impl AttentionThresholds {
    /// One threshold for all mail.
    pub fn all(min: Importance) -> Self {
        Self {
            default: min,
            projects: Vec::new(),
        }
    }

    /// `{"*": rank, "<project id>": rank, ...}`, what the stores bind.
    pub(crate) fn to_json(&self) -> String {
        let mut map = serde_json::Map::new();
        map.insert("*".into(), self.default.rank().into());
        for (p, i) in &self.projects {
            map.insert(p.to_string(), i.rank().into());
        }
        serde_json::Value::Object(map).to_string()
    }
}

#[derive(Debug, Clone, Default)]
pub struct InboxFilter {
    /// Only messages whose `project_id` is this.
    pub project: Option<ProjectId>,
    pub task: Option<TaskId>,
    /// Only messages after this inbox-visible message, in delivery order. An unknown cursor
    /// or one outside the recipient's scope/inbox restarts from the beginning.
    pub after: Option<MessageId>,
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
