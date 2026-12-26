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

/// A GitHub `owner/repo`: each part ASCII letters, digits, `-`, `_` and `.`, not starting
/// with `-` or `.`. Nothing else ever reaches a command line.
pub fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let ok = |p: Option<&str>| p.is_some_and(|p| valid_name(p) && p.len() <= 100);
    ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}

/// A plugin name: 1–64 ASCII letters, digits, `-`, `_` and `.`, not starting with `-` or `.`.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A full 40-hex commit SHA.
pub fn valid_commit(commit: &str) -> bool {
    commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())
}
