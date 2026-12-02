//! Open PRs in a connected repo that match no task (`untracked_prs`), and their adoption.

use time::OffsetDateTime;

use crate::domain::{Message, ProjectId, Task, TaskEvent, TaskId, TokenId};

/// An open PR no task holds, as the poller last saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrackedPr {
    pub project_id: ProjectId,
    /// `owner/name`.
    pub repo: String,
    pub number: i64,
    pub url: String,
    /// Third-party text, capped at `PR_TITLE_MAX` characters.
    pub title: String,
    pub author: String,
    /// Opened by a bot (Renovate, Dependabot, `*[bot]`).
    pub is_bot: bool,
    pub head_ref: String,
    pub base_ref: String,
    pub head_sha: String,
    /// Why it is listed: `"ci_failing"`, `"conflict"`, `"findings"`.
    pub trouble: Vec<String>,
    pub first_seen_at: OffsetDateTime,
    pub last_seen_at: OffsetDateTime,
    /// Hidden by the human until the head moves.
    pub dismissed_at: Option<OffsetDateTime>,
    /// The task created for it.
    pub adopted_task: Option<TaskId>,
}

/// A sighting of an untracked PR (see `Store::upsert_untracked_pr`).
#[derive(Debug, Clone)]
pub struct UntrackedSeen {
    pub project_id: ProjectId,
    pub repo: String,
    pub number: i64,
    pub url: String,
    pub title: String,
    pub author: String,
    pub is_bot: bool,
    pub head_ref: String,
    pub base_ref: String,
    pub head_sha: String,
    pub trouble: Vec<String>,
    pub now: OffsetDateTime,
}

/// **Create task** for an untracked PR (see `Store::adopt_untracked_pr`): the new task's
/// rows as `insert_task` takes them, built by the caller.
#[derive(Debug, Clone)]
pub struct AdoptRequest {
    pub repo: String,
    pub number: i64,
    /// An `open`, unclaimed task in the PR's project.
    pub task: Task,
    pub event: TaskEvent,
    pub first_message: Message,
    pub token: Option<TokenId>,
    pub now: OffsetDateTime,
}
