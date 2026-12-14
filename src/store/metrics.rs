//! The `metrics` area: counts of stored state that `/metrics` reports as gauges, read in one
//! grouped call per scrape (`Store::metrics_counts`).

use time::Duration;

use crate::domain::{HandoffState, TaskStatus};
use crate::store::DelegationStatus;

/// How long a handoff in a terminal state (consumed, cancelled, expired) still counts in
/// `MetricsCounts::handoffs` after its last change. Live handoffs always count.
pub const HANDOFF_TERMINAL_WINDOW: Duration = Duration::hours(24);

/// Grouped counts of stored state at one instant (`Store::metrics_counts`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricsCounts {
    /// Tasks by status; a status with no tasks is left out.
    pub tasks: Vec<(TaskStatus, u64)>,
    /// Tasks waiting for a wake to place them (the rule `Store::list_queued` lists by).
    pub queued_tasks: u64,
    /// Deferred wakes waiting for their session (`pending_wakes` rows).
    pub pending_wakes: u64,
    /// Sessions with a heartbeat at or after `live_since`.
    pub live_sessions: u64,
    /// Handoffs by state: every live one, plus terminal ones changed within
    /// `HANDOFF_TERMINAL_WINDOW`; a state with none is left out.
    pub handoffs: Vec<(HandoffState, u64)>,
    /// Open delegations by status as read at `now`: stored `active` ones split into
    /// `active` and `quiet` (no activity for `QUIET_AFTER`), and stored `lost` ones. A
    /// status with none is left out; `done` never appears.
    pub delegations: Vec<(DelegationStatus, u64)>,
}

/// The tables `axl_table_rows` reports (`Store::db_stats`): the ones that grow with use and
/// that nothing prunes on a schedule.
pub const GROWING_TABLES: [&str; 5] = [
    "outbox",
    "messages",
    "message_recipients",
    "task_events",
    "wake_attempts",
];

/// Database-level readings for `/metrics` (`Store::db_stats`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbStats {
    /// Connections the runtime pool holds, checked out or idle.
    pub pool_size: u32,
    /// Of `pool_size`, the idle ones.
    pub pool_idle: u32,
    /// The most connections the pool opens (`AXL_DB_POOL_SIZE`, or sqlx's default).
    pub pool_max: u32,
    /// Rows per [`GROWING_TABLES`] entry, in that order, when asked for. SQLite counts the
    /// handle's scope exactly; Postgres reports the statistics collector's estimate of live
    /// rows (`pg_stat_user_tables.n_live_tup`) over every scope, without a scan.
    pub table_rows: Option<Vec<(&'static str, u64)>>,
    /// Size of the SQLite write-ahead log file in bytes; `None` on Postgres, for an
    /// in-memory database, and while the file does not exist.
    pub sqlite_wal_bytes: Option<u64>,
}

/// Called with each pool checkout's wait (`Store::observe_pool_acquire`).
pub type AcquireObserver = std::sync::Arc<dyn Fn(std::time::Duration) + Send + Sync>;

/// The slot a backend's pool reports checkout waits to: empty until an observer is installed,
/// replaced by a later one.
#[derive(Default)]
pub(crate) struct AcquireSlot(std::sync::RwLock<Option<AcquireObserver>>);

impl AcquireSlot {
    pub(crate) fn set(&self, observer: AcquireObserver) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(observer);
    }

    /// Reports `waited` to the installed observer, if any.
    pub(crate) fn observe(&self, waited: std::time::Duration) {
        if let Some(o) = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            o(waited);
        }
    }
}
