//! Session reservations for the wake queue.

use time::OffsetDateTime;

use crate::domain::{AgentId, SessionId, TaskId, WakeTrigger};

/// One guarded reservation of a session for a wake (`Store::reserve_session`). It applies
/// only while the session is wakeable, `idle` since at or before `idle_before`, heartbeating
/// at or after `live_since` and unreserved at `now`; with `new_job` the session must also own
/// no task in `planning`, `claimed`, `blocked` or `review`. It sets `wake_task_id = task`,
/// `wake_until = until` and `last_woken_at = now`. A new job's task must be sanctioned unless
/// `allow_unsanctioned`, and no unsatisfied `blocked-by` blocker may gate it.
#[derive(Debug, Clone)]
pub struct Reservation {
    pub session: SessionId,
    /// `None`: a wake with no task (to read the inbox).
    pub task: Option<TaskId>,
    pub now: OffsetDateTime,
    pub until: OffsetDateTime,
    pub live_since: OffsetDateTime,
    pub idle_before: OffsetDateTime,
    /// A wake for work the session does not already hold.
    pub new_job: bool,
    /// With `new_job`: the task may be unsanctioned (autonomy's pick up and chain); the rest
    /// of the routable rule (open or a lapsed claim, no other live reservation, no
    /// unsatisfied blocker) still holds.
    pub allow_unsanctioned: bool,
}

/// A wake for the holder of `task` that arrived while `session` was busy
/// (`Store::defer_wake`). One per session and task; the wake service sends them, coalesced,
/// once the session is idle again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWake {
    pub session: SessionId,
    /// `None` is a taskless wake for the agent inbox.
    pub task: Option<TaskId>,
    /// The newest trigger for this task.
    pub trigger: WakeTrigger,
    /// The peer whose post caused a `PeerPost` wake.
    pub from: Option<AgentId>,
    /// When the newest trigger arrived.
    pub at: OffsetDateTime,
}
