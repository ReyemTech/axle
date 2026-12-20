//! The local reviewers `whoami` can name (`service::review_local`) and `axl check ask` runs.

use serde::{Deserialize, Serialize};

/// A local reviewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reviewer {
    Codex,
    Claude,
}
