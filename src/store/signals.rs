//! Generic delivery signals: the types both backends share for released versions and the
//! signal log (see `Store::record_version` and neighbours).

use time::OffsetDateTime;

use crate::domain::{ProjectId, TaskId};

use super::{StoreError, StoreResult};

/// A project's delivery webhook: its id (in the URL) and its secret, sealed under
/// `AXL_SECRET_KEY` (see `crate::delivery::seal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryHook {
    pub project_id: ProjectId,
    /// 16 random bytes, lowercase hex.
    pub hook_id: String,
    /// The secret, sealed: a 24-byte nonce, then ciphertext and tag.
    pub secret_sealed: Vec<u8>,
    /// The first 8 hex of the secret's SHA-256, shown in its place.
    pub secret_fingerprint: String,
    pub created_at: OffsetDateTime,
    pub rotated_at: Option<OffsetDateTime>,
}

/// What `Store::claim_signal` did with a delivery id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalClaim {
    /// This report holds the id: the row with this id (the new one, or the expired claim it
    /// took over) is its to settle.
    Claimed(uuid::Uuid),
    /// A report with this id was applied and settled.
    Settled,
    /// Another report holds a live claim on the id.
    Busy,
}

/// `delivery_versions.task_ids`: a JSON array of task ids.
pub(crate) fn task_ids_to_json(ids: &[TaskId]) -> String {
    serde_json::Value::from(ids.iter().map(|i| i.to_string()).collect::<Vec<_>>()).to_string()
}

/// Reads `delivery_versions.task_ids` back.
pub(crate) fn task_ids_from_json(text: &str) -> StoreResult<Vec<TaskId>> {
    let ids: Vec<String> = serde_json::from_str(text)
        .map_err(|e| StoreError::Corrupt(format!("version task ids: {e}")))?;
    ids.iter()
        .map(|s| {
            s.parse()
                .map_err(|e| StoreError::Corrupt(format!("version task id {s}: {e}")))
        })
        .collect()
}

/// `existing` followed by the ids of `new` it lacks, in order.
pub(crate) fn merge_task_ids(existing: &[TaskId], new: &[TaskId]) -> Vec<TaskId> {
    let mut out = existing.to_vec();
    for id in new {
        if !out.contains(id) {
            out.push(*id);
        }
    }
    out
}
