//! Delivery's GitHub source: PR snapshots, CI and review writes.

use time::OffsetDateTime;

use crate::domain::{
    Actor, CiState, Message, PrState, ProjectDelivery, ReviewState, Task, TaskEvent, TaskEventKind,
    TaskId, TaskPr,
};

/// A task the GitHub poller follows (see `Store::delivery_in_flight`).
#[derive(Debug, Clone)]
pub struct InFlight {
    pub task: Task,
    pub pr: TaskPr,
    pub delivery: ProjectDelivery,
    pub waiting_since: OffsetDateTime,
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
    /// The thread note with the new reviews and comments, if there are any to tell.
    pub note: Option<Message>,
    pub now: OffsetDateTime,
}

/// The `ci_changed` event of a CI write.
pub(crate) fn ci_changed_event(w: &CiWrite) -> TaskEvent {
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
        })),
    }
}
