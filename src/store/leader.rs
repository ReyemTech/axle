//! The background leader's heartbeat: one unscoped row for the whole database
//! (`leader_heartbeat`), written by the replica holding the leader lock each time it confirms
//! its lock session, and read by a replica that wins the lock on its first attempt after boot
//! (see `service::leader`).

use time::OffsetDateTime;

/// The last time a leader confirmed its lock session, and which replica it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaderHeartbeat {
    /// The leading replica's id (`LeaderLease::holder`), random per process.
    pub holder: String,
    /// When that replica last confirmed its session, from its clock.
    pub beat_at: OffsetDateTime,
}
