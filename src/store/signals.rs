//! Generic delivery signals: the types both backends share for released versions and the
//! signal log (see `Store::record_version` and neighbours).

use crate::domain::TaskId;

use super::{StoreError, StoreResult};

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
