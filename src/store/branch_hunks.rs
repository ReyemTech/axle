//! The `branch_hunks` area: each task branch's changed hunks at its latest head (fewer
//! rebases, step 1; `delivery::hunks` builds them). One row per task and branch:
//! - `record_branch_hunks` replaces the row's set when the write is not older than the
//!   stored one (`observed`) and names another head or the same head from the same source
//!   (a retargeted PR has new hunks at the same head), or names the same head from a
//!   better source (the push hook's, widened with the file content, over a PR patch's,
//!   whenever either was read); a PR's set never replaces the hook's at the same head;
//! - `task_branch_hunks` reads a task's rows, by branch.

use time::OffsetDateTime;

use crate::delivery::hunks::HunkSet;
use crate::domain::TaskId;

/// Where a hunk set came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HunkSource {
    /// The push hook (`POST /v1/push`): a `git diff` against the merge base, widened with
    /// each file's content.
    Hook,
    /// A linked PR's patches as the forge lists them, widened without content.
    Pr,
}

impl HunkSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hook => "hook",
            Self::Pr => "pr",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hook" => Some(Self::Hook),
            "pr" => Some(Self::Pr),
            _ => None,
        }
    }
}

/// One branch's hunks at one head, for one task.
#[derive(Debug, Clone)]
pub struct BranchHunksWrite<'a> {
    pub task: TaskId,
    pub branch: &'a str,
    pub head: &'a str,
    pub source: HunkSource,
    pub set: &'a HunkSet,
    /// When the set was read, in server time (the hook's observation moved into the
    /// server's clock, or the snapshot's read time). An older write for another head never
    /// replaces a newer one.
    pub observed: OffsetDateTime,
    pub now: OffsetDateTime,
}

/// A task branch's stored hunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchHunks {
    pub task: TaskId,
    pub branch: String,
    pub head: String,
    pub source: HunkSource,
    pub set: HunkSet,
    pub observed_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}
