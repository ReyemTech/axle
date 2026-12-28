//! Check results shared by the client CLI and the server's task service.

use serde::{Deserialize, Serialize};

use crate::check::specs::Expect;

/// One acceptance spec result reported by `axl check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reported {
    /// The spec file it came from: a task's short id. Absent: it counts for any task.
    #[serde(default)]
    pub file: Option<String>,
    pub name: String,
    pub run: String,
    pub expect: Expect,
    /// The command exited 0 within its timeout.
    pub passed: bool,
    /// It timed out: a fail whatever the mark.
    #[serde(default)]
    pub timed_out: bool,
    /// It matched no tests: a hard failure whatever the mark.
    #[serde(default)]
    pub no_tests_matched: bool,
    /// The last few lines of failure output, when the runner had a useful reason.
    #[serde(default)]
    pub reason: Option<String>,
}
