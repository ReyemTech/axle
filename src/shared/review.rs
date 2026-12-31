//! The local reviewers `whoami` can name (`service::review_local`) and `axl check ask` runs,
//! and the finding a review job's receipt carries (`/v1/review-jobs`, `axl reviewer`).

use serde::{Deserialize, Serialize};

/// How long a queued review job waits for a worker that can run it. Past it, the next claim
/// fails the job and marks its queue row dead with `last_error_class = 'unclaimed'`.
pub const REVIEW_JOB_MAX_AGE: time::Duration = time::Duration::hours(24);

/// A local reviewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reviewer {
    Codex,
    Claude,
}

/// One finding a review worker reports in a receipt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Finding {
    pub severity: crate::domain::Severity,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// A path in the repository, with `line` on the head side.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
}
