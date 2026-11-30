//! `~/.axl/sessions/<harness-pid>.json` (spec §6): how hooks and adapters, which are also
//! children of the harness, find the bridge's session without asking the model.

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::domain::{SessionId, TurnState};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: SessionId,
    pub project_key: Option<String>,
    pub server_url: String,
    pub harness: String,
    /// The configured server's name, whose token file the hooks read; absent in files from
    /// before named servers (the `default` server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// The scope the hooks send in `X-Axl-Scope`, as the bridge does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl SessionInfo {
    /// The headers of every hook request to this session's server: the client version and
    /// the scope.
    pub fn client_headers(&self) -> reqwest::header::HeaderMap {
        crate::version::scoped_client_headers(self.scope.as_deref())
    }

    /// The server whose token file the hooks read.
    pub fn server_name(&self) -> &str {
        self.server
            .as_deref()
            .unwrap_or(crate::client::DEFAULT_SERVER)
    }
}

/// `<home>/.axl/sessions/<harness_pid>.json`.
pub fn path(home: &Path, harness_pid: u32) -> PathBuf {
    home.join(".axl")
        .join("sessions")
        .join(format!("{harness_pid}.json"))
}

/// `<pid>.seen`: message ids the hooks already surfaced for whatever session this pid runs.
pub fn seen_path(session_file: &Path) -> PathBuf {
    session_file.with_extension("seen")
}

/// `<pid>.<session>.nudged`: the hooks gave this session its one-time "no task" reminder.
pub fn nudged_path(session_file: &Path, session: SessionId) -> PathBuf {
    session_file.with_extension(format!("{session}.nudged"))
}

/// `<pid>.<session>.leases`: written when this session was seen holding a lease (or its
/// server has no lease list); the hooks skip the lookup while it is fresh.
pub fn lease_cache_path(session_file: &Path, session: SessionId) -> PathBuf {
    session_file.with_extension(format!("{session}.leases"))
}

/// `<home>/.axl/sessions/<harness_pid>.turn`: the hooks' last turn report for this pid,
/// `busy|idle <rfc3339>`. The bridge sends it with each heartbeat, so a lost report heals.
pub fn turn_path(home: &Path, harness_pid: u32) -> PathBuf {
    path(home, harness_pid).with_extension("turn")
}

/// Replaces the turn file at `path` (mode 0600) with `state` reported at `at`, atomically,
/// so a reader never sees half a line.
pub fn write_turn(path: &Path, state: TurnState, at: time::OffsetDateTime) -> std::io::Result<()> {
    let at = at
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(std::io::Error::other)?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("turn file path has no name"))?
        .to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(format!("{state} {at}\n").as_bytes())?;
    drop(file);
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The state in the turn file at `path`; missing, unreadable or malformed is `None`.
pub fn read_turn(path: &Path) -> Option<TurnState> {
    read_turn_at(path).map(|(state, _)| state)
}

/// The state in the turn file at `path` and when it was written (`None` if that part is
/// missing or malformed); missing, unreadable or malformed state is `None`.
pub fn read_turn_at(path: &Path) -> Option<(TurnState, Option<time::OffsetDateTime>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut parts = text.split_whitespace();
    let state = match parts.next()?.parse().ok()? {
        TurnState::Unknown => return None,
        state => state,
    };
    let at = parts.next().and_then(|at| {
        time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).ok()
    });
    Some((state, at))
}

/// `<home>/.axl/sessions/<harness_pid>.wake.json`: how the bridge reaches this pid's Claude
/// Code inbox socket. The hooks write it from `CLAUDE_CODE_MESSAGING_SOCKET` / `_TOKEN`; it is
/// never sent to the server.
pub fn wake_path(home: &Path, harness_pid: u32) -> PathBuf {
    path(home, harness_pid).with_extension("wake.json")
}

/// What `<pid>.wake.json` holds. `session_id` is the bridge session the hook found for this
/// pid, so a file left by a crashed session whose pid was reused is never used by another.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeFile {
    pub session_id: SessionId,
    pub socket: PathBuf,
    /// `CLAUDE_CODE_MESSAGING_TOKEN`, when the harness exported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl std::fmt::Debug for WakeFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token never reaches a log line.
        f.debug_struct("WakeFile")
            .field("session_id", &self.session_id)
            .field("socket", &self.socket)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Replaces the wake file at `path` (mode 0600, parent directory 0700) atomically.
pub fn write_wake(path: &Path, wake: &WakeFile) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("wake file path has no parent"))?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let tmp = dir.join(format!(
        ".{}.{}.wake.tmp",
        wake.session_id,
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(wake).map_err(std::io::Error::other)?)?;
    drop(file);
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The wake file at `path`; missing, unreadable or malformed is `None`.
pub fn read_wake(path: &Path) -> Option<WakeFile> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// A written session file; `remove` (or drop) deletes it, and the hooks' files for it, if
/// it is still ours.
#[derive(Debug)]
pub struct SessionFile {
    path: PathBuf,
    session_id: SessionId,
}

impl SessionFile {
    /// Writes `info` to `path` (mode 0600, parent directories 0700), atomically replacing
    /// any file a previous bridge of the same harness left.
    pub fn write(path: PathBuf, info: &SessionInfo) -> std::io::Result<Self> {
        let dir = path
            .parent()
            .ok_or_else(|| std::io::Error::other("session file path has no parent"))?;
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let tmp = dir.join(format!(".{}.tmp", info.session_id));
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec(info).map_err(std::io::Error::other)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        Ok(Self {
            path,
            session_id: info.session_id,
        })
    }

    /// Deletes the file unless another bridge has since replaced it with its own session.
    pub fn remove(&self) {
        let ours = std::fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<SessionInfo>(&b).ok())
            .is_some_and(|info| info.session_id == self.session_id);
        if !ours {
            return;
        }
        if let Err(e) = std::fs::remove_file(&self.path) {
            eprintln!("axl: cannot remove {}: {e}", self.path.display());
        }
        for companion in [
            seen_path(&self.path),
            nudged_path(&self.path, self.session_id),
            lease_cache_path(&self.path, self.session_id),
            self.path.with_extension("turn"),
            self.path.with_extension("wake.json"),
        ] {
            // Absent is the common case; a leftover is harmless, so no line for it.
            let _ = std::fs::remove_file(companion);
        }
    }
}

impl Drop for SessionFile {
    fn drop(&mut self) {
        self.remove();
    }
}
