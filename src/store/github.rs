//! Delivery's GitHub source: PR snapshots, CI and review writes.

use time::OffsetDateTime;

use super::{StoreError, StoreResult};

use crate::domain::{
    Actor, CiState, FindingState, MergeMethod, Message, PrState, ProjectDelivery, ReviewState,
    Severity, Task, TaskEvent, TaskEventKind, TaskId, TaskPr,
};

/// An async merge accepted by GitHub for this task's linked PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPrMerge {
    pub pr_url: String,
    pub uuid: String,
    pub head_sha: String,
    pub method: MergeMethod,
}

/// A task the GitHub poller follows (see `Store::delivery_in_flight`).
#[derive(Debug, Clone)]
pub struct InFlight {
    pub task: Task,
    pub pr: TaskPr,
    pub delivery: ProjectDelivery,
    pub waiting_since: OffsetDateTime,
    /// The merge commit the task's Merged stage recorded (its detail's `sha`), if any: the
    /// last merge into the default branch, which Released and Deployed follow.
    pub merged_sha: Option<String>,
}

/// Which end of a PR `Store::prs_by_branch` matches a branch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchSide {
    /// The PR's head branch: a stacked PR's parents.
    Head,
    /// The PR's base branch: a PR's stacked children.
    Base,
}

/// The longest PR title stored.
pub const PR_TITLE_MAX: usize = 200;

/// `s` cut to at most `max` characters.
pub fn cap_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// What GitHub says of a PR (see `Store::update_pr_snapshot`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSnapshot {
    /// `owner/name`.
    pub repo: String,
    pub number: i64,
    pub state: PrState,
    pub title: String,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    /// The repo's default branch, as GitHub reported it with the PR.
    pub default_branch: Option<String>,
    pub merged_at: Option<OffsetDateTime>,
    pub merge_commit_sha: Option<String>,
    /// `mergeable_state`, only from the single-PR endpoint (`None` keeps the stored word).
    pub mergeable: Option<String>,
}

/// A CI reading to record (see `Store::set_ci`).
#[derive(Debug, Clone)]
pub struct CiWrite {
    pub task: TaskId,
    /// The PR's `owner/name` and number: the row written (two PRs of a task can share a head).
    pub repo: String,
    pub number: i64,
    pub head_sha: String,
    pub state: CiState,
    /// Up to 5 failing check names.
    pub failing: Vec<String>,
    /// The thread note posted on a change to `failing` (once per head SHA).
    pub note: Option<Message>,
    pub now: OffsetDateTime,
}

/// What `set_ci` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CiWritten {
    pub previous: CiState,
    /// The state word changed (`ci_changed` was appended).
    pub changed: bool,
    /// The failing note was posted.
    pub noted: bool,
}

/// Review state and the newest posted ids (see `Store::record_review`).
#[derive(Debug, Clone)]
pub struct ReviewWrite {
    pub task: TaskId,
    pub number: i64,
    pub review_state: ReviewState,
    pub comment_cursor: i64,
    pub review_cursor: i64,
    /// The review rounds counted on the PR (`None`: not read this time). The stored count
    /// never goes down.
    pub rounds: Option<i64>,
    /// The PR's `owner/name`, which findings are recorded under.
    pub repo: String,
    /// Commits this read says Codex reviewed (a review's commit, a receipt in the
    /// conversation): added to the PR's `codex_commits`, each once.
    pub codex_commits: Vec<String>,
    /// New review comments with a severity badge (one already recorded is left alone).
    pub findings: Vec<NewFinding>,
    /// Findings that are settled now: `(comment id, state)`. Only an open finding moves.
    pub settled: Vec<(i64, FindingState)>,
    /// The thread note with the new reviews and comments, if there are any to tell.
    pub note: Option<Message>,
    pub now: OffsetDateTime,
}

/// One of the marks Axle keeps on a linked PR to request review rounds itself (see
/// `Store::mark_review`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewMark {
    /// Claims `head` for a `@codex review` Axle is about to post: only while the PR is open
    /// at `head` and no request was claimed for it. `review_rounds` becomes at least `rounds`.
    Request { head: String, rounds: i64 },
    /// Gives back the claim on `head` (the post failed): `review_rounds` goes back to
    /// `rounds`, the count before the claim.
    Unrequest { head: String, rounds: i64 },
    /// `head` needed a round while Axle had no write token: only once per head, while the
    /// PR is open at `head`.
    Wanted { head: String },
    /// A round was due at the cap: the PR never auto-completes. Once per PR.
    CapReached,
    /// The "review cap reached" comment is posted: once per PR.
    CapNoted,
    /// Gives back `CapNoted` (the post failed), so a later cycle tries again.
    CapUnnoted,
    /// The patch hash of `head` (the last reviewed head, or one a review is carried forward
    /// to): only while the PR is open at `head` and the stored one differs.
    /// `heads` is the new `review_diff_heads` (every head known to share `hash`).
    Diff {
        head: String,
        hash: String,
        heads: Vec<String>,
    },
}

/// Where `delivery.auto_merge` stands on one of a task's linked PRs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoMergeRow {
    pub url: String,
    pub number: Option<i64>,
    /// The head the poller tried to auto-merge (one attempt per head).
    pub attempted_head: Option<String>,
    /// Why it did not auto-merge at its last check, one sentence each; `None`: not checked,
    /// or auto-merge is off.
    pub blockers: Option<Vec<String>>,
    /// The owner paused auto-merge for this PR.
    pub paused: bool,
    /// The head Axle asked GitHub to update (once per head), and why that failed.
    pub update_head: Option<String>,
    pub update_error: Option<String>,
    /// The head Axle turned GitHub's own auto-merge on for, and why GitHub refused.
    pub native_head: Option<String>,
    pub native_error: Option<String>,
    /// The head on which GitHub refused Axle's merge token, and why.
    pub denied_head: Option<String>,
    pub denied: Option<String>,
    /// The review proofs the gate counted for the head at its last check; `None`: not
    /// checked.
    pub receipts: Option<Vec<AutoMergeReceipt>>,
}

/// One review proof the auto-merge gate counted, as the task page lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AutoMergeReceipt {
    /// "GitHub review", "Codex receipt", "check run" or "commit status".
    pub source: String,
    pub reviewer: String,
    /// The head it was made on (an earlier head with the same diff counts too).
    pub sha: String,
    /// Where GitHub shows it, when known.
    #[serde(default)]
    pub url: Option<String>,
}

/// A guarded once-per-head write of auto-merge's own actions on a PR
/// (`Store::mark_auto_merge`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoMergeMark {
    /// Axle is asking GitHub to update the branch at this head: only while the PR is open
    /// at it and no update was asked on it. Clears an earlier update error.
    Update,
    /// The update asked on this head failed (a conflict, a refusal), with why.
    UpdateFailed(String),
    /// Axle turns GitHub's auto-merge on at this head: only while open at it, once. Clears
    /// an earlier error.
    Native,
    /// GitHub did not turn its auto-merge on at this head, with why.
    NativeFailed(String),
    /// GitHub refused Axle's merge token at this head, with why: once per head.
    Denied(String),
}

/// `task_prs.auto_merge_receipts` as stored (a JSON list).
pub fn parse_receipts(text: Option<String>) -> StoreResult<Option<Vec<AutoMergeReceipt>>> {
    text.map(|t| {
        serde_json::from_str(&t)
            .map_err(|e| StoreError::Corrupt(format!("auto_merge_receipts: {e}")))
    })
    .transpose()
}

/// `receipts` as `task_prs.auto_merge_receipts` stores them.
pub fn receipts_text(receipts: Option<&[AutoMergeReceipt]>) -> StoreResult<Option<String>> {
    receipts
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| StoreError::Corrupt(format!("auto_merge_receipts: {e}")))
}

/// `task_prs.auto_merge_blockers` as stored (a JSON list of sentences).
pub fn parse_blockers(text: Option<String>) -> StoreResult<Option<Vec<String>>> {
    text.map(|t| {
        serde_json::from_str(&t)
            .map_err(|e| StoreError::Corrupt(format!("auto_merge_blockers: {e}")))
    })
    .transpose()
}

/// A guarded write of one `ReviewMark` on `task`'s linked PR `number`, with the thread note
/// to post if it applies.
#[derive(Debug, Clone)]
pub struct ReviewMarkWrite {
    pub task: TaskId,
    pub number: i64,
    pub mark: ReviewMark,
    pub note: Option<Message>,
}

/// A review comment with a severity badge, to record (see `ReviewWrite::findings`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFinding {
    pub comment_id: i64,
    pub severity: Severity,
    /// Capped at `FINDING_TEXT_MAX` characters.
    pub author: String,
    pub title: String,
    pub path: Option<String>,
    pub line: Option<i64>,
    pub url: Option<String>,
}

/// The longest finding title, author or path stored.
pub const FINDING_TEXT_MAX: usize = 200;

/// The `ci_changed` event of a CI write.
/// The `ci_changed` event of `w` on PR `number`.
pub(crate) fn ci_changed_event(w: &CiWrite, number: Option<i64>) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: w.task,
        at: w.now,
        actor: Actor::Human,
        kind: TaskEventKind::CiChanged,
        note: Some(format!("CI {} (from GitHub)", w.state.as_str())),
        payload: Some(serde_json::json!({
            "state": w.state.as_str(),
            "head_sha": w.head_sha,
            "failing": w.failing,
            "number": number,
        })),
    }
}
