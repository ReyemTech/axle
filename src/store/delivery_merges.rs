//! The `delivery_merges` area: one fact row per PR merged into its repo's default branch,
//! with the follow-up it is (a revert or a fix-forward of an earlier merge) and its counted
//! changed files. The rules are `delivery::followups`; both backends share the types and
//! the row merge here.
//!
//! - **Writer:** `record_delivery_merge`, called by the delivery engine for each merged PR
//!   it observes, upserts the row and its files and, in the same transaction, links again
//!   every merge of the repo that may credit it (`followups::relink`), with the task pairs
//!   of that window (a fix's task that is a child or a `follow-up` of a merge's task). A
//!   write that changes nothing returns early.
//! - **Readers:** `delivery_merge` (one row, with its files) and `delivery_merge_outcomes`
//!   (the non-release merges in a window, with whether each was reverted or fixed forward;
//!   a project filter matches the project of the task holding the PR now, else the stored
//!   one, so a merge linked after it was recorded counts in its task's project), and
//!   `delivery_followup_days`, the same merges counted in SQL by whole day before the
//!   window's end: what the metrics page and Home read (a few hundred rows, not one per
//!   merge).

use time::OffsetDateTime;

use crate::delivery::followups::{
    FollowUp, FollowupLink, MergeFacts, MergedByKind, RevertMarks, counted_path,
};
use crate::domain::ProjectId;
use crate::store::StoreError;

use crate::delivery::followups::FollowupCounts;
pub use crate::delivery::followups::MergeOutcome;

/// One microsecond short of a day: `delivery_followup_days` numbers a merge `d` when it
/// was merged in `[until - (d + 1) days, until - d days)`, so `d = (us before until - 1) /
/// DAY_US`.
pub const DAY_US: i64 = 86_400_000_000;

/// The follow-up counts of the merges `delivery_followup_days` read that were merged
/// `days_before` whole days before the filter's `until`: in `[until - (days_before + 1)
/// days, until - days_before days)`. A window `[until - a days, until - b days)` is the sum
/// of the days `b..a` (`sum_days`), exactly as `followups::count` over the merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowupDay {
    pub days_before: i64,
    pub counts: FollowupCounts,
}

/// One day's row of `delivery_followup_days`: the day, then `FollowupCounts` in order.
pub type FollowupDayRow = (i64, i64, i64, i64, i64, i64, i64, i64);

/// The counts of the days in `newer..older` (whole days before `until`): the merges in
/// `[until - older days, until - newer days)`.
pub fn sum_days(days: &[FollowupDay], newer: i64, older: i64) -> FollowupCounts {
    let mut c = FollowupCounts::default();
    for d in days
        .iter()
        .filter(|d| d.days_before >= newer && d.days_before < older)
    {
        c.merges += d.counts.merges;
        c.followed_up += d.counts.followed_up;
        c.reverted += d.counts.reverted;
        c.fixed_forward += d.counts.fixed_forward;
        c.fixed_by_hunk += d.counts.fixed_by_hunk;
        c.possible_followups += d.counts.possible_followups;
        c.file_records += d.counts.file_records;
    }
    c
}

/// What the delivery engine saw of one merged PR.
#[derive(Debug, Clone)]
pub struct DeliveryMergeWrite<'a> {
    /// `owner/name`, as `task_prs.repo` holds it.
    pub repo: &'a str,
    pub number: i64,
    pub title: &'a str,
    pub merge_sha: Option<&'a str>,
    pub merged_at: OffsetDateTime,
    /// Who merged it when the forge says so; `None`: from Axle's own merge records (a merge
    /// from the task page, an auto-merge), else `forge`.
    pub merged_by: Option<MergedByKind>,
    pub is_release: bool,
    pub revert: &'a RevertMarks,
    /// The description was read: `revert` (from the title and body) replaces the stored
    /// marks. `false`: marks the write does not carry are kept (a body not read).
    pub body_read: bool,
    /// The PR's changed files; the store keeps the counted ones (`followups::counted_path`).
    /// Empty: keep what is stored.
    pub files: &'a [String],
    /// The merge commit's changed new-side lines; empty when the patch was not captured.
    pub hunks: Option<&'a [DeliveryMergeHunkRange]>,
    /// The merge commit's changed base-side lines (`path` is the file's path before the
    /// merge), read from the same patch; `None` when the patch was not captured.
    pub base_hunks: Option<&'a [DeliveryMergeHunkRange]>,
    /// When the observation was taken (`PrSnapshot::taken_at`). A write older than the
    /// stored row's is ignored, as `upsert_pr_snapshot` ignores an older snapshot; `None`
    /// is never ignored and keeps the stored time.
    pub observed_at: Option<OffsetDateTime>,
    /// The lines the PR's counted files added and deleted (`followups::counted_path`);
    /// `None`: not read, keep what is stored.
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
    /// When the PR was opened; `None`: not read, keep what is stored.
    pub opened_at: Option<OffsetDateTime>,
}

/// One new-side changed line range in a merged file, inclusive and 1-based.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeliveryMergeHunkRange {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
}

/// Keep one row for each exact range key before writing the database's unique-keyed rows.
/// Preserve first-seen order so reads remain stable for callers that supplied sorted data.
pub fn unique_hunk_ranges(hunks: &[DeliveryMergeHunkRange]) -> Vec<&DeliveryMergeHunkRange> {
    let mut seen = std::collections::HashSet::new();
    hunks
        .iter()
        .filter(|h| seen.insert((&h.path, h.start_line, h.end_line)))
        .collect()
}

/// Whether a write observed at `at` is older than the row's stored `seen` and so ignored.
pub fn stale_write(seen: Option<OffsetDateTime>, at: Option<OffsetDateTime>) -> bool {
    matches!((seen, at), (Some(seen), Some(at)) if at < seen)
}

/// One stored merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryMerge {
    pub project_id: Option<ProjectId>,
    pub repo: String,
    pub number: i64,
    pub title: String,
    pub merge_sha: Option<String>,
    pub merged_at: OffsetDateTime,
    pub merged_by_kind: MergedByKind,
    pub is_release: bool,
    pub is_revert: bool,
    pub reverts_sha: Option<String>,
    pub reverts_number: Option<i64>,
    pub followup: Option<FollowUp>,
    /// The PRs its description names as fixed or followed up (`followups::fix_refs`);
    /// `None`: the description was never read.
    pub refs: Option<Vec<i64>>,
    /// Counted changed files, sorted.
    pub files: Vec<String>,
}

impl DeliveryMerge {
    pub fn facts(&self) -> MergeFacts {
        MergeFacts {
            number: self.number,
            merged_at: self.merged_at,
            merge_sha: self.merge_sha.clone(),
            title: self.title.clone(),
            is_release: self.is_release,
            is_revert: self.is_revert,
            reverts_sha: self.reverts_sha.clone(),
            reverts_number: self.reverts_number,
            files: self.files.clone(),
            refs: self.refs.clone().unwrap_or_default(),
            // The backend adds the task pairs of the window it relinks.
            task_of: Vec::new(),
            // The backend adds the window's recorded ranges (`add_ranges`).
            new_ranges: Vec::new(),
            base_ranges: Vec::new(),
        }
    }
}

/// The `followup_link` a follow-up stores: `task` or `body` (its CHECK allows no other); a
/// hunk link goes in `followup_hunk_of` instead (`hunk_of`).
pub fn link_text(link: Option<FollowUp>) -> Option<&'static str> {
    link.and_then(|l| l.link)
        .filter(|k| *k != FollowupLink::Hunk)
        .map(FollowupLink::as_str)
}

/// The `followup_hunk_of` a follow-up stores: the merge it names when its link is `hunk`.
pub fn hunk_of(link: Option<FollowUp>) -> Option<i64> {
    link.filter(|l| l.link == Some(FollowupLink::Hunk))
        .map(|l| l.of)
}

/// The base-side ranges stored as `base_hunks` (a JSON array).
pub fn base_hunks_text(hunks: &[DeliveryMergeHunkRange]) -> String {
    let unique: Vec<_> = unique_hunk_ranges(hunks).into_iter().cloned().collect();
    serde_json::to_string(&unique).expect("ranges serialise")
}

/// The recorded ranges of a relink window: `new` rows of `delivery_merge_hunks` and the
/// `base_hunks` of each merge, `(number, …)`, added to the facts they belong to.
pub fn add_ranges(
    facts: &mut [MergeFacts],
    new: Vec<(i64, DeliveryMergeHunkRange)>,
    base: Vec<(i64, String)>,
) -> Result<(), StoreError> {
    for (number, h) in new {
        if let Some(f) = facts.iter_mut().find(|m| m.number == number) {
            f.new_ranges.push((h.path, h.start_line, h.end_line));
        }
    }
    for (number, text) in base {
        let hunks: Vec<DeliveryMergeHunkRange> = serde_json::from_str(&text)
            .map_err(|e| StoreError::Corrupt(format!("base_hunks {e}")))?;
        if let Some(f) = facts.iter_mut().find(|m| m.number == number) {
            f.base_ranges = hunks
                .into_iter()
                .map(|h| (h.path, h.start_line, h.end_line))
                .collect();
        }
    }
    Ok(())
}

/// Which merges `delivery_merge_outcomes` reads: merged in `[since, until)`, of `project`
/// (or a project merged into it) when set.
#[derive(Debug, Clone, Copy)]
pub struct DeliveryMergeFilter {
    pub project: Option<ProjectId>,
    pub since: OffsetDateTime,
    pub until: OffsetDateTime,
}

/// The fix references stored as `refs_numbers` (a JSON array).
pub fn refs_text(refs: &Option<Vec<i64>>) -> Option<String> {
    refs.as_ref()
        .map(|r| serde_json::to_string(r).expect("numbers serialise"))
}

/// The fix references `refs_numbers` holds.
pub fn refs_of(text: Option<&str>) -> Result<Option<Vec<i64>>, StoreError> {
    text.map(|t| {
        serde_json::from_str(t).map_err(|e| StoreError::Corrupt(format!("refs_numbers {e}")))
    })
    .transpose()
}

/// The task pairs of a relink window: `(fix, merge, fix task created)` rows set the fix's
/// `task_of`, planned when its task was created at or before the merge.
pub fn add_task_pairs(facts: &mut [MergeFacts], pairs: &[(i64, i64, OffsetDateTime)]) {
    for &(fix, of, created) in pairs {
        let Some(merged_at) = facts.iter().find(|m| m.number == of).map(|m| m.merged_at) else {
            continue;
        };
        if let Some(f) = facts.iter_mut().find(|m| m.number == fix) {
            f.task_of.push((of, created <= merged_at));
        }
    }
}

/// The counted files of a write, sorted and without duplicates.
pub fn counted_files(files: &[String]) -> Vec<String> {
    let mut out: Vec<String> = files.iter().filter(|p| counted_path(p)).cloned().collect();
    out.sort();
    out.dedup();
    out
}

/// The row a write leaves: `existing` updated with `w`. A known merger (`ui`, `auto`) is
/// kept over `forge`; revert marks and fix references a later write does not carry are
/// kept unless it read the description (`body_read`); an empty file list keeps the stored files. `project` is what the backend looked up now (the task
/// holding the PR, else the repo's project) and replaces the stored one, so a merge first
/// attributed by its repo moves to the task's project once a task links it; `None` keeps
/// the stored project. `axle_kind` is used only when the stored row says `forge`.
pub fn merged_row(
    existing: Option<&DeliveryMerge>,
    w: &DeliveryMergeWrite<'_>,
    project: Option<ProjectId>,
    axle_kind: MergedByKind,
) -> DeliveryMerge {
    let files = counted_files(w.files);
    let kind = w.merged_by.unwrap_or(axle_kind);
    // The stored revert marks a write without its description does not replace.
    let kept = existing.filter(|_| !w.body_read);
    DeliveryMerge {
        project_id: project.or(existing.and_then(|e| e.project_id)),
        repo: w.repo.to_string(),
        number: w.number,
        title: w.title.to_string(),
        merge_sha: w.merge_sha.map(str::to_string),
        merged_at: w.merged_at,
        merged_by_kind: match existing.map(|e| e.merged_by_kind) {
            Some(k) if k != MergedByKind::Forge => k,
            _ => kind,
        },
        is_release: w.is_release,
        is_revert: w.revert.is_revert || kept.is_some_and(|e| e.is_revert),
        reverts_sha: w
            .revert
            .sha
            .clone()
            .or_else(|| kept.and_then(|e| e.reverts_sha.clone())),
        reverts_number: w
            .revert
            .number
            .or_else(|| kept.and_then(|e| e.reverts_number)),
        followup: existing.and_then(|e| e.followup),
        refs: if w.body_read {
            Some(w.revert.refs.clone())
        } else {
            kept.and_then(|e| e.refs.clone())
        },
        files: if files.is_empty() {
            existing.map(|e| e.files.clone()).unwrap_or_default()
        } else {
            files
        },
    }
}

/// Who merged a PR by Axle's records: an `auto_merged` event (or a live auto-merge action:
/// a `merge_pr` on it, or a `merge_stack` whose `heads` list it, as an upper PR of the stack
/// is not the row's own number) naming it is `auto`, a `merged_from_ui` event (or a pending task-page merge, or a live
/// merge action the owner asked for, its detail `owner: true`) is `ui`.
pub fn axle_merged_by(auto: bool, ui: bool) -> MergedByKind {
    if auto {
        MergedByKind::Auto
    } else if ui {
        MergedByKind::Ui
    } else {
        MergedByKind::Forge
    }
}
