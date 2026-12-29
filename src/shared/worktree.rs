//! `GET /v1/worktree/evidence`: what `axl worktree cleanup` needs from the server to decide
//! about a worktree, and nothing more. Shared by the CLI and the server.

use serde::{Deserialize, Serialize};

/// The most short ids, and the most branches, one request names.
pub const MAX_NAMES: usize = 200;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Evidence {
    /// The repository's project key; `None` when the server has no project for it.
    pub project: Option<String>,
    /// The project's repository (`owner/name`, lowercase), when its key names one.
    pub repository: Option<String>,
    pub tasks: Vec<EvidenceTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceTask {
    pub id: String,
    pub short_id: String,
    /// `TaskStatus` as text (`done`, `claimed`, …).
    pub status: String,
    /// A session holds it and its lease has not run out.
    pub lease_live: bool,
    /// RFC 3339: the task's last change.
    pub last_activity_at: String,
    pub workspace: Option<EvidenceWorkspace>,
    pub prs: Vec<EvidencePr>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceWorkspace {
    pub host: String,
    pub path: String,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidencePr {
    /// `owner/name`.
    pub repository: String,
    pub number: Option<i64>,
    /// The head branch; `None` until read from the forge.
    pub branch: Option<String>,
    /// The full head commit SHA; `None` until read.
    pub head_sha: Option<String>,
    pub merged: bool,
}
