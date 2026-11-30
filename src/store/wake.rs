//! Wake-up request admission and the wake log query.

use time::OffsetDateTime;

use crate::domain::{AgentId, SessionId, Task, TaskId, WakeKind, WakeOutcome, WakeTrigger};

/// The admission limits [`Store::insert_request`] applies.
#[derive(Debug, Clone, Copy)]
pub struct RequestAdmission {
    /// A request with the same dedupe key created at or after this is returned instead.
    pub dedupe_since: OffsetDateTime,
    /// The start of the creator's rate window.
    pub rate_since: OffsetDateTime,
    /// Requests the creator may make per rate window.
    pub per_hour: u32,
    /// `requested` tasks a project may hold.
    pub pending_cap: u32,
}

/// What [`Store::insert_request`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestInsert {
    /// The request was written.
    Inserted,
    /// A request with the same dedupe key exists; nothing was written.
    Existing(Box<Task>),
    /// The creator is at its hourly rate; `oldest` is its oldest request in the window.
    TooMany { oldest: OffsetDateTime },
    /// The project holds `pending_cap` requests waiting for approval.
    ProjectFull,
    /// The parent is `planning`; nothing was written.
    ParentPlanning,
}

/// Which wake-log rows `Store::count_wake_attempts` counts: `kind` and `outcome` always, and
/// every set field, from `since` (inclusive) on.
#[derive(Debug, Clone)]
pub struct AttemptQuery {
    pub kind: WakeKind,
    pub outcome: WakeOutcome,
    pub session: Option<SessionId>,
    pub task: Option<TaskId>,
    pub from_agent: Option<AgentId>,
    pub triggers: Option<Vec<WakeTrigger>>,
    pub since: OffsetDateTime,
    /// Count prompts, not tasks: skip the `coalesced` rows a deferred wake naming several
    /// tasks logs for every task after its first.
    pub per_prompt: bool,
}
