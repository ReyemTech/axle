//! Merge records: every merged PR the observer stores, tracked by a task or not, becomes a
//! `delivery_merges` fact when it merged into its repo's default branch (see
//! `store::delivery_merges` and `delivery::followups`).

use super::model::{CrState, PrSnapshot, SnapField};
use super::project::{files_of, row_repo};
use crate::delivery::followups::{is_release_branch, revert_marks};
use crate::store::{DeliveryMergeWrite, Store, StoreResult};

/// The branch `snap` names as its repo's default: the change's own, else the one read with
/// it (`main`).
fn default_branch(snap: &PrSnapshot) -> Option<&str> {
    snap.change
        .default_branch
        .as_deref()
        .or(snap.main.as_ref().map(|m| m.branch.as_str()))
}

/// Records `snap` when it is a merge into its repo's default branch; anything else is left
/// alone. The forge does not say who merged yet, so the merger comes from Axle's records.
/// A snapshot whose files are stale (a webhook patch after a push) waits for the full read
/// that lists them.
pub async fn record(store: &dyn Store, snap: &PrSnapshot) -> StoreResult<bool> {
    if snap.stale.contains(SnapField::Files) {
        return Ok(false);
    }
    let c = &snap.change;
    let Some(merged_at) = c.merged_at else {
        return Ok(false);
    };
    if c.state != CrState::Merged || default_branch(snap) != Some(c.target_branch.as_str()) {
        return Ok(false);
    }
    let repo = row_repo(&snap.repo.path);
    let revert = revert_marks(&c.title, c.body.as_deref(), &repo);
    // A renamed file names its old path too, so a fix to either path overlaps it.
    let (files, _) = files_of(snap);
    store
        .record_delivery_merge(&DeliveryMergeWrite {
            repo: &repo,
            number: c.number,
            title: &c.title,
            merge_sha: c.merge_commit_sha.as_deref(),
            merged_at,
            merged_by: None,
            is_release: is_release_branch(&c.source_branch),
            revert: &revert,
            body_read: c.body.is_some(),
            files: &files,
            observed_at: Some(snap.taken_at),
        })
        .await
        .map(|()| true)
}
