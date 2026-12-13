//! Autonomy's store reads: the progress and re-arm marks of a task, and the open tasks
//! autonomy may route.

use time::OffsetDateTime;

use crate::domain::{AgentId, SessionId, TaskId};

/// One task's `sent` wakes as `Store::autonomy_wake_counts` counts them: how many, and when
/// the newest went out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskWakes {
    pub task: TaskId,
    pub sent: u32,
    pub last: OffsetDateTime,
}

/// Autonomy's published status snapshot as stored (`Store::put_autonomy_snapshot`): one per
/// scope, the JSON the worker computed and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutonomySnapshotRow {
    pub computed_at: OffsetDateTime,
    /// `service::autonomy::snapshot::StatusSnapshot` as JSON.
    pub payload: String,
}

/// When a task last made progress, and when its autonomy count last re-armed
/// (`Store::autonomy_marks`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutonomyMarks {
    /// The newest history event that counts as progress: any by the owner's agent except
    /// `renewed` and `workspace`, or the PR moving (`pr_linked`, `pr_relinked`, `pr_paths`,
    /// `stage_reached`).
    pub progress_at: Option<OffsetDateTime>,
    /// The newest (re)claim, takeover, unblock, reopen or plan decision, or thread post by
    /// the human (no agent sender, kind `message`).
    pub rearm_at: Option<OffsetDateTime>,
}

/// The guard of autonomy's block (`Store::block_for_autonomy`), checked in the same
/// transaction as the transition: `owner` still holds `task` at `version`, and no progress or
/// re-arm mark (for the owner's agent `owner_agent`) is newer than `since`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutonomyBlock {
    pub task: TaskId,
    pub owner: SessionId,
    pub owner_agent: AgentId,
    pub version: i64,
    pub since: OffsetDateTime,
}
