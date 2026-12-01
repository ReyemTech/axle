//! Autonomy's store reads: the progress and re-arm marks of a task, and the open tasks
//! autonomy may route.

use time::OffsetDateTime;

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

/// Event kinds by the owner's agent that are not progress: a lease keep-alive, and the
/// workspace the hooks record on resume and compaction.
pub const NOT_PROGRESS: &[&str] = &["renewed", "workspace"];
/// Event kinds that are progress whoever records them: the task's PR moving.
pub const PR_PROGRESS: &[&str] = &["pr_linked", "pr_relinked", "pr_paths", "stage_reached"];
/// Event kinds that re-arm autonomy's count.
pub const REARM: &[&str] = &[
    "claimed",
    "lease_expired_takeover",
    "unblocked",
    "reopened",
    "plan_approved",
    "plan_changes_requested",
];
