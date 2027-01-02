//! Durable messages: addressing, per-recipient delivery and ack, task threads, search
//! (spec §9).
//!
//! Delivery rules:
//! - agent-addressed: one recipient row per agent, shown to all its sessions, acked once;
//! - session-addressed: that session only, acked per session;
//! - project-addressed: every agent whose home project it is, resolved when an inbox is read
//!   from a per-agent cursor that starts at the agent's creation;
//! - task-addressed: the task's current owner agent and its creator (agent or human),
//!   resolved when an inbox is read;
//! - human-addressed: the human inbox.
//!
//! Project-, agent- and task-addressed mail is never delivered back to the agent that sent it.

use std::sync::Arc;

use crate::clock::Clock;
use crate::domain::{
    Actor, Address, AgentId, Importance, InboxItem, Message, MessageId, ProjectId, TaskId, TokenId,
    WakeTrigger,
};
use crate::events::{Event, EventBus};
use crate::service::identity::Resolved;
use crate::service::tasks::Caller;
use crate::service::wake::WakeService;
use crate::store::{Recipient, Store, StoreError};

pub use crate::store::InboxFilter;

/// Largest accepted message (and task) body, in bytes.
pub const BODY_LIMIT: usize = 65_536;
/// Longest accepted message subject (and task title), in characters.
pub const SUBJECT_MAX: usize = 200;
/// Fewest and most quick replies a message to the human may offer.
pub const OPTIONS_MIN: usize = 2;
pub const OPTIONS_MAX: usize = 4;
/// Longest quick reply, in characters (after trimming).
pub const OPTION_MAX: usize = 80;

#[derive(Debug, Clone)]
pub struct NewMessage {
    pub to: Address,
    pub subject: Option<String>,
    pub body: String,
    pub importance: Importance,
    pub reply_to: Option<MessageId>,
}

#[derive(Debug, thiserror::Error)]
pub enum MessageError {
    #[error("body exceeds {limit} bytes")]
    BodyTooLarge { limit: usize },
    #[error("{field} is longer than {max} characters")]
    TooLong { field: &'static str, max: usize },
    /// The sender, recipient or replied-to message does not exist.
    #[error("{0} not found")]
    NotFound(&'static str),
    /// A reply to a message for the human goes to its sender or its thread.
    #[error("a reply goes to the message's sender or its task thread")]
    MismatchedReply,
    /// Quick replies break a rule (count, length, line break, duplicate).
    #[error("options: {0}")]
    BadOptions(String),
    /// Quick replies are buttons in the human's UI; no other recipient can press them.
    #[error("options are only for messages to the human (to: {{\"human\": true}})")]
    OptionsNeedHuman,
    /// A reply to a work request that is no longer the version the human read, or no
    /// longer pending.
    #[error("this request changed: review it again")]
    RequestChanged,
    /// A task link says which task a question to the human is about; other mail has its
    /// own address.
    #[error(
        "task links a message to the human (to: {{\"human\": true}}) to a task; use to: {{\"task\": …}} for a thread post"
    )]
    TaskNeedsHuman,
    /// `settles` breaks a rule: it answers the caller's own open question to the human.
    #[error("settles: {0}")]
    BadSettle(&'static str),
    /// The question was settled or archived already; nothing was written.
    #[error("that question is already settled or archived")]
    AlreadySettled,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Where a reply to the open message goes.
pub struct ReplyTarget {
    pub to_kind: &'static str,
    pub to: String,
    pub label: String,
    pub subject: String,
}

/// Where the human's reply to `m` goes: its task thread, else its sending agent (with an
/// empty `label` for the caller to fill). `None` for the human's own messages.
pub fn reply_target(m: &Message) -> Option<ReplyTarget> {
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

/// Rejects a subject or title over `SUBJECT_MAX` characters.
/// `Re: <subject>` (not doubled), cut to `SUBJECT_MAX` characters; empty without a subject.
pub fn reply_subject(subject: Option<&str>) -> String {
    match subject.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if s.to_ascii_lowercase().starts_with("re:") => s.to_string(),
        Some(s) => format!("Re: {s}").chars().take(SUBJECT_MAX).collect(),
        None => String::new(),
    }
}

pub fn check_subject(field: &'static str, text: &str) -> Result<(), MessageError> {
    if text.chars().count() > SUBJECT_MAX {
        return Err(MessageError::TooLong {
            field,
            max: SUBJECT_MAX,
        });
    }
    Ok(())
}

/// Quick replies, trimmed: `OPTIONS_MIN..=OPTIONS_MAX` of them, each 1..=`OPTION_MAX`
/// characters on one line, no two the same (ignoring case). None at all is fine.
pub fn check_options(options: &[String]) -> Result<Vec<String>, MessageError> {
    if options.is_empty() {
        return Ok(Vec::new());
    }
    let bad = |why: String| Err(MessageError::BadOptions(why));
    if !(OPTIONS_MIN..=OPTIONS_MAX).contains(&options.len()) {
        return bad(format!(
            "give {OPTIONS_MIN} to {OPTIONS_MAX} answers, not {}",
            options.len()
        ));
    }
    let mut out: Vec<String> = Vec::with_capacity(options.len());
    for raw in options {
        let option = raw.trim();
        if option.is_empty() {
            return bad("an answer is empty".into());
        }
        if option.chars().count() > OPTION_MAX {
            return bad(format!("an answer is longer than {OPTION_MAX} characters"));
        }
        if option.contains(['\n', '\r']) {
            return bad("an answer contains a line break; keep each to one line".into());
        }
        if out
            .iter()
            .any(|o| o.to_lowercase() == option.to_lowercase())
        {
            return bad(format!("{option:?} is offered twice"));
        }
        out.push(option.to_string());
    }
    Ok(out)
}

/// The options a plan offers the human, as quick replies cut to `OPTION_MAX` characters.
/// A line offers one when it starts (after a quote, list marker, heading `#`s or emphasis)
/// with:
/// - a capital letter and a separator: `- **A** — Do all four parts`, `A)`, `(A)`, `A:`;
/// - `Option` or `Path` and a letter or number: `Option A: …`, `### Option B — …`,
///   `Path 1: …` (numbers only count after the keyword; a bare `1.` list is steps);
/// - or a table row whose first cell is such a letter or keyword: `| **A** | Do X | … |`,
///   read with the first non-empty cell after it.
///
/// Each reads as `A — Do all four parts` (or `1 — …`). The last run of consecutive keys
/// from `A` (or `1`) counts (a plan's questions usually come last); fewer than
/// `OPTIONS_MIN` or more than `OPTIONS_MAX` give none, and so does anything
/// `check_options` would refuse.
pub fn plan_options(plan: &str) -> Vec<String> {
    let mut groups: Vec<(bool, Vec<String>)> = Vec::new();
    for line in plan.lines() {
        let Some((key, text)) = option_line(line) else {
            continue;
        };
        let (numbered, index, label) = match key {
            OptionKey::Letter(c) => (false, u32::from(c - b'A'), (c as char).to_string()),
            OptionKey::Number(n) => (true, n.wrapping_sub(1), n.to_string()),
        };
        let option = option_text(&label, &text);
        if index == 0 {
            groups.push((numbered, vec![option]));
        } else if let Some((kind, g)) = groups.last_mut()
            && *kind == numbered
            && usize::try_from(index).is_ok_and(|i| i == g.len())
        {
            g.push(option);
        }
    }
    let Some((_, group)) = groups
        .into_iter()
        .rev()
        .find(|(_, g)| (OPTIONS_MIN..=OPTIONS_MAX).contains(&g.len()))
    else {
        return Vec::new();
    };
    check_options(&group).unwrap_or_default()
}

/// What names an option: `A`…`Z`, or a number after `Option` / `Path`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionKey {
    Letter(u8),
    Number(u32),
}

/// `(key, text)` for a line that offers an option (see `plan_options`).
fn option_line(line: &str) -> Option<(OptionKey, String)> {
    if let Some(row) = table_option(line) {
        return Some(row);
    }
    let s = strip_line_prefix(line);
    if let Some((key, after)) = keyword_key(s) {
        return option_body(after).map(|b| (key, b.to_string()));
    }
    lettered(s).map(|(c, b)| (OptionKey::Letter(c), b.to_string()))
}

/// The line without leading quote markers, list markers and heading `#`s.
fn strip_line_prefix(line: &str) -> &str {
    let mut s = line.trim_start();
    loop {
        let before = s.len();
        for marker in ["> ", "- ", "* ", "+ "] {
            if let Some(rest) = s.strip_prefix(marker) {
                s = rest.trim_start();
            }
        }
        let hashes = s.trim_start_matches('#');
        if hashes.len() < s.len() && hashes.starts_with(' ') {
            s = hashes.trim_start();
        }
        if s.len() == before {
            return s;
        }
    }
}

/// A table row (`| **A** | Do X | … |`) whose first non-empty cell names an option: the key
/// and the first non-empty cell after it. Header and `|---|` rows name none.
fn table_option(line: &str) -> Option<(OptionKey, String)> {
    let row = line.trim();
    let row = row.strip_prefix('|')?;
    let mut cells = row
        .strip_suffix('|')
        .unwrap_or(row)
        .split('|')
        .map(str::trim)
        .filter(|c| !c.is_empty());
    let first = cells.next()?;
    let bare = first.trim_matches(['*', '_', '(', ')', '`']).trim();
    let key = if let [c] = bare.as_bytes()
        && c.is_ascii_uppercase()
    {
        OptionKey::Letter(*c)
    } else {
        let (key, rest) = keyword_key(bare)?;
        if !rest
            .trim_matches(['*', '_', ')', ':', '.'])
            .trim()
            .is_empty()
        {
            return None;
        }
        key
    };
    let text = cells.next()?;
    Some((key, text.to_string()))
}

/// `Option A` / `Path 1` (any case, emphasis allowed before it) at the start of `s`: the key
/// and what follows it. The key stands alone: `Option Alpha` does not count.
fn keyword_key(s: &str) -> Option<(OptionKey, &str)> {
    let s = s.trim_start_matches(['*', '_']);
    let rest = ["option ", "path "].iter().find_map(|k| {
        s.get(..k.len())
            .filter(|head| head.eq_ignore_ascii_case(k))
            .map(|_| s[k.len()..].trim_start())
    })?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let (key, after) = if digits > 0 {
        let n: u32 = rest[..digits].parse().ok()?;
        (OptionKey::Number(n), &rest[digits..])
    } else {
        let c = *rest.as_bytes().first()?;
        if !c.is_ascii_uppercase() {
            return None;
        }
        (OptionKey::Letter(c), &rest[1..])
    };
    if after.starts_with(char::is_alphanumeric) {
        return None;
    }
    Some((key, after))
}

/// `(letter, rest)` for a line (its prefix already stripped) that starts with a single
/// capital letter and a separator: `A)`, `A.`, `A:`, `A —`, `A -`, `**A**`, `(A)`.
fn lettered(s: &str) -> Option<(u8, &str)> {
    let s = s.trim_start_matches(['*', '_', '(']);
    let c = *s.as_bytes().first()?;
    if !c.is_ascii_uppercase() {
        return None;
    }
    // The letter stands alone: emphasis or a closing parenthesis right after it, or a
    // separator. "A plan", "Approve" and "A.B" do not count.
    option_body(&s[1..]).map(|b| (c, b))
}

/// The option text after its key: emphasis or a closing parenthesis, then a separator
/// (`.`, `:`, `—`, `–`, `- `), or whitespace after a closing mark. `None` when the key does
/// not stand alone or nothing follows.
fn option_body(after: &str) -> Option<&str> {
    let rest = after.trim_start_matches(['*', '_', ')']);
    let closed = rest.len() < after.len();
    let sep = rest.trim_start();
    let body = if let Some(b) = sep.strip_prefix(['.', ':', '—', '–']) {
        if b.starts_with(char::is_alphanumeric) {
            return None;
        }
        b
    } else if let Some(b) = sep.strip_prefix("- ") {
        b
    } else if closed && rest.starts_with(char::is_whitespace) {
        sep
    } else {
        return None;
    };
    let body = body.trim_start_matches(['*', '_']).trim();
    if body.is_empty() {
        return None;
    }
    Some(body)
}

/// `<label> — <text>` with emphasis markers dropped, cut to `OPTION_MAX` characters.
fn option_text(label: &str, text: &str) -> String {
    let text: String = text.replace("**", "").replace("__", "").replace('`', "");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let full = format!("{label} — {text}");
    match full.char_indices().nth(OPTION_MAX - 1) {
        Some((cut, _)) => format!("{}…", &full[..cut]),
        None => full,
    }
}

/// Rejects bodies over `BODY_LIMIT` bytes.
pub fn check_body(body: &str) -> Result<(), MessageError> {
    if body.len() > BODY_LIMIT {
        return Err(MessageError::BodyTooLarge { limit: BODY_LIMIT });
    }
    Ok(())
}

/// The recipient a human picked: `kind` (`project`, `agent` or `task`) and its id.
pub fn address(kind: &str, id: &str) -> Result<Address, crate::service::task_page::ActionError> {
    let bad =
        || crate::service::task_page::ActionError::Invalid("Pick who the message is for.".into());
    let id: uuid::Uuid = id.trim().parse().map_err(|_| bad())?;
    Ok(match kind.trim() {
        "project" => Address::Project(id.into()),
        "agent" => Address::Agent(id.into()),
        "task" => Address::Task(id.into()),
        _ => return Err(bad()),
    })
}

/// How `send_inner` writes a message.
#[derive(Debug, Clone, Copy)]
enum Insert {
    Plain,
    /// The human's reply to their mail: the original is archived in the same transaction.
    HumanReply,
    /// The human's reply in a work request's thread, only while it is pending at this
    /// version.
    RequestAt(i64),
    /// An agent's answer to its own question: the original is archived with the answer as
    /// its settlement note, once.
    Settle,
}

pub struct MessageService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    events: Option<EventBus>,
    /// Wakes owners and agents after human posts and replies and peer task posts; `None`
    /// wakes nobody.
    wake: Option<Arc<WakeService>>,
}

impl MessageService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self {
            store,
            clock,
            events: None,
            wake: None,
        }
    }

    /// Wakes sessions through `wake` after the sends that call for it (spec "Trigger
    /// rules").
    pub fn with_wake(mut self, wake: Arc<WakeService>) -> Self {
        self.wake = Some(wake);
        self
    }

    /// Publishes `MessageCreated` on `bus` after every send.
    pub fn with_events(mut self, bus: EventBus) -> Self {
        self.events = Some(bus);
        self
    }

    pub async fn send(&self, caller: &Actor, new: NewMessage) -> Result<Message, MessageError> {
        self.send_inner(caller, new, Vec::new(), None, Insert::Plain)
            .await
    }

    /// `send`, offering the human quick replies (`check_options`). Only a message to the
    /// human may carry them; an empty list is a plain `send`.
    pub async fn send_with_options(
        &self,
        caller: &Actor,
        new: NewMessage,
        options: &[String],
    ) -> Result<Message, MessageError> {
        let options = check_options(options)?;
        if !options.is_empty() && new.to != Address::Human {
            return Err(MessageError::OptionsNeedHuman);
        }
        self.send_inner(caller, new, options, None, Insert::Plain)
            .await
    }

    /// An agent's `send_message`: `send_with_options`, plus an optional `task` link for a
    /// message to the human, and `settles` to answer the agent's own earlier question
    /// (`new.reply_to`) and archive it in the same transaction. A settling reply goes to the
    /// human, has a body and no options, and targets an open quick-reply question (kind
    /// `message`, to the human) that this agent wrote; it inherits the question's task.
    pub async fn send_from_agent(
        &self,
        caller: &Actor,
        new: NewMessage,
        options: &[String],
        task: Option<TaskId>,
        settles: bool,
    ) -> Result<Message, MessageError> {
        let options = check_options(options)?;
        if !options.is_empty() && new.to != Address::Human {
            return Err(MessageError::OptionsNeedHuman);
        }
        if task.is_some() && new.to != Address::Human {
            return Err(MessageError::TaskNeedsHuman);
        }
        if let Some(t) = task
            && self.store.get_task(t).await?.is_none()
        {
            return Err(MessageError::NotFound("task"));
        }
        if !settles {
            return self
                .send_inner(caller, new, options, task, Insert::Plain)
                .await;
        }
        if new.to != Address::Human {
            return Err(MessageError::BadSettle(
                "a settling answer goes to the human",
            ));
        }
        if !options.is_empty() {
            return Err(MessageError::BadSettle("a settling answer has no options"));
        }
        if new.body.trim().is_empty() {
            return Err(MessageError::BadSettle("a settling answer needs a body"));
        }
        let Some(id) = new.reply_to else {
            return Err(MessageError::BadSettle("name the question in reply_to"));
        };
        let original = self
            .store
            .get_message(id)
            .await?
            .ok_or(MessageError::NotFound("message"))?;
        let own =
            matches!((original.from, *caller), (Actor::Agent(a, _), Actor::Agent(b, _)) if a == b);
        if !own {
            return Err(MessageError::BadSettle(
                "only your own question can be settled",
            ));
        }
        if original.to != Address::Human
            || original.kind != crate::domain::MessageKind::Message
            || original.options.is_empty()
        {
            return Err(MessageError::BadSettle(
                "reply_to is not a question to the human with quick replies",
            ));
        }
        if task.is_some_and(|t| original.task_id != Some(t)) {
            return Err(MessageError::BadSettle(
                "task differs from the question's task",
            ));
        }
        let message = self
            .send_inner(caller, new, Vec::new(), original.task_id, Insert::Settle)
            .await?;
        self.archived(vec![id]).await;
        Ok(message)
    }

    /// Posts `note` (when not blank) into task `id`'s thread as the human: what "Complete
    /// anyway" records before a delivering task is marked done.
    pub async fn post_human_note(&self, id: TaskId, note: &str) -> Result<(), MessageError> {
        if note.trim().is_empty() {
            return Ok(());
        }
        self.send(
            &Actor::Human,
            NewMessage {
                to: Address::Task(id),
                subject: Some("Completed without a merged PR".into()),
                body: note.to_string(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await?;
        Ok(())
    }

    /// The human sends a message. When it replies to a message addressed to the human, it
    /// must go to that message's sending agent or its task thread, and the human's copy of
    /// the original is archived in the same transaction (answered mail stops waiting).
    ///
    /// A reply's subject is always derived here from the original's (`Re: <subject>`); any
    /// subject the caller supplied is ignored, so a posted form field cannot set it.
    pub async fn send_as_human(&self, mut new: NewMessage) -> Result<Message, MessageError> {
        let answers_human = match new.reply_to {
            Some(id) => {
                let original = self
                    .store
                    .get_message(id)
                    .await?
                    .ok_or(MessageError::NotFound("message"))?;
                new.subject =
                    Some(reply_subject(original.subject.as_deref())).filter(|s| !s.is_empty());
                if original.to == Address::Human {
                    let to_sender = matches!(
                        (original.from, new.to),
                        (Actor::Agent(a, _), Address::Agent(b)) if a == b
                    );
                    let to_thread = original.task_id.is_some_and(|t| new.to == Address::Task(t));
                    if !to_sender && !to_thread {
                        return Err(MessageError::MismatchedReply);
                    }
                    true
                } else {
                    false
                }
            }
            None => false,
        };
        let insert = if answers_human {
            Insert::HumanReply
        } else {
            Insert::Plain
        };
        let message = self
            .send_inner(&Actor::Human, new, Vec::new(), None, insert)
            .await?;
        if answers_human {
            self.archived(message.reply_to.into_iter().collect()).await;
        }
        Ok(message)
    }

    async fn archived(&self, ids: Vec<MessageId>) {
        if let Some(bus) = &self.events
            && !ids.is_empty()
        {
            bus.emit(Event::HumanArchived { archived: ids }).await;
        }
    }

    async fn send_inner(
        &self,
        caller: &Actor,
        new: NewMessage,
        options: Vec<String>,
        task: Option<TaskId>,
        insert: Insert,
    ) -> Result<Message, MessageError> {
        check_body(&new.body)?;
        if let Some(subject) = &new.subject {
            check_subject("subject", subject)?;
        }
        let (sender_project, token) = self.sender(caller).await?;
        if let Some(reply_to) = new.reply_to
            && self.store.get_message(reply_to).await?.is_none()
        {
            return Err(MessageError::NotFound("message"));
        }
        let (to, project_id, placed_task) = self.place(&new.to, sender_project).await?;
        let task_id = placed_task.or(task);
        let message = Message {
            id: MessageId::new(),
            project_id,
            from: *caller,
            to,
            subject: new.subject,
            body: new.body,
            importance: new.importance,
            task_id,
            reply_to: new.reply_to,
            created_at: self.clock.now(),
            kind: crate::domain::MessageKind::Message,
            options,
        };
        // Publish and return the message as stored: an adoption that committed after `place`
        // resolved the recipient has the store redirect it to the survivor.
        let message = match insert {
            Insert::HumanReply => {
                self.store
                    .insert_human_reply(&message, self.clock.now())
                    .await?
            }
            Insert::RequestAt(version) => self
                .store
                .insert_request_reply(&message, version)
                .await?
                .ok_or(MessageError::RequestChanged)?,
            Insert::Settle => self
                .store
                .settle_question(&message, token, self.clock.now())
                .await?
                .ok_or(MessageError::AlreadySettled)?,
            Insert::Plain => self.store.insert_message(&message, token).await?,
        };
        if let Some(bus) = &self.events {
            bus.emit(Event::MessageCreated {
                id: message.id,
                to: message.to,
                project_id: message.project_id,
            })
            .await;
        }
        self.wake_for(&message).await;
        Ok(message)
    }

    /// After a committed send, wakes whoever the trigger table says it should (spec
    /// "Trigger rules"). Runs after the commit: a failure is logged, never returned.
    async fn wake_for(&self, message: &Message) {
        let Some(wake) = &self.wake else {
            return;
        };
        if let Err(e) = self.wake_with(wake, message).await {
            eprintln!("axl: failed to wake for message {}: {e}", message.id);
        }
    }

    /// - The human posts in a task thread: the owner session (`HumanPost`).
    /// - The human replies, outside a thread, to an agent's message, addressed to that agent
    ///   or the session that wrote it (`HumanReply`); any other message from the human to an
    ///   agent or a session (`DirectMessage`). Mail to an agent wakes one idle session of it;
    ///   mail to a session wakes that session, which alone can read it.
    /// - An agent posts in a task another session holds (another agent's, or another session
    ///   of its own agent): the owner, within the peer guards (`WakeService::peer_post`). The
    ///   holding session's own post wakes nobody.
    /// - An agent's `send_message` to another agent or a session of one: one idle session of
    ///   that agent (or the addressed session), within the peer guards
    ///   (`WakeService::peer_message`).
    ///
    /// In each case a busy recipient gets the wake when its turn ends. Project-wide mail
    /// wakes nobody.
    async fn wake_with(&self, wake: &WakeService, message: &Message) -> Result<(), StoreError> {
        match (message.from, message.to) {
            (Actor::Human, Address::Task(t)) => {
                if let Some(task) = self.store.get_task(t).await? {
                    wake.wake_owner(&task, WakeTrigger::HumanPost, None).await?;
                }
            }
            (Actor::Human, to) => {
                let reply = if let Some(id) = message.reply_to
                    && let Some(original) = self.store.get_message(id).await?
                    && let Actor::Agent(agent, session) = original.from
                    && (to == Address::Agent(agent) || to == Address::Session(session))
                {
                    WakeTrigger::HumanReply
                } else {
                    WakeTrigger::DirectMessage
                };
                // Mail to one session only that session can read: wake it, not a sibling.
                match to {
                    Address::Session(s) => {
                        wake.wake_session(s, reply).await?;
                    }
                    Address::Agent(a) => {
                        wake.wake_agent(a, reply).await?;
                    }
                    Address::Project(_) | Address::Task(_) | Address::Human => {}
                }
            }
            (Actor::Agent(agent, session), Address::Task(t)) => {
                if let Some(task) = self.store.get_task(t).await? {
                    wake.peer_post(&task, agent, session).await?;
                }
            }
            (Actor::Agent(agent, session), to) => {
                let addressed = match to {
                    Address::Session(s) => Some(s),
                    _ => None,
                };
                if let Some(recipient) = self.recipient_agent(to).await? {
                    wake.peer_message(recipient, addressed, agent, session)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// The agent a direct message to `to` reaches: the agent itself, or a session's agent.
    /// `None` for project mail, a thread or the human.
    async fn recipient_agent(&self, to: Address) -> Result<Option<AgentId>, StoreError> {
        Ok(match to {
            Address::Agent(a) => Some(a),
            Address::Session(s) => self.store.get_session(s).await?.map(|s| s.agent_id),
            Address::Project(_) | Address::Task(_) | Address::Human => None,
        })
    }

    /// The caller's unacked messages, oldest first; marks the returned ones delivered.
    /// Unacked messages come back on every call (at-least-once).
    pub async fn inbox(
        &self,
        caller: &Resolved,
        filter: InboxFilter,
    ) -> Result<Vec<InboxItem>, MessageError> {
        Ok(self
            .store
            .inbox(recipient(caller), &filter, self.clock.now())
            .await?)
    }

    /// The wake-up kill switch (the UI's toggle, `POST /v1/operator/wake-pause`; a `GET` on
    /// the same path reads it): pauses or resumes every wake-up, notes it in the human's
    /// inbox, and on resuming places the work that queued up meanwhile (a failed placement is
    /// logged; the ticker retries). Returns whether it changed.
    pub async fn set_wake_paused(&self, pause: bool) -> Result<bool, MessageError> {
        let mut settings = self.store.server_settings().await?;
        if settings.wake_paused == pause {
            return Ok(false);
        }
        settings.wake_paused = pause;
        self.store
            .put_server_settings(&settings, self.clock.now())
            .await?;
        let note = if pause {
            "Wake-ups paused"
        } else {
            "Wake-ups resumed"
        };
        self.human_note(None, note.into()).await?;
        if !pause
            && let Some(wake) = &self.wake
            && let Err(e) = wake.place_queued().await
        {
            eprintln!("axl: failed to place queued work after resuming wake-ups: {e}");
        }
        Ok(true)
    }

    /// Writes a thread-less system note to the human's inbox (and tells the live UI).
    pub async fn human_note(
        &self,
        project: Option<ProjectId>,
        body: String,
    ) -> Result<(), MessageError> {
        let message = Message {
            id: MessageId::new(),
            project_id: project,
            from: Actor::Human,
            to: Address::Human,
            subject: None,
            body,
            importance: Importance::Normal,
            task_id: None,
            reply_to: None,
            created_at: self.clock.now(),
            kind: crate::domain::MessageKind::System,
            options: Vec::new(),
        };
        let message = self.store.insert_message(&message, None).await?;
        if let Some(bus) = &self.events {
            bus.emit(Event::MessageCreated {
                id: message.id,
                to: message.to,
                project_id: message.project_id,
            })
            .await;
        }
        Ok(())
    }

    /// Writes a system note into `task`'s thread (and tells the live UI).
    pub async fn task_note(
        &self,
        task: &crate::domain::Task,
        subject: &str,
        body: String,
    ) -> Result<Message, MessageError> {
        let message = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Task(task.id),
            subject: Some(subject.to_string()),
            body,
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: crate::domain::MessageKind::System,
            options: Vec::new(),
        };
        let message = self.store.insert_message(&message, None).await?;
        if let Some(bus) = &self.events {
            bus.emit(Event::MessageCreated {
                id: message.id,
                to: message.to,
                project_id: message.project_id,
            })
            .await;
        }
        Ok(message)
    }

    /// The human answers the requester of work request `task` in its thread. The request
    /// stays pending; the requester's agent is woken to read the answer (a requested task
    /// has no owner, so the post itself wakes nobody). The reply is saved even when the wake
    /// fails: that is logged, never a failed reply. `NotFound("task")`: no such task;
    /// `RequestChanged`: it is no longer the pending request at `version` the human read.
    pub async fn reply_to_request(
        &self,
        task: TaskId,
        version: i64,
        body: String,
    ) -> Result<Message, MessageError> {
        let found = self
            .store
            .get_task(task)
            .await?
            .ok_or(MessageError::NotFound("task"))?;
        // The version is checked in the insert's transaction (`insert_request_reply`).
        let sent = self
            .send_inner(
                &Actor::Human,
                NewMessage {
                    to: Address::Task(task),
                    subject: None,
                    body,
                    importance: Importance::Normal,
                    reply_to: None,
                },
                Vec::new(),
                None,
                Insert::RequestAt(version),
            )
            .await?;
        if let (Some(requester), Some(wake)) = (found.created_by.ids().0, &self.wake)
            && let Err(e) = wake.wake_agent(requester, WakeTrigger::HumanReply).await
        {
            eprintln!("axl: failed to wake the requester of request {task}: {e}");
        }
        Ok(sent)
    }

    /// The human's unacked messages, oldest first; marks the returned ones delivered.
    pub async fn human_inbox(&self, filter: InboxFilter) -> Result<Vec<InboxItem>, MessageError> {
        Ok(self
            .store
            .inbox(Recipient::Human, &filter, self.clock.now())
            .await?)
    }

    /// Acknowledges messages in the caller's inbox; returns how many were newly acked.
    /// Agent-addressed (and project / task) messages are acked for the whole agent.
    /// The human's acks publish `HumanArchived`, so open pages drop the mail live.
    pub async fn ack(&self, caller: Caller<'_>, ids: &[MessageId]) -> Result<u64, MessageError> {
        let n = self
            .store
            .ack_messages(caller_recipient(caller), ids, self.clock.now())
            .await?;
        if n > 0 && matches!(caller, Caller::Human) {
            self.archived(ids.to_vec()).await;
        }
        Ok(n)
    }

    /// Records that the caller read these messages; returns how many were newly marked.
    pub async fn mark_read(
        &self,
        caller: Caller<'_>,
        ids: &[MessageId],
    ) -> Result<u64, MessageError> {
        Ok(self
            .store
            .mark_read(caller_recipient(caller), ids, self.clock.now())
            .await?)
    }

    /// Unacked items in the session's inbox (what `inbox` with no filter would return), for
    /// `whoami`, heartbeats and hooks. Writes nothing.
    pub async fn unread_count(&self, caller: &Resolved) -> Result<u32, MessageError> {
        let n = self.store.unread_count(recipient(caller), None).await?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// Unacked items in the human inbox (`importance`: only that importance). Writes nothing.
    pub async fn human_unread_count(
        &self,
        importance: Option<Importance>,
    ) -> Result<u32, MessageError> {
        let n = self
            .store
            .unread_count(Recipient::Human, importance)
            .await?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// Messages whose subject or body contain every word of `query`, newest first. Search
    /// covers all history, including messages that predate the caller.
    pub async fn search(
        &self,
        query: &str,
        project: Option<ProjectId>,
        limit: u32,
    ) -> Result<Vec<Message>, MessageError> {
        if query.trim().is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        Ok(self
            .store
            .search_messages(query.trim(), project, limit)
            .await?)
    }

    /// A task's thread, oldest first (starting with the message `task_create` wrote).
    pub async fn thread(&self, task: TaskId) -> Result<Vec<Message>, MessageError> {
        Ok(self.store.task_thread(task).await?)
    }

    // ---------------------------------------------------------------- internals

    /// The sender's home project and token, checking the session belongs to the agent.
    async fn sender(
        &self,
        caller: &Actor,
    ) -> Result<(Option<ProjectId>, Option<TokenId>), MessageError> {
        let Actor::Agent(agent, session) = *caller else {
            return Ok((None, None));
        };
        let session = self
            .store
            .get_session(session)
            .await?
            .filter(|s| s.agent_id == agent)
            .ok_or(MessageError::NotFound("session"))?;
        let agent = self
            .store
            .get_agent(agent)
            .await?
            .ok_or(MessageError::NotFound("agent"))?;
        Ok((agent.project_id, Some(session.token_id)))
    }

    /// The message's canonical address and `(project_id, task_id)`, checking the target
    /// exists. A project or agent id left behind by a project merge is replaced by the id it
    /// redirects to, so the message reaches someone who reads it.
    async fn place(
        &self,
        to: &Address,
        sender_project: Option<ProjectId>,
    ) -> Result<(Address, Option<ProjectId>, Option<TaskId>), MessageError> {
        Ok(match *to {
            Address::Project(p) => {
                let project = self
                    .store
                    .get_project(p)
                    .await?
                    .ok_or(MessageError::NotFound("project"))?;
                (Address::Project(project.id), Some(project.id), None)
            }
            Address::Agent(a) => {
                let agent = self
                    .store
                    .get_agent(a)
                    .await?
                    .ok_or(MessageError::NotFound("agent"))?;
                (Address::Agent(agent.id), agent.project_id, None)
            }
            Address::Session(s) => {
                let session = self
                    .store
                    .get_session(s)
                    .await?
                    .ok_or(MessageError::NotFound("session"))?;
                let agent = self
                    .store
                    .get_agent(session.agent_id)
                    .await?
                    .ok_or(MessageError::NotFound("agent"))?;
                (*to, agent.project_id, None)
            }
            Address::Task(t) => {
                let task = self
                    .store
                    .get_task(t)
                    .await?
                    .ok_or(MessageError::NotFound("task"))?;
                (*to, Some(task.project_id), Some(t))
            }
            Address::Human => (*to, sender_project, None),
        })
    }
}

fn recipient(r: &Resolved) -> Recipient {
    Recipient::Agent {
        agent: r.agent.id,
        session: r.session.id,
    }
}

fn caller_recipient(caller: Caller<'_>) -> Recipient {
    match caller {
        Caller::Agent(r) => recipient(r),
        Caller::Human => Recipient::Human,
    }
}

#[cfg(test)]
mod tests {
    use super::plan_options;

    #[test]
    fn plan_options_reads_lettered_lists() {
        let plan = "# Plan\n\nA plan line that is not an option.\n\n## Questions for you\n\
                    - **A** — Do all four parts, with automatic capture. ← recommended\n\
                    - **B** — Explicit `task_update workspace` only.\n\
                    - **C** — Resume block only.\n";
        assert_eq!(
            plan_options(plan),
            vec![
                "A — Do all four parts, with automatic capture. ← recommended",
                "B — Explicit task_update workspace only.",
                "C — Resume block only.",
            ]
        );
        for (text, want) in [
            ("A) yes\nB) no", vec!["A — yes", "B — no"]),
            ("A. one\nB: two", vec!["A — one", "B — two"]),
            ("(A) one\n(B) two", vec!["A — one", "B — two"]),
            ("A - one\nB - two", vec!["A — one", "B — two"]),
        ] {
            assert_eq!(plan_options(text), want, "{text}");
        }
        // Not options: one alone, words that start with a capital, a skipped letter, too many.
        assert!(plan_options("A) only one").is_empty());
        assert!(plan_options("Approve this\nBuild that").is_empty());
        assert!(plan_options("A) one\nC) three").is_empty());
        assert!(plan_options("A) 1\nB) 2\nC) 3\nD) 4\nE) 5").is_empty());
        // The last run wins.
        assert_eq!(
            plan_options("A) x\nB) y\n\nLater:\nA) p\nB) q"),
            vec!["A — p", "B — q"]
        );
        // Long options are cut to 80 characters.
        let long = plan_options(&format!("A) {}\nB) b", "word ".repeat(40)));
        assert_eq!(long[0].chars().count(), 80);
        assert!(long[0].ends_with('…'));
    }

    #[test]
    fn plan_options_reads_table_rows() {
        let plan = "## Paths\n\n\
                    | Option | What | Cost |\n\
                    |---|---|---|\n\
                    | **A** | Ship the parser only | low |\n\
                    | **B** | Parser and UI buttons | medium |\n\
                    | C |  | Everything, docs too | high |\n";
        assert_eq!(
            plan_options(plan),
            vec![
                "A — Ship the parser only",
                "B — Parser and UI buttons",
                "C — Everything, docs too",
            ]
        );
        assert_eq!(
            plan_options("| Option A | Do X |\n| Option B | Do Y |"),
            vec!["A — Do X", "B — Do Y"]
        );
        // A header row and a separator row name no option.
        assert!(plan_options("| A | B |\n|---|---|").is_empty());
        assert!(plan_options("| Step | What |\n|---|---|\n| 1 | x |\n| 2 | y |").is_empty());
    }

    #[test]
    fn plan_options_reads_option_and_path_keywords() {
        for (text, want) in [
            (
                "Option A: Keep it small\nOption B — Go big",
                vec!["A — Keep it small", "B — Go big"],
            ),
            (
                "### Option A: Keep it small\nwhy\n### Option B: Go big\nwhy",
                vec!["A — Keep it small", "B — Go big"],
            ),
            (
                "### A) Keep it small\n### B) Go big\n### C) Stop",
                vec!["A — Keep it small", "B — Go big", "C — Stop"],
            ),
            (
                "- **Option A:** Keep it small\n- **Option B:** Go big",
                vec!["A — Keep it small", "B — Go big"],
            ),
            (
                "Option 1: Keep it small\nOption 2: Go big",
                vec!["1 — Keep it small", "2 — Go big"],
            ),
            (
                "## Path 1: Keep it small\n## Path 2 - Go big",
                vec!["1 — Keep it small", "2 — Go big"],
            ),
        ] {
            assert_eq!(plan_options(text), want, "{text}");
        }
        // Bare numbered lists are steps, never options.
        assert!(plan_options("1. Write the parser\n2. Add the UI\n3. Ship").is_empty());
        assert!(plan_options("1) one\n2) two").is_empty());
        // The keyword needs a separate key: "Option Alpha" and "Optional" do not count.
        assert!(plan_options("Option Alpha: x\nOption Beta: y").is_empty());
        assert!(plan_options("Optional: x\nPaths: y").is_empty());
        // One option alone, or five, give none.
        assert!(plan_options("Option A: only one").is_empty());
        assert!(
            plan_options("Option 1: a\nOption 2: b\nOption 3: c\nOption 4: d\nOption 5: e")
                .is_empty()
        );
        assert!(plan_options("| A | a |\n| B | b |\n| C | c |\n| D | d |\n| E | e |").is_empty());
        // Letters and numbers do not continue each other's runs.
        assert!(plan_options("Option A: x\nOption 2: y").is_empty());
    }
}
