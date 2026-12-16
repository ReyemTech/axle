//! The `patch_drift` area: daily counters of how webhook patches of PR snapshots held up
//! (`engine_patch_drift`, docs/engine.md). Per UTC day, field group and webhook event:
//! `patched` counts the field groups a patch wrote, `confirmed` and `corrected` the later
//! full reads that found the patched value the same or different. An operational log,
//! pruned with the engine log.

use time::Date;

/// Counts to add to one (day, field, event) row (`Store::record_patch_drift`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchDriftWrite<'a> {
    pub day: Date,
    /// The field group's word (`SnapField::as_str`).
    pub field: &'a str,
    /// The webhook event that patched it (`pull_request`).
    pub event: &'a str,
    pub patched: i64,
    pub confirmed: i64,
    pub corrected: i64,
}

/// One stored row (`Store::patch_drift`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchDriftRow {
    pub day: Date,
    pub field: String,
    pub event: String,
    pub patched: i64,
    pub confirmed: i64,
    pub corrected: i64,
}
