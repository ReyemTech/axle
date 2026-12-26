//! The installed-plugin report the SessionStart hook sends to `POST /v1/plugin-installs`
//! (`hook::plugins`, `service::plugin_installs`).
use serde::{Deserialize, Serialize};

/// At most this many installed plugins are read from one report.
pub const MAX_REPORTED: usize = 500;
/// One installed plugin as the hook reads it from the harness's plugin files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPlugin {
    /// `name@marketplace`.
    pub plugin: String,
    /// The marketplace's GitHub `owner/repo`, when it is a GitHub marketplace.
    #[serde(default)]
    pub marketplace_repo: Option<String>,
    /// `user`, `project` or `local`; a `project` or `local` entry is only sent for the
    /// session's own folder.
    pub scope: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub git_commit_sha: Option<String>,
    /// The marketplace's `autoUpdate` switch: the harness updates it on its own.
    #[serde(default)]
    pub auto_update: Option<bool>,
}
