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
    /// The harness's own id for the conversation this bridge serves, when its environment
    /// names one (Antigravity's `ANTIGRAVITY_CONVERSATION_ID` or OpenHands'
    /// `OPENHANDS_SESSION_ID`). Hooks of a process that serves several conversations pick
    /// their bridge by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session: Option<String>,
    /// The folder the bridge serves, canonicalized, for a harness whose hooks are not its
    /// descendants and pair with it by workspace (OpenHands: `hook::openhands_session`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The fleet run this bridge serves (`AXL_FLEET_RUN`): a fleet run's hooks take only the
    /// session file of their own run, never an ancestor session's (`hook::find_session`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_run: Option<String>,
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

/// `<home>/.axl/skills-mcp/<harness>`: present when this harness's last bridge saw it declare
/// the MCP Skills extension. The SessionStart hook runs before the harness negotiates, so it
/// reads this to leave those skills out of its text. `None` for a harness name that is not
/// plain letters, digits, `-` and `_`.
pub fn skills_marker_path(home: &Path, harness: &str) -> Option<PathBuf> {
    (!harness.is_empty()
        && harness
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then(|| home.join(".axl").join("skills-mcp").join(harness))
}

/// Removes the files in `<home>/.axl/sessions` named for a harness process (`<pid>.…`)
/// that is gone: they outlive a harness that was killed before its bridge could clean up.
/// `axl statusline`'s context files (`<claude-session>.ctx.json`) go once they are a day
/// old. Files of live processes, hidden temp files, other names and directories are never
/// touched. Best effort; how many files were removed.
pub fn sweep_dead(home: &Path) -> usize {
    sweep_dead_with(home, pid_alive)
}

/// [`sweep_dead`] with `alive` deciding whether a pid still runs.
pub fn sweep_dead_with(home: &Path, alive: impl Fn(u32) -> bool) -> usize {
    let dir = home.join(".axl").join("sessions");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut verdicts = std::collections::HashMap::new();
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.ends_with(CTX_SUFFIX) && !name.starts_with('.') {
            let old = entry
                .metadata()
                .ok()
                .filter(|m| m.is_file())
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > CTX_MAX_AGE);
            if old && std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
            continue;
        }
        let Some((digits, _)) = name.split_once('.') else {
            continue;
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = digits.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if *verdicts.entry(pid).or_insert_with(|| alive(pid)) {
            continue;
        }
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The name ending of `axl statusline`'s context files.
const CTX_SUFFIX: &str = ".ctx.json";
/// How long a context file is kept: long past any Stop hook that could read it fresh.
const CTX_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Whether process `pid` exists (one owned by another user counts).
pub fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists; nothing is sent.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// `<pid>.seen`: message ids the hooks already surfaced for whatever session this pid runs.
pub fn seen_path(session_file: &Path) -> PathBuf {
    session_file.with_extension("seen")
}

/// `<pid>.<session>.usage-warnings.json`: shared crossing state for hooks and bridge notices.
pub fn usage_warning_path(home: &Path, session: SessionId) -> PathBuf {
    home.join(".axl")
        .join("sessions")
        .join(format!("{session}.usage-warnings.json"))
}

/// `<pid>.<session>.nudged`: the hooks gave this session its one-time "no task" reminder.
pub fn nudged_path(session_file: &Path, session: SessionId) -> PathBuf {
    session_file.with_extension(format!("{session}.nudged"))
}

/// `<pid>.<session>.clean-push`: the worktrees (and branches) this session's pushes left
/// clean, or whose push report has not reached the server yet; work tool calls re-read them
/// (`hook::report_push`).
pub fn clean_push_path(session_file: &Path, session: SessionId) -> PathBuf {
    session_file.with_extension(format!("{session}.clean-push"))
}

/// `<clean_push>.pending-<id>`: pushes a hook read while another held the lock, parked for
/// the next hook that takes it (`hook::report_push`).
pub fn clean_push_pending_path(clean_push: &Path, id: &uuid::Uuid) -> PathBuf {
    clean_push.with_extension(format!("clean-push.pending-{id}"))
}

/// The parked files of `clean_push` (`clean_push_pending_path`), oldest first.
pub fn clean_push_pending(clean_push: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (clean_push.parent(), clean_push.file_name()) else {
        return Vec::new();
    };
    let prefix = format!("{}.pending-", name.to_string_lossy());
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| e.path())
        .collect();
    // Ids are UUIDv7: by name is by time.
    found.sort();
    found
}

/// The lock that serialises the hooks reading and writing `clean_push_path` (held, never
/// written).
pub fn clean_push_lock_path(clean_push: &Path) -> PathBuf {
    clean_push.with_extension("clean-push.lock")
}

/// `<pid>.<session>.watch-nudged`: an Antigravity hook asked this session to start its
/// `axl watch`; cleared once a watcher holds the receiver lease.
pub fn watch_nudged_path(session_file: &Path, session: SessionId) -> PathBuf {
    session_file.with_extension(format!("{session}.watch-nudged"))
}

/// `<pid>.<session>.openhands-pin`: the OpenHands conversation id whose hooks this session
/// serves. The first hook that pairs the bridge by workspace creates it (exclusively, so
/// one conversation wins); later hooks of that conversation match it by id.
pub fn openhands_pin_path(session_file: &Path, session: SessionId) -> PathBuf {
    session_file.with_extension(format!("{session}.openhands-pin"))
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

/// `<home>/.axl/sessions/<harness_pid>.<session>.wake.json`: the wake file for one session
/// of a harness process that serves several. Codex's app-server daemon is the parent of
/// every Codex bridge on the machine, so its records are kept per session.
pub fn session_wake_path(home: &Path, harness_pid: u32, session: SessionId) -> PathBuf {
    path(home, harness_pid).with_extension(format!("{session}.wake.json"))
}

/// What a wake file holds: the bridge session the hook found for this pid (so a file left
/// by a crashed session whose pid was reused is never used by another) and the channels
/// the hooks recorded for it, in the order the bridge tries them.
///
/// A file in the shape before channels (`socket`, `token`) reads as one `claude-socket`
/// record, so an upgrade needs no rewrite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WakeFile {
    pub session_id: SessionId,
    pub channels: Vec<ChannelRecord>,
}

/// One way to reach the session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ChannelRecord {
    /// Claude Code's inbox socket.
    ClaudeSocket {
        socket: PathBuf,
        /// `CLAUDE_CODE_MESSAGING_TOKEN`, when the harness exported one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// A Codex thread on an app-server.
    CodexAppServer {
        /// The Codex session id from the SessionStart payload, which is the thread id.
        thread_id: String,
        via: CodexVia,
        /// The embedding host the hook ran under (`EmbeddingHost::name`); the adapter
        /// refuses to attach under one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    /// A GitHub Copilot CLI session on the server `axl copilot` started beside the TUI
    /// (`copilot --ui-server --port <p>`).
    CopilotUi {
        /// `127.0.0.1:<port>`, from `AXL_COPILOT_SERVER`.
        address: String,
        /// Copilot's own session id (the hook payload's `sessionId`).
        session_id: String,
    },
}

impl std::fmt::Debug for ChannelRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The token never reaches a log line.
            ChannelRecord::ClaudeSocket { socket, token } => f
                .debug_struct("ClaudeSocket")
                .field("socket", socket)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .finish(),
            ChannelRecord::CodexAppServer {
                thread_id,
                via,
                host,
            } => f
                .debug_struct("CodexAppServer")
                .field("thread_id", thread_id)
                .field("via", via)
                .field("host", host)
                .finish(),
            ChannelRecord::CopilotUi {
                address,
                session_id,
            } => f
                .debug_struct("CopilotUi")
                .field("address", address)
                .field("session_id", session_id)
                .finish(),
        }
    }
}

/// How the bridge reaches a Codex app-server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CodexVia {
    /// `codex app-server proxy`, to the managed daemon's control socket.
    Proxy {},
    /// The app-server `axl codex` started (`AXL_CODEX_APP_SERVER`): `ws://` or `unix://`.
    Url(String),
}

impl WakeFile {
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            channels: Vec::new(),
        }
    }

    /// The Claude Code inbox socket record, if any.
    pub fn claude_socket(&self) -> Option<(&Path, Option<&str>)> {
        self.channels.iter().find_map(|c| match c {
            ChannelRecord::ClaudeSocket { socket, token } => {
                Some((socket.as_path(), token.as_deref()))
            }
            _ => None,
        })
    }

    /// The Codex app-server record, if any: `(thread_id, via, host)`.
    pub fn codex(&self) -> Option<(&str, &CodexVia, Option<&str>)> {
        self.channels.iter().find_map(|c| match c {
            ChannelRecord::CodexAppServer {
                thread_id,
                via,
                host,
            } => Some((thread_id.as_str(), via, host.as_deref())),
            _ => None,
        })
    }

    /// The Copilot server record, if any: `(address, copilot session id)`.
    pub fn copilot(&self) -> Option<(&str, &str)> {
        self.channels.iter().find_map(|c| match c {
            ChannelRecord::CopilotUi {
                address,
                session_id,
            } => Some((address.as_str(), session_id.as_str())),
            _ => None,
        })
    }

    /// Replaces the record of `record`'s kind (keeping every other kind), or adds it.
    pub fn put(&mut self, record: ChannelRecord) {
        let kind = std::mem::discriminant(&record);
        match self
            .channels
            .iter_mut()
            .find(|c| std::mem::discriminant(*c) == kind)
        {
            Some(c) => *c = record,
            None => self.channels.push(record),
        }
    }
}

impl<'de> Deserialize<'de> for WakeFile {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Union {
                session_id: SessionId,
                channels: Vec<serde_json::Value>,
            },
            Legacy {
                session_id: SessionId,
                socket: PathBuf,
                #[serde(default)]
                token: Option<String>,
            },
        }
        Ok(match Raw::deserialize(d)? {
            // A record of a kind this axl does not know (written by a newer one) is skipped.
            Raw::Union {
                session_id,
                channels,
            } => WakeFile {
                session_id,
                channels: channels
                    .into_iter()
                    .filter_map(|c| serde_json::from_value(c).ok())
                    .collect(),
            },
            Raw::Legacy {
                session_id,
                socket,
                token,
            } => WakeFile {
                session_id,
                channels: vec![ChannelRecord::ClaudeSocket { socket, token }],
            },
        })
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

/// `<home>/.axl/sessions/<harness_pid>.rewake.json`: what `axl hook rewake` found about this
/// pid's Claude Agent SDK host. The bridge reports `claude-monitor` only while it says
/// `armed` for the bridge's own session.
pub fn rewake_path(home: &Path, harness_pid: u32) -> PathBuf {
    path(home, harness_pid).with_extension("rewake.json")
}

/// `<pid>.rewake.waiter`: the newest rewake waiter's claim, `<token> <waiter pid>`. A waiter
/// whose token is no longer in it has been replaced and stands down.
pub fn rewake_waiter_path(home: &Path, harness_pid: u32) -> PathBuf {
    path(home, harness_pid).with_extension("rewake.waiter")
}

/// `<pid>.rewake.wake`: a wake the bridge handed to the rewake waiter (`HandoffWake`).
pub fn rewake_wake_path(home: &Path, harness_pid: u32) -> PathBuf {
    path(home, harness_pid).with_extension("rewake.wake")
}

/// `<pid>.rewoken`: message ids a rewake already woke the session for. Kept apart from
/// `<pid>.seen`, so the prompt hooks still show them (delivery is at least once).
pub fn rewoken_path(session_file: &Path) -> PathBuf {
    session_file.with_extension("rewoken")
}

/// `<pid>.<session>.asked`: when the AskUserQuestion drain last denied a question.
pub fn asked_path(session_file: &Path, session: SessionId) -> PathBuf {
    session_file.with_extension(format!("{session}.asked"))
}

/// What `<pid>.rewake.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewakeFile {
    pub session_id: SessionId,
    /// The SDK host, as `axl status` names it: `Conductor`, `T3 Code` or `Agent SDK host`.
    pub host: String,
    /// The Claude Code version the probe found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Whether the waiter runs: the version gate passed and no inbox socket is live.
    pub armed: bool,
    /// Why it is not armed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When an armed record stops counting (Unix seconds): the waiter's own deadline plus a
    /// minute. Each stop's waiter writes a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix: Option<u64>,
}

impl RewakeFile {
    /// Whether a waiter serves `session` at `now_unix`: armed for it and not expired. An
    /// armed record without an expiry does not count (fail closed).
    pub fn live_for(&self, session: SessionId, now_unix: u64) -> bool {
        self.session_id == session && self.armed && self.expires_unix.is_some_and(|e| e > now_unix)
    }
}

/// The current time in Unix seconds.
pub fn now_unix() -> u64 {
    u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0)
}

/// What `<pid>.rewake.wake` holds: one wake's text for the bridge's session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffWake {
    pub session_id: SessionId,
    pub text: String,
}

/// Replaces the private file at `path` (mode 0600, parent directory 0700) with `value` as
/// JSON, atomically.
pub fn write_private_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("path has no parent"))?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("path has no name"))?
        .to_string_lossy();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(value).map_err(std::io::Error::other)?)?;
    drop(file);
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The JSON file at `path`; missing, unreadable or malformed is `None`.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Takes the handoff wake at `path`: renames it away first, so of two takers only one gets
/// it, then reads and deletes it. A file for another session is left untouched and not
/// returned.
pub fn take_handoff(path: &Path, session: SessionId) -> Option<HandoffWake> {
    let wake: HandoffWake = read_json(path)?;
    if wake.session_id != session {
        return None;
    }
    let claimed = path.with_extension(format!(
        "wake.{}.{}.taken",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    std::fs::rename(path, &claimed).ok()?;
    let taken: Option<HandoffWake> = read_json(&claimed);
    let _ = std::fs::remove_file(&claimed);
    taken.filter(|w| w.session_id == session)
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
        // Named after this session, so it is ours whoever holds the pid's session file.
        let _ = std::fs::remove_file(
            self.path
                .with_extension(format!("{}.wake.json", self.session_id)),
        );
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
            clean_push_path(&self.path, self.session_id),
            clean_push_lock_path(&clean_push_path(&self.path, self.session_id)),
            nudged_path(&self.path, self.session_id),
            watch_nudged_path(&self.path, self.session_id),
            lease_cache_path(&self.path, self.session_id),
            openhands_pin_path(&self.path, self.session_id),
            self.path.with_extension("turn"),
            // `axl statusline`'s rate-limit reading for this harness.
            self.path.with_extension("limits"),
            self.path.with_extension("pane.json"),
            self.path.with_extension("wake.json"),
            self.path.with_extension("rewake.json"),
            self.path.with_extension("rewake.waiter"),
            self.path.with_extension("rewake.wake"),
            rewoken_path(&self.path),
            // `axl watch`'s cursor (the newest mail its watchers accounted for).
            self.path.with_extension("watch_cursor"),
            asked_path(&self.path, self.session_id),
        ] {
            // Absent is the common case; a leftover is harmless, so no line for it.
            let _ = std::fs::remove_file(companion);
        }
        for parked in clean_push_pending(&clean_push_path(&self.path, self.session_id)) {
            let _ = std::fs::remove_file(parked);
        }
    }
}

impl Drop for SessionFile {
    fn drop(&mut self) {
        self.remove();
    }
}
