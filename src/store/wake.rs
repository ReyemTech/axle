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
    /// The parent is in the backlog (or open to be planned only): approving the request
    /// would put open work under it, so nothing was written.
    ParentBacklog,
}

/// How many wake-log rows one statement of `Store::prune_wake_attempts` deletes at most.
pub const WAKE_LOG_PRUNE_BATCH: u32 = 5_000;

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

/// What `Store::wake_caps` counts for each of `sessions`, all from kind `wake` rows: the
/// session caps' `sent` prompts (`coalesced` rows skipped) since `minute_since` and
/// `hour_since`, and with `task`, its `sent` wakes since `gap_since` and its `failed` or
/// `refused` ones since `hour_since`, or `held` ones since `gap_since` (a failure is retried
/// after an hour, a hold after the gap, never given up on), and the `expired` task wakes with
/// no detail (the bridge reported them sent; an undelivered one is marked `undelivered`)
/// since `unanswered_since` and after the session's newest `claimed` or `delivered` row.
/// Rows older than `hour_since` are not read, so `minute_since`, `gap_since` and
/// `unanswered_since` must not be before it.
#[derive(Debug, Clone)]
pub struct WakeCapQuery {
    pub sessions: Vec<SessionId>,
    pub task: Option<TaskId>,
    pub minute_since: OffsetDateTime,
    pub hour_since: OffsetDateTime,
    pub gap_since: OffsetDateTime,
    pub unanswered_since: OffsetDateTime,
}

/// One session's counts from `Store::wake_caps` (zero when it has no such rows).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WakeCaps {
    pub last_minute: u32,
    pub last_hour: u32,
    /// `sent` wakes about the query's task since `gap_since`.
    pub task_recent: u32,
    /// `failed` or `refused` wakes about the query's task since `hour_since`. A `held` wake
    /// (the session was busy) gave nothing up and is not counted.
    pub task_gave_up: u32,
    /// `expired` task wakes with no detail since `unanswered_since` and after the session's
    /// newest `claimed` or `delivered` row: wakes that reached the harness and that the
    /// session left unanswered. A forced wake (`force_wake`) is left out: it asks for no
    /// claim.
    pub unanswered: u32,
}

/// One claim of a session's receiver lease (harness adapters design, "Receiver lease"):
/// which `axl watch` process speaks for a session its harness wakes from the inside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimReceiver {
    pub session: SessionId,
    /// The watcher's own id; the same id renews.
    pub receiver: String,
    /// The lease ends at this time unless renewed.
    pub until: OffsetDateTime,
    /// Take the lease over from another live holder (a re-armed waiter of the same harness).
    pub replace: bool,
    /// The current time: a lease that ends at or before it has expired.
    pub now: OffsetDateTime,
}

/// What [`Store::claim_receiver`](crate::store::Store::claim_receiver) found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiverClaim {
    /// This receiver holds the lease until the given time.
    Held { until: OffsetDateTime },
    /// Another receiver holds an unexpired lease.
    Taken {
        holder: String,
        until: OffsetDateTime,
    },
}

/// A session's stored receiver lease, expired or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverLease {
    pub receiver: String,
    pub until: OffsetDateTime,
}
