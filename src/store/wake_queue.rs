//! Session reservations for the wake queue.

use time::OffsetDateTime;

use crate::domain::{SessionId, TaskId};

/// One guarded reservation of a session for a wake (`Store::reserve_session`). It applies
/// only while the session is wakeable, `idle` since at or before `idle_before`, heartbeating
/// at or after `live_since` and unreserved at `now`; with `new_job` the session must also own
/// no task in `planning`, `claimed`, `blocked` or `review`. It sets `wake_task_id = task`,
/// `wake_until = until` and `last_woken_at = now`.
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
}
