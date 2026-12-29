//! Merge records: every merged PR the observer stores, tracked by a task or not, becomes a
//! `delivery_merges` fact when it merged into its repo's default branch (see
//! `store::delivery_merges` and `delivery::followups`).

use super::model::{CrState, PrSnapshot, SnapField};
use super::project::{files_of, row_repo};
use crate::delivery::followups::{RevertMarks, counted_path, is_release_branch, revert_marks};
use crate::store::{DeliveryMergeWrite, Store, StoreResult, counted_files};

/// The branch `snap` names as its repo's default: the change's own, else the one read with
/// it (`main`).
fn default_branch(snap: &PrSnapshot) -> Option<&str> {
    snap.change
        .default_branch
        .as_deref()
        .or(snap.main.as_ref().map(|m| m.branch.as_str()))
}

/// The owned parts of `snap`'s merge record (`MergeRecord::write` borrows them).
pub struct MergeRecord {
    repo: String,
    merged_at: time::OffsetDateTime,
    revert: RevertMarks,
    files: Vec<String>,
    hunks: Option<Vec<crate::store::DeliveryMergeHunkRange>>,
    base_hunks: Option<Vec<crate::store::DeliveryMergeHunkRange>>,
}

impl MergeRecord {
    /// The record `snap` makes when it is a merge into its repo's default branch; `None`
    /// for anything else. A snapshot whose files are stale (a webhook patch after a push)
    /// makes none: it waits for the full read that lists them.
    pub fn of(snap: &PrSnapshot) -> Option<Self> {
        let c = &snap.change;
        let merged_at = c.merged_at?;
        if snap.stale.contains(SnapField::Files)
            || c.state != CrState::Merged
            || default_branch(snap) != Some(c.target_branch.as_str())
        {
            return None;
        }
        let repo = row_repo(&snap.repo.path);
        let revert = revert_marks(&c.title, c.body.as_deref(), &repo);
        // A renamed file names its old path too, so a fix to either path overlaps it.
        let (files, _) = files_of(snap);
        // Match the path set the store will keep. `merged_row` applies counted_files after
        // this snapshot is written, so lockfiles and other uncounted paths have no FK row.
        let persisted_files = counted_files(&files);
        let counted = |hunks: &Vec<crate::store::DeliveryMergeHunkRange>| {
            hunks
                .iter()
                .filter(|h| persisted_files.contains(&h.path))
                .cloned()
                .collect()
        };
        let hunks = c.merge_hunks.as_ref().map(counted);
        let base_hunks = c.merge_base_hunks.as_ref().map(counted);
        Some(Self {
            repo,
            merged_at,
            revert,
            files,
            hunks,
            base_hunks,
        })
    }

    /// The store write of this record for `snap`, the snapshot it came from. The forge does
    /// not say who merged yet, so the merger comes from Axle's records.
    pub fn write<'a>(&'a self, snap: &'a PrSnapshot) -> DeliveryMergeWrite<'a> {
        let c = &snap.change;
        // The size is the counted files' lines; no file list read is no size.
        let read = c.files_complete || !c.files.is_empty();
        let lines = |f: fn(&crate::delivery::engine::model::ChangedFile) -> i64| {
            read.then(|| {
                c.files
                    .iter()
                    .filter(|x| counted_path(&x.path))
                    .map(f)
                    .sum()
            })
        };
        DeliveryMergeWrite {
            repo: &self.repo,
            number: c.number,
            title: &c.title,
            merge_sha: c.merge_commit_sha.as_deref(),
            merged_at: self.merged_at,
            merged_by: None,
            is_release: is_release_branch(&c.source_branch),
            revert: &self.revert,
            body_read: c.body.is_some(),
            files: &self.files,
            hunks: self.hunks.as_deref(),
            base_hunks: self.base_hunks.as_deref(),
            observed_at: Some(snap.taken_at),
            additions: lines(|f| f.additions),
            deletions: lines(|f| f.deletions),
            opened_at: c.opened_at,
        }
    }
}

/// Records `snap` when it is a merge into its repo's default branch (`MergeRecord::of`);
/// anything else is left alone. Whether it recorded.
pub async fn record(store: &dyn Store, snap: &PrSnapshot) -> StoreResult<bool> {
    let Some(m) = MergeRecord::of(snap) else {
        return Ok(false);
    };
    store
        .record_delivery_merge(&m.write(snap))
        .await
        .map(|()| true)
}
