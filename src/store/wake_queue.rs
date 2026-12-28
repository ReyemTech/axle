//! Session reservations for the wake queue.

use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{AgentId, SessionId, TaskId, WakeTrigger};

/// Result of accepting a harness turn report. `busy_since` is set only for an accepted
/// Busy → Idle transition; repeated or stale reports leave it empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnReportOutcome {
    pub cleared_reservation: bool,
    pub busy_since: Option<OffsetDateTime>,
}

impl PartialEq<Option<SessionId>> for TurnReportOutcome {
    fn eq(&self, other: &Option<SessionId>) -> bool {
        self.cleared_reservation == other.is_some()
    }
}

/// One guarded reservation of a session for a wake (`Store::reserve_session`). It applies
/// only while the session is wakeable, `idle` since at or before `idle_before`, heartbeating
/// at or after `live_since` and unreserved at `now`; with `new_job` the session must also own
/// fewer than `claim_cap` `claimed` tasks with a live lease (a plan being drafted, `planning`,
/// does not count), not counting the
/// task's parent or the parent's parent (a coordinator holding its parent is free for that
/// parent's own steps).
/// Blocked, review and lapsed claims do not hold it. It sets `wake_task_id = task`,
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
    /// With `new_job`: the session is refused once it holds this many live `claimed` leases
    /// (`work.max_parallel_builds`; 1 is "no live claim at all"); `planning` ones do not
    /// count. Read as at least 1.
    pub claim_cap: u32,
    /// With `new_job`: the task may be unsanctioned (autonomy's pick up and chain); the rest
    /// of the routable rule (open or a lapsed claim, no other live reservation, no
    /// unsatisfied blocker) still holds.
    pub allow_unsanctioned: bool,
}

/// Moving an ended session's held tasks to a live session of the same agent
/// (`Store::adopt_orphaned`). Guarded in one transaction: `to` heartbeats at or after
/// `live_since` and `from` does not (or is gone); only tasks `from` holds (`planning`,
/// `claimed`, `blocked`, `review`) whose owner agent is `to`'s move, keeping their lease, and
/// their pending wakes on `from` move with them.
#[derive(Debug, Clone, Copy)]
pub struct OrphanAdoption {
    pub from: SessionId,
    pub to: SessionId,
    pub live_since: OffsetDateTime,
    pub now: OffsetDateTime,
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

/// A pending wake claimed through its shared effects queue lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWakeEffect {
    pub wake: PendingWake,
    pub effect_id: Uuid,
    pub lease_token: Uuid,
    pub lease_until: OffsetDateTime,
    pub attempts: i64,
    pub max_attempts: i64,
}

/// What to do with a claimed pending wake. Holds refund the claim attempt; retries charge it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingWakeEffectOutcome {
    Complete,
    Hold {
        next_attempt_at: OffsetDateTime,
    },
    Retry {
        next_attempt_at: OffsetDateTime,
        error_class: String,
    },
}

/// A settlement fenced by both the queue lease and the pending-wake generation timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWakeEffectSettlement {
    pub effect_id: Uuid,
    pub lease_token: Uuid,
    pub generation_at: OffsetDateTime,
    pub now: OffsetDateTime,
    pub outcome: PendingWakeEffectOutcome,
}
