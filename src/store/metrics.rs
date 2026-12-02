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
