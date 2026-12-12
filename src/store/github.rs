//! Delivery's GitHub source: PR snapshots, CI and review writes.

use time::OffsetDateTime;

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

/// A task the delivery engine follows (see `Store::delivery_in_flight`).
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

/// A merge-queue reading to record on a PR row (see `Store::set_pr_queue`).
#[derive(Debug, Clone)]
pub struct PrQueueWrite {
    pub task: TaskId,
    /// The PR's `owner/name` and number: the row written.
    pub repo: String,
    pub number: i64,
    /// The head the reading was taken at: written only while the row is at it.
    pub head_sha: String,
    /// The entry (`None`: not queued).
    pub queue: Option<crate::domain::PrQueue>,
    /// When the reading was taken: an older reading than the stored one is not written.
    pub observed_at: OffsetDateTime,
}

/// The merge-queue entry a PR row shows: its stored state and position, only while the
/// reading's head is the row's head (a push after it takes the PR out of the queue).
pub fn pr_queue_of(
    state: Option<String>,
    position: Option<i64>,
    at_head: Option<&str>,
    head: Option<&str>,
) -> Option<crate::domain::PrQueue> {
    match (state, position, at_head, head) {
        (Some(state), Some(position), Some(a), Some(h)) if a.eq_ignore_ascii_case(h) => {
            Some(crate::domain::PrQueue { state, position })
        }
        _ => None,
    }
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
    /// Claims `head` again for a replacement `@codex review` after the request on it went
    /// unanswered (the engine's timeout re-request): only while the PR is open at `head`;
    /// `review_rounds` becomes at least `rounds`. The engine's send key (one per lapsed
    /// request) is what keeps it from being posted twice.
    Rerequest { head: String, rounds: i64 },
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
    Diff { head: String, hash: String },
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
