//! Where a session works: its folder, the git worktree root around it and the checked-out
//! branch. The bridge sends them as `X-Axl-Cwd`, `X-Axl-Worktree` and `X-Axl-Branch` with the
//! calls that record a task's workspace (`task_claim`, `task_post`, `task_complete`), and the
//! hooks send them with `POST /v1/workspace` and `POST /v1/resume`.
//!
//! Header values are percent-encoded (`encode`), so a path with spaces or non-ASCII
//! characters survives; the server decodes them (`decode`). Detection fails open: outside a
//! git checkout, without `git`, or past `GIT_TIMEOUT`, only the folder is known.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const CWD_HEADER: &str = "x-axl-cwd";
pub const WORKTREE_HEADER: &str = "x-axl-worktree";
pub const BRANCH_HEADER: &str = "x-axl-branch";

/// `git rev-parse` gives up after this.
pub const GIT_TIMEOUT: Duration = Duration::from_millis(1000);

/// One session's workspace as detected on the agent machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detected {
    /// The session's folder (absolute).
    pub cwd: String,
    /// The git worktree root around it (a repo checkout or a linked worktree).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The checked-out branch; `None` outside git or on a detached HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

impl Detected {
    /// The path a task records: the worktree root, else the folder.
    pub fn path(&self) -> &str {
        self.worktree.as_deref().unwrap_or(&self.cwd)
    }
}

/// Detects the workspace around `cwd` with one `git rev-parse` (fail-open).
pub async fn detect(cwd: &Path) -> Detected {
    let mut found = Detected {
        cwd: cwd.to_string_lossy().into_owned(),
        ..Detected::default()
    };
    let run = tokio::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel", "--abbrev-ref", "HEAD"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let Ok(Ok(out)) = tokio::time::timeout(GIT_TIMEOUT, run).await else {
        return found;
    };
    if !out.status.success() {
        return found;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines().map(str::trim);
    found.worktree = lines
        .next()
        .filter(|l| l.starts_with('/'))
        .map(str::to_string);
    found.branch = lines
        .next()
        .filter(|b| !b.is_empty() && *b != "HEAD")
        .map(str::to_string);
    found
}

/// `s` as a header value: bytes outside visible ASCII, and `%`, become `%XX`.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_graphic() && b != b'%' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The inverse of `encode`; `None` for a malformed escape or bytes that are not UTF-8.
pub fn decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn header_encoding_round_trips() {
        for s in [
            "/Users/me/code/axle",
            "/Users/me/Área de Trabalho/100% done",
            "feat/x",
        ] {
            let e = encode(s);
            assert!(e.bytes().all(|b| b.is_ascii_graphic()), "{e}");
            assert_eq!(decode(&e).as_deref(), Some(s));
        }
        assert_eq!(decode("%zz"), None);
        assert_eq!(decode("%4"), None);
        assert_eq!(decode("%FF"), None);
    }
}
