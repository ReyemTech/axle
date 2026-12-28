//! The bridge switches to a newly installed `axl` in place.
//!
//! A harness spawns `axl bridge` once per session and keeps its stdin and stdout as the MCP
//! channel, so an `axl upgrade` used to leave every running session on the old binary until
//! the human restarted it. Instead the bridge watches the file it was started from and,
//! once a different version is installed there, replaces itself with `execv`: the process
//! id, stdin and stdout stay, so the harness keeps its MCP session.
//!
//! - **Detect** ([`examine`]): every [`POLL`] the launch path (argv\[0\], looked up in
//!   `PATH` the way the harness did) is compared with the real path, inode and mtime seen at
//!   start. A changed file younger than [`MIN_AGE`], or one whose `--version` fails or takes
//!   longer than [`VERSION_TIMEOUT`], is an install still in progress: looked at again on the
//!   next poll. Only a `--version` other than this binary's starts a switch.
//! - **Safe point**: stdin is read by this module's own reader ([`StdioTransport`]), so the
//!   switch pauses it, which holds new requests in the pipe, and waits up to [`HOLD`] until
//!   no MCP request is in flight, no reply is being written and no wake or reset is being
//!   delivered. Busy past that, it lets the requests through and tries again next poll.
//! - **Hand-over** ([`Resume`]): a 0600 file `<axl home>/sessions/<pid>.resume.json` keeps
//!   what the new process cannot learn again (the client's `initialize`, the negotiated
//!   protocol, the Axle session and its identity, the mapped chats, any unfinished input
//!   line); then `execv` with [`RESUME_ENV`] naming it.
//! - **Resume**: the new process loads and deletes the file, answers a replayed
//!   `initialize` to itself (the client sent it to the old process and will not again),
//!   heartbeats as the same Axle session, and tells the client
//!   `notifications/tools/list_changed`. An unusable file still resumes, with a default
//!   `initialize` and a new session, so the pipe keeps working.
//! - **Children**: just before the exec, the wake adapter stops the child processes it holds
//!   (Codex's `app-server proxy`), within [`STOP_CHILDREN`]; a pid not reaped by then is
//!   carried in the resume file, and the new process reaps it ([`reap`]). Neither step can
//!   hold up the switch.
//! - **Fail-safe**: an exec that fails leaves the old binary serving (logged once); at most
//!   one switch per [`COOLDOWN`]; `AXL_BRIDGE_AUTO_REEXEC=off` turns all of it off.

use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use rmcp::RoleServer;
use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::Transport;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::Bridge;
use crate::domain::SessionId;

/// Turns the switch off when `off` (also `0`, `false`, `no`).
pub const AUTO_ENV: &str = "AXL_BRIDGE_AUTO_REEXEC";
/// Overrides [`POLL`], in milliseconds. For tests and tuning only.
pub const POLL_ENV: &str = "AXL_BRIDGE_REEXEC_POLL_MS";
/// Overrides [`MIN_AGE`], in milliseconds. For tests only.
pub const MIN_AGE_ENV: &str = "AXL_BRIDGE_REEXEC_MIN_AGE_MS";
/// Set on the new process: the resume file the old one left.
pub const RESUME_ENV: &str = "AXL_BRIDGE_RESUME";

/// How often the launch path is looked at.
pub const POLL: Duration = Duration::from_secs(60);
/// A changed file younger than this may still be being written.
pub const MIN_AGE: Duration = Duration::from_secs(3);
/// The longest the new binary's `--version` may take.
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(2);
/// The longest new requests are held while the bridge waits for a safe point.
pub const HOLD: Duration = Duration::from_secs(10);
/// The longest the wake adapter's children may take to stop before the exec.
pub const STOP_CHILDREN: Duration = Duration::from_secs(3);
/// When the new process kills a handed-over child that has not exited yet.
const KILL_AFTER: Duration = Duration::from_secs(5);
/// How long the new process keeps trying to reap a child the old one could not.
const REAP_FOR: Duration = Duration::from_secs(30);
/// At most one switch per process in this time.
pub const COOLDOWN: Duration = Duration::from_secs(10 * 60);
/// The resume file's format; another one is not read.
pub const RESUME_FORMAT: u32 = 1;
/// A longer unfinished input line is dropped, as rmcp's own stdio transport does.
const MAX_LINE: usize = 16 * 1024 * 1024;
/// The id of the replayed `initialize`, whose answer never reaches the client.
const REPLAY_ID: &str = "axl-bridge-resume-initialize";

/// Whether the switch is on, given `AXL_BRIDGE_AUTO_REEXEC`.
pub fn enabled(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("off" | "0" | "false" | "no")
    )
}

/// A duration override in milliseconds, else `default`.
pub fn millis(value: Option<&str>, default: Duration) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(default, Duration::from_millis)
}

// ---------------------------------------------------------------- detection

/// The executable the harness started: `argv0` itself when it names a path (relative to
/// `cwd`), else the first executable file of that name in `path_env`.
pub fn launch_path(argv0: &OsStr, path_env: Option<&OsStr>, cwd: &Path) -> Option<PathBuf> {
    let name = Path::new(argv0);
    if argv0.is_empty() {
        return None;
    }
    if name.components().count() > 1 || argv0.as_encoded_bytes().contains(&b'/') {
        return Some(cwd.join(name));
    }
    std::env::split_paths(path_env?)
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                cwd.to_path_buf()
            } else {
                dir
            }
        })
        .map(|dir| dir.join(name))
        .find(|p| is_executable(p))
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// What the launch path points at: the file behind every symlink, and its identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub real: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub mtime: SystemTime,
}

impl Snapshot {
    pub fn of(path: &Path) -> io::Result<Self> {
        let real = std::fs::canonicalize(path)?;
        let meta = std::fs::metadata(&real)?;
        Ok(Self {
            real,
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.modified()?,
        })
    }
}

/// The version in `axl --version`'s output (`axl 0.1.16` → `0.1.16`).
pub fn parse_version(stdout: &str) -> Option<String> {
    let token = stdout.lines().next()?.split_whitespace().last()?;
    let v = token.trim_start_matches('v');
    (!v.is_empty() && v.starts_with(|c: char| c.is_ascii_digit())).then(|| v.to_string())
}

/// `<path> --version`, within `timeout`; `None` when it fails, says nothing usable or is
/// too slow.
pub async fn probe_version(path: &Path, timeout: Duration) -> Option<String> {
    let mut cmd = tokio::process::Command::new(path);
    cmd.arg("--version")
        .env_remove(RESUME_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_version(&String::from_utf8_lossy(&out.stdout))
}

/// What one look at the launch path found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// The same file as before, or none at all (an install in progress).
    Unchanged,
    /// Changed, but too new, or its `--version` failed: looked at again later.
    Settling,
    /// Another file with this binary's own version: the new baseline.
    SameVersion(Snapshot),
    /// Another version: switch to it.
    Newer { snapshot: Snapshot, version: String },
}

/// Compares the launch `path` with `baseline` at `now`, running `version` (the binary's
/// `--version`) only for a changed file old enough to be complete.
pub async fn examine<F, Fut>(
    path: &Path,
    baseline: &Snapshot,
    now: SystemTime,
    min_age: Duration,
    current: &str,
    version: F,
) -> Seen
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let Ok(snapshot) = Snapshot::of(path) else {
        return Seen::Unchanged;
    };
    if snapshot == *baseline {
        return Seen::Unchanged;
    }
    let age = now.duration_since(snapshot.mtime).unwrap_or(Duration::ZERO);
    if age < min_age {
        return Seen::Settling;
    }
    match version(path.to_path_buf()).await {
        None => Seen::Settling,
        Some(v) if v == current => Seen::SameVersion(snapshot),
        Some(version) => Seen::Newer { snapshot, version },
    }
}

// ---------------------------------------------------------------- the resume file

/// Who the bridge is to the server, as the old process resolved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub host: String,
    pub harness: String,
    pub project_key: Option<String>,
    pub folder: Option<String>,
    pub server_url: String,
    pub server: String,
    pub scope: Option<String>,
}

/// What the old process hands the new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    pub format: u32,
    /// The process both run as: a file for another pid is not this process's.
    pub pid: u32,
    pub from_version: String,
    pub to_version: String,
    /// When the switch happened (Unix seconds): the new process keeps the cooldown.
    pub at: u64,
    /// The client's `initialize` params, exactly as sent.
    pub initialize: Option<Value>,
    /// The protocol version the old process answered with.
    pub protocol_version: Option<String>,
    /// The Axle session the bridge registered.
    pub session_id: SessionId,
    pub identity: Identity,
    /// OpenCode's chat sessions this process mapped, each with how long ago it was last
    /// active, so an idle chat stays idle.
    #[serde(default)]
    pub chats: Vec<ResumedChat>,
    /// Input read from stdin that did not end in a newline yet (base64).
    #[serde(default)]
    pub pending_input: String,
    /// Wakes and resets taken off a stream during the switch, for the new process.
    #[serde(default)]
    pub deferred: Vec<Deferred>,
    /// When the wake listeners stopped reading (Unix milliseconds): the new process asks the
    /// server to replay what was published since, less what is in `seen`.
    #[serde(default)]
    pub listeners_stopped_ms: Option<u64>,
    /// The ids of the wakes and resets the old process recently took off its streams.
    #[serde(default)]
    pub seen: Vec<String>,
    /// Each session's wake lanes' book ([`WakeBook`]).
    #[serde(default)]
    pub wake_books: Vec<(SessionId, WakeBook)>,
    /// Children the old process stopped but could not reap before the exec: still this
    /// process's, so the new image reaps them.
    #[serde(default)]
    pub children: Vec<u32>,
}

/// One mapped OpenCode chat across a switch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumedChat {
    pub session: SessionId,
    pub native: String,
    /// How long before the switch the chat was last active (milliseconds); `None` when
    /// this process never saw it active.
    pub idle_ms: Option<u64>,
    pub registered: bool,
}

impl Resume {
    pub fn pending_input(&self) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.pending_input)
            .unwrap_or_default()
    }
}

/// `<home>/.axl/sessions/<pid>.resume.json`, next to the session files.
pub fn resume_path(home: &Path, pid: u32) -> PathBuf {
    super::session_file::path(home, pid).with_extension("resume.json")
}

/// The resume file `value` (of [`RESUME_ENV`]) names, when it is this process's
/// (`<pid>.resume.json`): a variable inherited from another bridge names another pid.
pub fn resume_target(value: Option<&str>, pid: u32) -> Option<PathBuf> {
    let path = PathBuf::from(value?.trim());
    let name = path.file_name()?.to_str()?;
    (name == format!("{pid}.resume.json")).then_some(path)
}

/// Reads and removes the resume file at `path`; an error says why it cannot be used.
pub fn load(path: &Path, pid: u32) -> Result<Resume, String> {
    let read = std::fs::read(path);
    let _ = std::fs::remove_file(path);
    let bytes = read.map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("unreadable resume file: {e}"))?;
    let format = value.get("format").and_then(Value::as_u64);
    if format != Some(u64::from(RESUME_FORMAT)) {
        return Err(format!(
            "resume file format {format:?}, expected {RESUME_FORMAT}"
        ));
    }
    let resume: Resume =
        serde_json::from_value(value).map_err(|e| format!("unreadable resume file: {e}"))?;
    if resume.pid != pid {
        return Err(format!(
            "resume file is for pid {}, this is {pid}",
            resume.pid
        ));
    }
    Ok(resume)
}

/// How this process starts: fresh, or resuming after a switch.
#[derive(Debug, Clone)]
pub enum Start {
    Fresh,
    /// The old process's hand-over.
    Resumed(Box<Resume>),
    /// A switch happened, but its file cannot be used (why): serve with defaults.
    ResumedBlind(String),
}

impl Start {
    /// From `AXL_BRIDGE_RESUME` and this pid; logs what it finds.
    pub fn detect(value: Option<&str>, pid: u32) -> Self {
        let Some(path) = resume_target(value, pid) else {
            return Self::Fresh;
        };
        match load(&path, pid) {
            Ok(r) => {
                eprintln!(
                    "axl: bridge switched in place from {} to {}",
                    r.from_version,
                    env!("CARGO_PKG_VERSION")
                );
                Self::Resumed(Box::new(r))
            }
            Err(why) => {
                eprintln!("axl: bridge switched in place, but {why}; serving with defaults");
                Self::ResumedBlind(why)
            }
        }
    }

    pub fn resumed(&self) -> Option<&Resume> {
        match self {
            Self::Resumed(r) => Some(r),
            _ => None,
        }
    }

    pub fn is_switch(&self) -> bool {
        !matches!(self, Self::Fresh)
    }
}

// ---------------------------------------------------------------- the stdio transport

/// The stdin reader's state, behind the lock it holds while it reads.
#[derive(Default)]
struct ReaderState {
    /// Read but not yet a whole line.
    partial: Vec<u8>,
    /// Dropping the rest of an over-long line.
    discarding: bool,
}

/// What the transport and the switch share: what is in flight on the MCP channel.
pub struct Shared {
    reader: StdMutex<ReaderState>,
    /// Set by a pending switch: nothing more is read. Checked before the reader takes its
    /// lock, so the switch is not starved by a reader that keeps taking it.
    paused: AtomicBool,
    /// Whole lines read but not yet taken by the MCP service.
    queued: AtomicUsize,
    /// Replies being written.
    writes: AtomicUsize,
    /// Ids (as JSON) of client requests not yet answered.
    in_flight: StdMutex<HashSet<String>>,
    init: StdMutex<InitState>,
    out: tokio::sync::Mutex<tokio::io::Stdout>,
}

#[derive(Default)]
struct InitState {
    /// The id of the client's `initialize`, until it is answered.
    id: Option<String>,
    params: Option<Value>,
    protocol: Option<String>,
}

fn lock<T>(m: &StdMutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new() -> Self {
        Self {
            reader: StdMutex::new(ReaderState::default()),
            paused: AtomicBool::new(false),
            queued: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            in_flight: StdMutex::new(HashSet::new()),
            init: StdMutex::new(InitState::default()),
            out: tokio::sync::Mutex::new(tokio::io::stdout()),
        }
    }

    /// Stops reading stdin; returns once the reader is between reads.
    fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        // The reader finishes the read it is in, if any, and takes the lock no more.
        drop(lock(&self.reader));
    }

    fn unpause(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    /// Nothing read and unhandled, nothing unanswered, nothing being written.
    fn idle(&self) -> bool {
        self.queued.load(Ordering::SeqCst) == 0
            && self.writes.load(Ordering::SeqCst) == 0
            && lock(&self.in_flight).is_empty()
    }

    fn partial(&self) -> Vec<u8> {
        lock(&self.reader).partial.clone()
    }

    /// The client's `initialize` params and the protocol version answered.
    fn initialize(&self) -> (Option<Value>, Option<String>) {
        let init = lock(&self.init);
        (init.params.clone(), init.protocol.clone())
    }

    /// Bookkeeping for one message from the client.
    fn incoming(&self, msg: &Value) {
        let id = msg.get("id").map(Value::to_string);
        let method = msg.get("method").and_then(Value::as_str);
        match (method, id) {
            (Some("initialize"), Some(id)) => {
                let mut init = lock(&self.init);
                init.id = Some(id.clone());
                init.params = msg.get("params").cloned();
                lock(&self.in_flight).insert(id);
            }
            (Some(_), Some(id)) => {
                lock(&self.in_flight).insert(id);
            }
            (Some("notifications/cancelled"), None) => {
                // A cancelled request may never be answered.
                if let Some(id) = msg.pointer("/params/requestId") {
                    lock(&self.in_flight).remove(&id.to_string());
                }
            }
            _ => {}
        }
    }

    /// Writes one message to stdout, unless it answers the replayed `initialize`.
    async fn write(&self, msg: Value) -> io::Result<()> {
        let reply_to = (msg.get("method").is_none())
            .then(|| msg.get("id").map(Value::to_string))
            .flatten();
        if let Some(id) = &reply_to {
            let mut init = lock(&self.init);
            if init.id.as_deref() == Some(id.as_str()) {
                init.id = None;
                init.protocol = msg
                    .pointer("/result/protocolVersion")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        }
        let replayed = reply_to.as_deref() == Some(&*Value::from(REPLAY_ID).to_string());
        if !replayed {
            let mut line = serde_json::to_vec(&msg).map_err(io::Error::other)?;
            line.push(b'\n');
            let mut out = self.out.lock().await;
            out.write_all(&line).await?;
            out.flush().await?;
        }
        if let Some(id) = reply_to {
            lock(&self.in_flight).remove(&id);
        }
        Ok(())
    }
}

/// The bridge's stdio MCP transport: stdin through [`Shared`]'s reader thread, stdout
/// written in whole lines, both counted so a switch can find a safe point.
pub struct StdioTransport {
    shared: Arc<Shared>,
    lines: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    /// Lines handed to the service before any from stdin (the replayed `initialize`).
    replay: VecDeque<Vec<u8>>,
}

impl StdioTransport {
    /// Starts reading stdin. A switch replays `initialize` (the resume file's, else a
    /// default one) and the unfinished line the old process had read.
    pub fn start(start: &Start) -> (Self, Arc<Shared>) {
        let shared = Arc::new(Shared::new());
        let mut replay = VecDeque::new();
        if start.is_switch() {
            let resume = start.resumed();
            let params = resume
                .and_then(|r| r.initialize.clone())
                .unwrap_or_else(default_initialize);
            for msg in [
                json!({"jsonrpc": "2.0", "id": REPLAY_ID, "method": "initialize", "params": params}),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            ] {
                replay.push_back(msg.to_string().into_bytes());
            }
            if let Some(r) = resume {
                let mut init = lock(&shared.init);
                init.params = r.initialize.clone();
                init.protocol = r.protocol_version.clone();
                lock(&shared.reader).partial = r.pending_input();
            }
        }
        let (tx, lines) = tokio::sync::mpsc::unbounded_channel();
        let reader = shared.clone();
        std::thread::Builder::new()
            .name("axl-bridge-stdin".into())
            .spawn(move || read_stdin(&reader, &tx))
            .ok();
        (
            Self {
                shared: shared.clone(),
                lines,
                replay,
            },
            shared,
        )
    }
}

/// What a resumed bridge answers `initialize` for when the old one's is lost.
fn default_initialize() -> Value {
    json!({
        "protocolVersion": rmcp::model::ProtocolVersion::LATEST,
        "capabilities": {},
        "clientInfo": {"name": "unknown", "version": "0"},
    })
}

/// Reads stdin into whole lines until it closes. Reads happen under the reader lock, so a
/// switch that takes it knows every byte read is in a line sent on or in `partial`.
fn read_stdin(shared: &Shared, tx: &tokio::sync::mpsc::UnboundedSender<Vec<u8>>) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if shared.paused.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let mut state = lock(&shared.reader);
        if shared.paused.load(Ordering::SeqCst) {
            continue;
        }
        let mut pfd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; a 50 ms timeout keeps the lock free for a switch.
        let ready = unsafe { libc::poll(&raw mut pfd, 1, 50) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if ready == 0 {
            continue;
        }
        // SAFETY: reads at most `buf.len()` bytes into `buf`.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if matches!(
                e.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            return;
        }
        if n == 0 {
            return;
        }
        let n = usize::try_from(n).unwrap_or(0);
        state.partial.extend_from_slice(&buf[..n]);
        while let Some(end) = state.partial.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = state.partial.drain(..=end).collect();
            if std::mem::take(&mut state.discarding) {
                continue;
            }
            shared.queued.fetch_add(1, Ordering::SeqCst);
            if tx.send(line).is_err() {
                return;
            }
        }
        if state.partial.len() > MAX_LINE {
            state.partial.clear();
            state.discarding = true;
        }
    }
}

/// One line as a message: `None` for one to skip (blank, not JSON, an unknown
/// notification); `Some(Err)` for JSON that is not a message, which earns an error reply.
fn parse_line(line: &[u8]) -> Option<Result<(Value, RxJsonRpcMessage<RoleServer>), ()>> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
    if line.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let value: Value = serde_json::from_slice(line).ok()?;
    match serde_json::from_value::<RxJsonRpcMessage<RoleServer>>(value.clone()) {
        Ok(msg) => Some(Ok((value, msg))),
        // A notification nothing here knows: ignored, as the MCP SDKs do.
        Err(_) if value.get("method").is_some() && value.get("id").is_none() => None,
        Err(_) => Some(Err(())),
    }
}

impl Transport<RoleServer> for StdioTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let shared = self.shared.clone();
        shared.writes.fetch_add(1, Ordering::SeqCst);
        async move {
            let written = match serde_json::to_value(&item) {
                Ok(msg) => shared.write(msg).await,
                Err(e) => Err(io::Error::other(e)),
            };
            shared.writes.fetch_sub(1, Ordering::SeqCst);
            written
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        loop {
            let (line, from_stdin) = match self.replay.pop_front() {
                Some(line) => (line, false),
                None => (self.lines.recv().await?, true),
            };
            let parsed = parse_line(&line);
            if let Some(Ok((value, _))) = &parsed {
                self.shared.incoming(value);
            }
            // Counted out only now that it is in flight (or done with).
            if from_stdin {
                self.shared.queued.fetch_sub(1, Ordering::SeqCst);
            }
            match parsed {
                None => {}
                Some(Ok((_, msg))) => return Some(msg),
                Some(Err(())) => {
                    let shared = self.shared.clone();
                    shared.writes.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": null,
                            "error": {"code": -32600, "message": "Invalid request"},
                        });
                        let _ = shared.write(reply).await;
                        shared.writes.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

// ---------------------------------------------------------------- the switch

/// What a wake listener took off its stream while a switch was under way: delivered by
/// whichever process runs next (this one if the exec fails, else the new one, through the
/// resume file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deferred {
    pub session: SessionId,
    pub kind: DeferredKind,
    /// The event's data, as the stream sent it.
    pub data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferredKind {
    Wake,
    Reset,
}

/// The gate between wake and reset delivery and a switch. Work is admitted (and counted
/// until done) only while no switch is under way; once one starts, new work is deferred,
/// never started, and the wake listeners stop reading their streams, so nothing is taken
/// that the exec could cut off. Cheap to clone.
#[derive(Clone)]
pub struct Busy(Arc<BusyInner>);

/// A session's wake lanes' memory of ids, which an in-place switch carries over: a later
/// `WakeCancelled` must still find a delivery that may have left a prompt queued, and a
/// wake that arrives after its cancel must still be dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeBook {
    /// Delivered wakes whose cancel would still need the adapter's cleanup.
    #[serde(default)]
    pub settled_cleanup: Vec<String>,
    /// Cancels that arrived before their wake.
    #[serde(default)]
    pub cancelled: Vec<String>,
    /// The last position the session's stream reached (a `Cursor` event's `at`, Unix
    /// milliseconds by the server's clock): the next process asks to replay from it.
    #[serde(default)]
    pub cursor: Option<u64>,
    /// The earliest position of a reconcile not settled yet (held mail, failed requests):
    /// the next process reconciles from no later than it.
    #[serde(default)]
    pub unsettled: Option<u64>,
}

/// Reads a session's current [`WakeBook`].
pub type WakeBookReader = Arc<dyn Fn() -> WakeBook + Send + Sync>;

struct BusyInner {
    state: StdMutex<BusyState>,
    /// Each session's wake lanes, to read their books at a switch.
    books: StdMutex<std::collections::HashMap<SessionId, WakeBookReader>>,
    /// Books from the process before this one, until each session's lanes take theirs.
    restored_books: StdMutex<std::collections::HashMap<SessionId, WakeBook>>,
    /// Mirrors `BusyState::switching`, for the listeners to wait on.
    switching: tokio::sync::watch::Sender<bool>,
    /// Wake listeners reading their stream now.
    readers: AtomicUsize,
}

#[derive(Default)]
struct BusyState {
    /// Admitted work not done yet.
    count: usize,
    switching: bool,
    deferred: Vec<Deferred>,
    /// When the listeners last stopped for a switch: each session's next stream asks for
    /// a replay since then (once).
    replay_from: Option<SystemTime>,
    replayed: HashSet<SessionId>,
    /// Each session's last stream position (`Cursor`), by the server's clock.
    cursors: std::collections::HashMap<SessionId, u64>,
    /// When the process before this one stopped its listeners (Unix ms), after an in-place
    /// switch: each session's stream reconciles its mail once ([`Busy::reconcile_for`]).
    reconcile_switch: Option<u64>,
    /// Sessions whose switch reconcile is done.
    reconciled: HashSet<SessionId>,
    /// Sessions whose stream ended: the next one reconciles from its last position, else
    /// from when it opened (the server's clock, from its `Date`; a replay never uses it).
    reconnected: std::collections::HashMap<SessionId, u64>,
    /// When a session's stream first ended (not for a switch) since its last replay: a
    /// reconnect soon after replays the gap from the session's last position.
    dropped: std::collections::HashMap<SessionId, SystemTime>,
    /// Each session's latest reconcile: an older one still retrying gives way to it.
    reconcile_gen: std::collections::HashMap<SessionId, u64>,
    /// The earliest position of a session's reconcile not settled yet (held mail, a failed
    /// request): a later reconcile asks from no later than it, so held mail stays in reach.
    unsettled: std::collections::HashMap<SessionId, u64>,
    /// Sessions with a reconcile that started asking and has not settled (or whose unsettled
    /// position came across a switch): the next reconcile is [`Reconcile::carried`], even
    /// when its own position is the same.
    asking: HashSet<SessionId>,
    /// Wake and reset ids taken off a stream recently, newest last.
    seen: VecDeque<(SystemTime, String)>,
    /// The ids in `seen`, to look them up.
    seen_set: HashSet<String>,
}

/// How long a seen wake or reset id is remembered: as long as a replay usually reaches back
/// (a stream's position is at most `CURSOR_EVERY` old when it stops, plus the switch, and a
/// window replays at most 10 minutes), plus a minute. Ids are dropped by age only, never to
/// make room.
const SEEN_KEEP: Duration = Duration::from_secs(11 * 60);
/// Added to a window replay (no stream position known), which the server counts back from
/// when it reads the request: generous, for a slow request and clocks that differ.
const REPLAY_SLACK: Duration = Duration::from_secs(60);
/// How soon after a stream ended a reconnect still replays the gap: a wake reservation's
/// life. An older wake has been queued again for another session already.
const RECONNECT_REPLAY: Duration = Duration::from_secs(2 * 60);

/// How far back of a stream's last position a reconcile asks about mail (an id made from
/// that time): wide enough for clocks that differ and a position up to `CURSOR_EVERY` old.
pub const RECONCILE_LOOKBACK: Duration = Duration::from_secs(10 * 60);

/// A durable reconcile a stream owes once its first `Cursor` arrives: the server is asked
/// (`POST /v1/wake/pending`) whether mail sent since `from_ms` would wake the session, since
/// events are only hints and one may have been missed across a switch or a reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconcile {
    /// The stream position to reconcile from (server Unix ms); the request's `after` is
    /// [`Reconcile::after`].
    pub from_ms: u64,
    /// The id of the mail wake it may queue: one per switch or position, so it runs once.
    pub id: String,
    /// Carried from an earlier reconcile that had not settled (its mail still held when the
    /// stream reconnected): `from_ms` is that earlier boundary, and a covering mail wake
    /// does not narrow the question past it, or the held mail would be dropped.
    pub carried: bool,
}

impl Reconcile {
    /// The message id the server counts mail after: a UUIDv7 for `from_ms` less
    /// [`RECONCILE_LOOKBACK`], with no random bits, so it sorts before any message of that
    /// millisecond and names none.
    pub fn after(&self) -> uuid::Uuid {
        let back = u64::try_from(RECONCILE_LOOKBACK.as_millis()).unwrap_or(u64::MAX);
        id_at(self.from_ms.saturating_sub(back))
    }
}

/// A UUIDv7 for `ms` (Unix milliseconds) with no random bits: it sorts before any message
/// id of that millisecond and names none, so the server reads it as that time.
pub fn id_at(ms: u64) -> uuid::Uuid {
    uuid::Builder::from_unix_timestamp_millis(ms, &[0; 10]).into_uuid()
}

/// What a stream asks the server to replay after a switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replay {
    /// From the session's last stream position (`replay_from`, server Unix ms).
    From(u64),
    /// No position known: this many milliseconds back from when the server reads the
    /// request (`replay_ms`).
    Window(u64),
}

impl Default for Busy {
    fn default() -> Self {
        Self(Arc::new(BusyInner {
            state: StdMutex::new(BusyState::default()),
            switching: tokio::sync::watch::channel(false).0,
            readers: AtomicUsize::new(0),
            books: StdMutex::default(),
            restored_books: StdMutex::default(),
        }))
    }
}

impl Busy {
    /// Admits one wake or reset for delivery, with the guard it holds until done; `None`
    /// when a switch is under way, in which case it is kept for the next process.
    pub fn admit(
        &self,
        session: SessionId,
        kind: DeferredKind,
        data: String,
    ) -> Option<(String, BusyGuard)> {
        let mut state = lock(&self.0.state);
        if state.switching {
            state.deferred.push(Deferred {
                session,
                kind,
                data,
            });
            return None;
        }
        state.count += 1;
        Some((data, BusyGuard(self.0.clone())))
    }

    /// Counts work that must finish in this process even during a switch (a late wake
    /// cancellation's external cleanup): it cannot be deferred, so an exec waits for it.
    pub fn hold(&self) -> BusyGuard {
        lock(&self.0.state).count += 1;
        BusyGuard(self.0.clone())
    }

    /// No admitted work is unfinished.
    pub fn idle(&self) -> bool {
        lock(&self.0.state).count == 0
    }

    /// Starts a switch if nothing admitted is unfinished; whether it did. From now on new
    /// work is deferred and the listeners stop reading.
    pub fn begin_switch(&self) -> bool {
        let mut state = lock(&self.0.state);
        if state.count > 0 {
            return false;
        }
        state.switching = true;
        // Anything published from now until a listener reads again is replayed for it.
        state.replay_from = Some(SystemTime::now());
        state.replayed.clear();
        self.0.switching.send_replace(true);
        true
    }

    /// When the listeners last stopped for a switch.
    pub fn replay_from(&self) -> Option<SystemTime> {
        lock(&self.0.state).replay_from
    }

    /// The replay `session`'s next stream asks for, until a stream that asked for it
    /// received the whole replay (its `ReplayDone`, or `ReplayGone`; [`Busy::replayed`]).
    ///
    /// After the listeners stopped for a switch: from the session's last stream position
    /// when it has one, which no request latency moves; otherwise a window back to when the
    /// listeners stopped, plus a generous `REPLAY_SLACK`. After a plain reconnect within
    /// `RECONNECT_REPLAY` of the stream ending: from its last position, if it has one.
    pub fn replay_for(&self, session: SessionId) -> Option<Replay> {
        let mut state = lock(&self.0.state);
        if let Some(from) = state.replay_from
            && !state.replayed.contains(&session)
        {
            if let Some(at) = state.cursors.get(&session) {
                return Some(Replay::From(*at));
            }
            let gap = from.elapsed().unwrap_or(Duration::ZERO) + REPLAY_SLACK;
            return Some(Replay::Window(
                u64::try_from(gap.as_millis()).unwrap_or(u64::MAX),
            ));
        }
        let dropped = *state.dropped.get(&session)?;
        let at = state.cursors.get(&session).copied();
        match at {
            Some(at) if dropped.elapsed().unwrap_or(Duration::ZERO) <= RECONNECT_REPLAY => {
                Some(Replay::From(at))
            }
            // Too long ago, or no position: the reconcile covers mail, nothing is replayed.
            _ => {
                state.dropped.remove(&session);
                None
            }
        }
    }

    /// `session`'s stream ended, not for a switch: a reconnect soon after replays the gap
    /// ([`Busy::replay_for`]). Streams that keep ending before their replay is done keep
    /// the first time, so the gap they replay stays bounded.
    pub fn stream_ended(&self, session: SessionId) {
        lock(&self.0.state)
            .dropped
            .entry(session)
            .or_insert_with(SystemTime::now);
    }

    /// `session`'s stream reached the server's position `at` (a `Cursor` event).
    pub fn cursor(&self, session: SessionId, at: u64) {
        lock(&self.0.state).cursors.insert(session, at);
    }

    /// The reconcile `session`'s next stream owes, if any: once after an in-place switch
    /// (from its last position, else from the start: no server position is known), and
    /// after a stream
    /// that had reached a position ended (from that position). `None` otherwise.
    pub fn reconcile_for(&self, session: SessionId) -> Option<Reconcile> {
        let state = lock(&self.0.state);
        let at = state.cursors.get(&session).copied();
        let earliest = |from: u64| state.unsettled.get(&session).map_or(from, |u| from.min(*u));
        let carried = state.asking.contains(&session);
        if let Some(stopped) = state.reconcile_switch
            && !state.reconciled.contains(&session)
        {
            // With no position, the old process's stop time is this machine's clock, which
            // may run ahead of the server's: all undelivered mail is asked about instead.
            return Some(Reconcile {
                from_ms: earliest(at.unwrap_or(0)),
                id: format!("axl-reconcile-switch-{session}-{stopped}"),
                carried,
            });
        }
        if let Some(opened) = state.reconnected.get(&session) {
            let at = at.unwrap_or(*opened);
            return Some(Reconcile {
                from_ms: earliest(at),
                id: format!("axl-reconcile-reconnect-{session}-{at}"),
                carried,
            });
        }
        None
    }

    /// A reconcile from `from_ms` is asking (until [`Busy::reconcile_settled`]).
    pub fn reconcile_unsettled(&self, session: SessionId, from_ms: u64) {
        let mut state = lock(&self.0.state);
        let u = state.unsettled.entry(session).or_insert(from_ms);
        *u = (*u).min(from_ms);
        state.asking.insert(session);
    }

    /// `session`'s reconcile `generation` got an answer that settles it; if it is still
    /// the latest, nothing earlier is left to carry forward.
    pub fn reconcile_settled(&self, session: SessionId, generation: u64) {
        let mut state = lock(&self.0.state);
        if state.reconcile_gen.get(&session) == Some(&generation) {
            state.unsettled.remove(&session);
            state.asking.remove(&session);
        }
    }

    /// `session`'s reconcile is taken (being asked, or not needed): none owed until the
    /// next switch or reconnect. Returns its generation ([`Busy::reconcile_current`]).
    pub fn reconciled(&self, session: SessionId) -> u64 {
        let mut state = lock(&self.0.state);
        if state.reconcile_switch.is_some() {
            state.reconciled.insert(session);
        }
        state.reconnected.remove(&session);
        let generation = state.reconcile_gen.entry(session).or_default();
        *generation += 1;
        *generation
    }

    /// Whether `generation` is still `session`'s latest reconcile.
    pub fn reconcile_current(&self, session: SessionId, generation: u64) -> bool {
        lock(&self.0.state).reconcile_gen.get(&session) == Some(&generation)
    }

    /// `session`'s stream, opened at `opened_ms` (the server's clock), ended (not for a
    /// switch): its next one reconciles from the last position it reached, or from when it
    /// opened if it reached none.
    ///
    /// Several streams in a row that end before a position keep the earliest opening, and
    /// the boundary counts as unsettled at once: a reconcile that waits for a position
    /// still asks from before the first gap.
    pub fn reconnected(&self, session: SessionId, opened_ms: u64) {
        let mut state = lock(&self.0.state);
        let opened = state
            .reconnected
            .get(&session)
            .map_or(opened_ms, |o| (*o).min(opened_ms));
        state.reconnected.insert(session, opened);
        let boundary = state.cursors.get(&session).copied().unwrap_or(opened);
        let u = state.unsettled.entry(session).or_insert(boundary);
        *u = (*u).min(boundary);
    }

    /// `session`'s stream received its whole replay: none again until the next stop or drop.
    pub fn replayed(&self, session: SessionId) {
        let mut state = lock(&self.0.state);
        state.replayed.insert(session);
        state.dropped.remove(&session);
    }

    /// Records a wake or reset id taken off a stream; `false` if it was seen already (a
    /// replay overlapping what this or the previous process took), so it is skipped.
    pub fn saw(&self, id: &str) -> bool {
        let mut state = lock(&self.0.state);
        let now = SystemTime::now();
        while let Some((at, _)) = state.seen.front()
            && now.duration_since(*at).unwrap_or(Duration::ZERO) > SEEN_KEEP
        {
            if let Some((_, old)) = state.seen.pop_front() {
                state.seen_set.remove(&old);
            }
        }
        if !state.seen_set.insert(id.to_string()) {
            return false;
        }
        state.seen.push_back((now, id.to_string()));
        true
    }

    pub fn seen_ids(&self) -> Vec<String> {
        lock(&self.0.state)
            .seen
            .iter()
            .map(|(_, id)| id.clone())
            .collect()
    }

    /// The previous process's replay point and seen ids (from its resume file).
    pub fn resume_from(&self, stopped_ms: Option<u64>, seen: &[String]) {
        let mut state = lock(&self.0.state);
        state.replay_from = stopped_ms.map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
        state.replayed.clear();
        state.reconcile_switch = stopped_ms;
        state.reconciled.clear();
        let now = SystemTime::now();
        for id in seen {
            if state.seen_set.insert(id.clone()) {
                state.seen.push_back((now, id.clone()));
            }
        }
    }

    /// Ends a switch that did not happen: listeners read again and take the deferred work.
    /// The switch was abandoned (or never got going): this process listens again. A
    /// reconcile that stopped for the switch left its boundary unsettled, expecting the next
    /// process to take it over; that is now this process's next stream, so each such
    /// session owes a reconcile again, as after a reconnect.
    pub fn end_switch(&self) {
        let mut state = lock(&self.0.state);
        let was = std::mem::replace(&mut state.switching, false);
        let owed: Vec<(SessionId, u64)> = if was {
            state.unsettled.iter().map(|(s, u)| (*s, *u)).collect()
        } else {
            Vec::new()
        };
        for (session, from) in owed {
            let opened = state.reconnected.entry(session).or_insert(from);
            *opened = (*opened).min(from);
        }
        drop(state);
        self.0.switching.send_replace(false);
    }

    pub fn switching(&self) -> bool {
        lock(&self.0.state).switching
    }

    /// Resolves once a switch is under way.
    pub async fn switch_started(&self) {
        let mut rx = self.0.switching.subscribe();
        let _ = rx.wait_for(|s| *s).await;
    }

    /// Resolves once no switch is under way.
    pub async fn no_switch(&self) {
        let mut rx = self.0.switching.subscribe();
        let _ = rx.wait_for(|s| !*s).await;
    }

    /// Registers `session`'s wake lanes (`read` gives their book at a switch); returns the
    /// book the process before this one left for them, to start from.
    pub fn track_wakes(&self, session: SessionId, read: WakeBookReader) -> WakeBook {
        lock(&self.0.books).insert(session, read);
        lock(&self.0.restored_books)
            .remove(&session)
            .unwrap_or_default()
    }

    /// Every session's wake book, for the resume file; empty books are left out.
    pub fn wake_books(&self) -> Vec<(SessionId, WakeBook)> {
        let (cursors, unsettled) = {
            let state = lock(&self.0.state);
            (state.cursors.clone(), state.unsettled.clone())
        };
        let mut books: Vec<_> = lock(&self.0.books)
            .iter()
            .map(|(s, read)| (*s, read()))
            .chain(
                lock(&self.0.restored_books)
                    .iter()
                    .map(|(s, b)| (*s, b.clone())),
            )
            .map(|(s, mut b)| {
                b.cursor = cursors.get(&s).copied().or(b.cursor);
                b.unsettled = unsettled.get(&s).copied().or(b.unsettled);
                (s, b)
            })
            .filter(|(_, b)| *b != WakeBook::default())
            .collect();
        books.sort_by_key(|(s, _)| *s);
        books
    }

    /// The books the process before this one left (from its resume file).
    pub fn restore_wake_books(&self, books: Vec<(SessionId, WakeBook)>) {
        {
            let mut state = lock(&self.0.state);
            for (s, b) in &books {
                if let Some(at) = b.cursor {
                    state.cursors.insert(*s, at);
                }
                if let Some(at) = b.unsettled {
                    state.unsettled.insert(*s, at);
                    state.asking.insert(*s);
                }
            }
        }
        lock(&self.0.restored_books).extend(books);
    }

    /// Held by a wake listener while it reads its stream.
    pub fn reading(&self) -> ReadingGuard {
        self.0.readers.fetch_add(1, Ordering::SeqCst);
        ReadingGuard(self.0.clone())
    }

    fn readers(&self) -> usize {
        self.0.readers.load(Ordering::SeqCst)
    }

    /// The deferred work, as the resume file carries it.
    pub fn deferred(&self) -> Vec<Deferred> {
        lock(&self.0.state).deferred.clone()
    }

    /// Work deferred by the process before this one (from its resume file).
    pub fn restore(&self, deferred: Vec<Deferred>) {
        lock(&self.0.state).deferred.extend(deferred);
    }

    /// Takes `session`'s deferred work for delivery; nothing while a switch is under way.
    pub fn take_deferred(&self, session: SessionId) -> Vec<Deferred> {
        let mut state = lock(&self.0.state);
        if state.switching {
            return Vec::new();
        }
        let (mine, rest) = std::mem::take(&mut state.deferred)
            .into_iter()
            .partition(|d| d.session == session);
        state.deferred = rest;
        mine
    }
}

/// Held while one admitted wake or reset is queued or being delivered.
pub struct BusyGuard(Arc<BusyInner>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.count = state.count.saturating_sub(1);
    }
}

/// Held while a wake listener reads its stream.
pub struct ReadingGuard(Arc<BusyInner>);

impl Drop for ReadingGuard {
    fn drop(&mut self) {
        self.0.readers.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The longest a switch waits for the wake listeners to stop reading.
const READERS_STOP: Duration = Duration::from_secs(2);

/// How the watcher is set up, from the environment.
pub struct Watch {
    pub launch: PathBuf,
    pub argv: Vec<OsString>,
    pub poll: Duration,
    pub min_age: Duration,
    /// When the last switch happened, if one did (the cooldown counts from it).
    pub last_switch: Option<SystemTime>,
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Watches the launch path until the process ends and switches to a new version when one
/// is installed there. Never returns early on a problem: it logs and keeps serving.
pub async fn watch(bridge: Bridge, shared: Arc<Shared>, w: Watch) {
    let Ok(mut baseline) = Snapshot::of(&w.launch) else {
        eprintln!(
            "axl: cannot inspect {}; the bridge will not switch to a newer axl in place",
            w.launch.display()
        );
        return;
    };
    let mut last_switch = w.last_switch;
    let mut tick = tokio::time::interval(w.poll);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tick.tick().await;
        if last_switch.is_some_and(|at| at.elapsed().unwrap_or(Duration::ZERO) < COOLDOWN) {
            continue;
        }
        let seen = examine(
            &w.launch,
            &baseline,
            SystemTime::now(),
            w.min_age,
            env!("CARGO_PKG_VERSION"),
            |p| async move { probe_version(&p, VERSION_TIMEOUT).await },
        )
        .await;
        let (snapshot, version) = match seen {
            Seen::Unchanged | Seen::Settling => continue,
            Seen::SameVersion(s) => {
                baseline = s;
                continue;
            }
            Seen::Newer { snapshot, version } => (snapshot, version),
        };
        shared.pause();
        let busy = &bridge.inner.busy;
        // Idle, then gate new wakes and resets, then wait for the listeners to stop reading
        // and look once more: nothing can start between the last look and the exec. A
        // listener can still have started a cancellation's cleanup (`Busy::hold`) before
        // it stopped, so the last look counts that too.
        if !wait_idle(&bridge, &shared, HOLD).await
            || !busy.begin_switch()
            || !wait_readers(busy, READERS_STOP).await
            || !shared.idle()
            || !busy.idle()
        {
            // Busy: let the held requests and wakes through and look again next poll.
            busy.end_switch();
            shared.unpause();
            continue;
        }
        let children = stop_children(&bridge).await;
        let failed = switch(&bridge, &shared, &w, &version, children);
        // Still here: the exec failed. Stay on this binary, and never retry this file.
        eprintln!(
            "axl: could not switch the bridge to axl {version} ({failed}); staying on {}",
            env!("CARGO_PKG_VERSION")
        );
        busy.end_switch();
        shared.unpause();
        baseline = snapshot;
        last_switch = Some(SystemTime::now());
    }
}

/// Waits up to `hold` for a safe point; whether one came.
async fn wait_idle(bridge: &Bridge, shared: &Shared, hold: Duration) -> bool {
    let quiet = || shared.idle() && bridge.inner.busy.idle();
    let deadline = tokio::time::Instant::now() + hold;
    loop {
        if quiet() {
            // A notification just taken may still be in hand: settle, then look again.
            tokio::time::sleep(Duration::from_millis(50)).await;
            if quiet() {
                return true;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits up to `limit` for every wake listener to stop reading; whether they did.
async fn wait_readers(busy: &Busy, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while busy.readers() > 0 {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

/// Has the wake adapter stop its children, then signals any proxy child still held; the
/// pids not reaped. Bounded by [`STOP_CHILDREN`]: the switch goes ahead regardless.
async fn stop_children(bridge: &Bridge) -> Vec<u32> {
    let adapter = lock(&bridge.inner.adapter).clone();
    let mut pids = match adapter {
        Some(a) => tokio::time::timeout(STOP_CHILDREN, a.stop_children(STOP_CHILDREN / 3))
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    // A connection still being opened (its lock held past the bound) keeps its proxy: the
    // exec closes the proxy's pipes, and the new process reaps it.
    pids.extend(super::codex_rpc::signal_held_proxies());
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Reaps, in the background, the children the process before the exec left unreaped
/// (`Resume::children`); one still running after [`KILL_AFTER`] is killed. A pid that is not
/// this process's child is ignored.
pub fn reap(pids: Vec<u32>) {
    if pids.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let mut left: Vec<libc::pid_t> = pids
            .into_iter()
            .filter_map(|p| libc::pid_t::try_from(p).ok())
            .collect();
        let started = tokio::time::Instant::now();
        let mut killed = false;
        while !left.is_empty() && started.elapsed() < REAP_FOR {
            // SAFETY: WNOHANG never blocks; a null status pointer is allowed. 0 means a
            // live child of this process, which only this loop reaps.
            left.retain(
                |&pid| unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } == 0,
            );
            if !killed && started.elapsed() >= KILL_AFTER {
                killed = true;
                for &pid in &left {
                    // SAFETY: just seen as a live, unreaped child: its pid is not reused.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
}

/// Writes the resume file and execs the launch path; returns only on failure, with why.
fn switch(
    bridge: &Bridge,
    shared: &Shared,
    w: &Watch,
    version: &str,
    children: Vec<u32>,
) -> String {
    let pid = std::process::id();
    let c = &bridge.inner.config;
    let Some(home) = c.home.as_deref() else {
        return "HOME is not set".to_string();
    };
    let (initialize, protocol_version) = shared.initialize();
    let chats = bridge.resumed_chats();
    let busy = &bridge.inner.busy;
    let resume = Resume {
        format: RESUME_FORMAT,
        pid,
        from_version: env!("CARGO_PKG_VERSION").to_string(),
        to_version: version.to_string(),
        at: unix_now(),
        initialize,
        protocol_version,
        session_id: c.session_id,
        identity: Identity {
            host: c.host.clone(),
            harness: c.harness.clone(),
            project_key: c.project_key.clone(),
            folder: c.folder.clone(),
            server_url: c.server_url.clone(),
            server: c.server.clone(),
            scope: c.scope.clone(),
        },
        chats,
        pending_input: base64::engine::general_purpose::STANDARD.encode(shared.partial()),
        deferred: busy.deferred(),
        listeners_stopped_ms: busy.replay_from().map(unix_ms),
        seen: busy.seen_ids(),
        wake_books: busy.wake_books(),
        children,
    };
    let path = resume_path(home, pid);
    if let Err(e) = super::session_file::write_private_json(&path, &resume) {
        return format!("cannot write {}: {e}", path.display());
    }
    eprintln!(
        "axl: switching the bridge in place from axl {} to {version}",
        env!("CARGO_PKG_VERSION")
    );
    let mut cmd = std::process::Command::new(&w.launch);
    if let Some(arg0) = w.argv.first() {
        cmd.arg0(arg0);
    }
    cmd.args(w.argv.iter().skip(1)).env(RESUME_ENV, &path);
    let e = cmd.exec();
    // A failed exec may have reset SIGPIPE to its default on the way (std does, for the
    // new program): ignore it again, as Rust programs do, so a closed pipe is an error and
    // not the end of this process.
    // SAFETY: setting a signal's disposition to "ignore" has no preconditions.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let _ = std::fs::remove_file(&path);
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("axl-reexec-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An executable file holding `body`, written by a `/bin/sh` child that has exited
    /// before this returns (as `tests/common/fake_bin.rs` does): this process never holds it
    /// open for writing, so a sibling test's fork cannot make running it fail with
    /// `ETXTBSY` on Linux.
    fn file(path: &Path, body: &str) {
        let status = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
                body,
            ])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "writing {} failed", path.display());
    }

    #[test]
    fn switch_is_on_unless_turned_off() {
        assert!(enabled(None));
        assert!(enabled(Some("on")));
        for off in ["off", "OFF", " 0", "false", "no"] {
            assert!(!enabled(Some(off)), "{off}");
        }
        assert_eq!(millis(Some("250"), POLL), Duration::from_millis(250));
        assert_eq!(millis(Some("x"), POLL), POLL);
        assert_eq!(millis(None, MIN_AGE), MIN_AGE);
    }

    #[test]
    fn versions_are_read_from_the_first_line() {
        assert_eq!(parse_version("axl 0.1.16\n").as_deref(), Some("0.1.16"));
        assert_eq!(parse_version("axl v0.2.0").as_deref(), Some("0.2.0"));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("usage: axl"), None);
    }

    #[test]
    fn launch_path_follows_path_like_the_harness() {
        let t = Temp::new();
        let (a, b) = (t.0.join("a"), t.0.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        file(&b.join("axl"), "#!/bin/sh\n");
        std::fs::write(a.join("axl"), "not executable").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(
            launch_path(OsStr::new("axl"), Some(&path), &t.0),
            Some(b.join("axl"))
        );
        assert_eq!(
            launch_path(OsStr::new("./bin/axl"), Some(&path), &t.0),
            Some(t.0.join("./bin/axl"))
        );
        assert_eq!(
            launch_path(OsStr::new("/opt/x/axl"), None, &t.0),
            Some(PathBuf::from("/opt/x/axl"))
        );
        assert_eq!(launch_path(OsStr::new("axl"), None, &t.0), None);
        assert_eq!(launch_path(OsStr::new("nothere"), Some(&path), &t.0), None);
    }

    async fn look(path: &Path, base: &Snapshot, min_age: Duration, v: Option<&str>) -> Seen {
        let v = v.map(str::to_string);
        examine(
            path,
            base,
            SystemTime::now(),
            min_age,
            "1.0.0",
            |_| async move { v },
        )
        .await
    }

    #[tokio::test]
    async fn a_changed_file_is_judged_by_age_and_version() {
        let t = Temp::new();
        let (v1, v2) = (t.0.join("v1"), t.0.join("v2"));
        file(&v1, "one");
        file(&v2, "two");
        let link = t.0.join("axl");
        std::os::unix::fs::symlink(&v1, &link).unwrap();
        let base = Snapshot::of(&link).unwrap();
        assert_eq!(base.real, v1);
        // Unchanged: no `--version` is run (it would say something else).
        assert_eq!(
            look(&link, &base, Duration::ZERO, Some("2.0.0")).await,
            Seen::Unchanged
        );
        // The symlink moves (a Homebrew upgrade).
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&v2, &link).unwrap();
        // Too new: an install may still be writing it.
        assert_eq!(
            look(&link, &base, Duration::from_secs(3600), Some("2.0.0")).await,
            Seen::Settling
        );
        // `--version` fails: half written.
        assert_eq!(
            look(&link, &base, Duration::ZERO, None).await,
            Seen::Settling
        );
        // The same version: a new baseline, no switch.
        let new = Snapshot::of(&link).unwrap();
        assert_eq!(
            look(&link, &base, Duration::ZERO, Some("1.0.0")).await,
            Seen::SameVersion(new.clone())
        );
        assert_eq!(
            look(&link, &base, Duration::ZERO, Some("2.0.0")).await,
            Seen::Newer {
                snapshot: new,
                version: "2.0.0".into()
            }
        );
        // Gone (between an uninstall and an install): nothing to do.
        std::fs::remove_file(&link).unwrap();
        assert_eq!(
            look(&link, &base, Duration::ZERO, Some("2.0.0")).await,
            Seen::Unchanged
        );
    }

    #[tokio::test]
    async fn rewriting_in_place_changes_the_snapshot() {
        let t = Temp::new();
        let bin = t.0.join("axl");
        file(&bin, "one");
        let base = Snapshot::of(&bin).unwrap();
        // A new inode at the same path (an installer's rename over it).
        let tmp = t.0.join(".axl.tmp");
        file(&tmp, "two");
        std::fs::rename(&tmp, &bin).unwrap();
        assert_ne!(Snapshot::of(&bin).unwrap(), base);
        assert!(matches!(
            look(&bin, &base, Duration::ZERO, Some("2.0.0")).await,
            Seen::Newer { .. }
        ));
    }

    #[tokio::test]
    async fn probe_runs_version_with_a_timeout() {
        let t = Temp::new();
        let good = t.0.join("good");
        file(&good, "#!/bin/sh\necho \"axl 9.9.9\"\n");
        let bad = t.0.join("bad");
        file(&bad, "#!/bin/sh\nexit 3\n");
        let slow = t.0.join("slow");
        file(&slow, "#!/bin/sh\nsleep 5\necho axl 9.9.9\n");
        assert_eq!(
            probe_version(&good, VERSION_TIMEOUT).await.as_deref(),
            Some("9.9.9")
        );
        assert_eq!(probe_version(&bad, VERSION_TIMEOUT).await, None);
        let started = std::time::Instant::now();
        assert_eq!(probe_version(&slow, Duration::from_millis(300)).await, None);
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    fn resume(pid: u32) -> Resume {
        Resume {
            format: RESUME_FORMAT,
            pid,
            from_version: "1.0.0".into(),
            to_version: "2.0.0".into(),
            at: 1,
            initialize: Some(json!({"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "claude-code", "version": "2"}})),
            protocol_version: Some("2025-06-18".into()),
            session_id: SessionId::new(),
            identity: Identity {
                host: "mac".into(),
                harness: "claude-code".into(),
                project_key: Some("github.com/x/y".into()),
                folder: None,
                server_url: "http://127.0.0.1:1".into(),
                server: "default".into(),
                scope: None,
            },
            chats: vec![ResumedChat {
                session: SessionId::new(),
                native: "ses_1".into(),
                idle_ms: Some(1500),
                registered: true,
            }],
            pending_input: base64::engine::general_purpose::STANDARD.encode(b"{\"jsonrpc\""),
            deferred: vec![Deferred {
                session: SessionId::new(),
                kind: DeferredKind::Wake,
                data: "{\"id\":\"w1\"}".into(),
            }],
            listeners_stopped_ms: Some(1_700_000_000_000),
            seen: vec!["wake-1".into()],
            wake_books: vec![(
                SessionId::new(),
                WakeBook {
                    settled_cleanup: vec!["wake-9".into()],
                    cancelled: vec!["wake-8".into()],
                    cursor: None,
                    unsettled: None,
                },
            )],
            children: vec![77],
        }
    }

    #[test]
    fn resume_file_round_trips_once_and_privately() {
        use std::os::unix::fs::PermissionsExt;
        let t = Temp::new();
        let pid = 4242;
        let path = resume_path(&t.0, pid);
        assert!(path.ends_with(".axl/sessions/4242.resume.json"));
        let r = resume(pid);
        super::super::session_file::write_private_json(&path, &r).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let target = resume_target(path.to_str(), pid).unwrap();
        let back = load(&target, pid).unwrap();
        assert_eq!(back, r);
        assert_eq!(back.pending_input(), b"{\"jsonrpc\"");
        assert!(!path.exists(), "read once, then removed");
        assert!(load(&target, pid).unwrap_err().contains("cannot read"));
    }

    #[test]
    fn resume_file_for_another_pid_or_format_is_refused() {
        let t = Temp::new();
        let path = resume_path(&t.0, 7);
        // Another bridge's variable, inherited: not this process's switch at all.
        assert_eq!(resume_target(path.to_str(), 8), None);
        assert_eq!(resume_target(None, 7), None);
        // The right name but another pid inside.
        super::super::session_file::write_private_json(&path, &resume(8)).unwrap();
        assert!(load(&path, 7).unwrap_err().contains("pid 8"));
        let mut other = serde_json::to_value(resume(7)).unwrap();
        other["format"] = json!(RESUME_FORMAT + 1);
        super::super::session_file::write_private_json(&path, &other).unwrap();
        assert!(load(&path, 7).unwrap_err().contains("format"));
        std::fs::write(&path, "{").unwrap();
        assert!(load(&path, 7).unwrap_err().contains("unreadable"));
        // Unusable still means a switch happened: serve blind rather than wait.
        std::fs::write(&path, "{").unwrap();
        assert!(matches!(
            Start::detect(path.to_str(), 7),
            Start::ResumedBlind(_)
        ));
        assert!(matches!(Start::detect(path.to_str(), 9), Start::Fresh));
    }

    #[test]
    fn a_wake_in_delivery_holds_off_the_switch() {
        let busy = Busy::default();
        let me = SessionId::new();
        let (data, guard) = busy.admit(me, DeferredKind::Wake, "w1".into()).unwrap();
        assert_eq!(data, "w1");
        assert!(!busy.idle());
        assert!(
            !busy.begin_switch(),
            "never while a wake is being delivered"
        );
        assert!(!busy.switching());
        drop(guard);
        assert!(busy.idle());
        assert!(busy.begin_switch());
    }

    #[test]
    fn a_wake_arriving_during_the_switch_is_kept_for_the_next_process() {
        let busy = Busy::default();
        let (me, other) = (SessionId::new(), SessionId::new());
        assert!(busy.begin_switch());
        // Arrives after the last idle check: never started, so the exec cannot cut it off.
        assert!(busy.admit(me, DeferredKind::Wake, "w2".into()).is_none());
        assert!(
            busy.admit(other, DeferredKind::Reset, "r1".into())
                .is_none()
        );
        assert!(busy.idle(), "deferred work is not running work");
        assert!(busy.take_deferred(me).is_empty(), "held while switching");
        let carried = busy.deferred();
        assert_eq!(carried.len(), 2);

        // The exec succeeds: the new process gets it through the resume file.
        let mut r = resume(1);
        r.deferred = carried.clone();
        let back: Resume = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        let next = Busy::default();
        next.restore(back.deferred);
        let mine = next.take_deferred(me);
        assert_eq!(mine.len(), 1);
        assert_eq!(
            (mine[0].kind, mine[0].data.as_str()),
            (DeferredKind::Wake, "w2")
        );
        assert!(next.take_deferred(me).is_empty(), "taken once");
        assert_eq!(next.take_deferred(other)[0].data, "r1");

        // The exec fails: this process delivers it once the switch ends.
        busy.end_switch();
        assert_eq!(busy.take_deferred(me)[0].data, "w2");
        assert!(busy.admit(me, DeferredKind::Wake, "w3".into()).is_some());
    }

    #[test]
    fn a_reconnect_soon_after_a_drop_replays_from_the_last_position() {
        let busy = Busy::default();
        let (a, b) = (SessionId::new(), SessionId::new());
        busy.cursor(a, 1_700_000_000_000);
        assert_eq!(busy.replay_for(a), None, "the stream has not ended");
        busy.stream_ended(a);
        busy.stream_ended(b);
        assert_eq!(busy.replay_for(a), Some(Replay::From(1_700_000_000_000)));
        assert_eq!(
            busy.replay_for(b),
            None,
            "no position: the reconcile covers mail"
        );
        busy.replayed(a);
        assert_eq!(busy.replay_for(a), None, "once per drop");

        busy.stream_ended(a);
        lock(&busy.0.state).dropped.insert(
            a,
            SystemTime::now() - RECONNECT_REPLAY - Duration::from_secs(1),
        );
        busy.stream_ended(a);
        assert_eq!(
            busy.replay_for(a),
            None,
            "too long ago: queued again already"
        );
        busy.stream_ended(a);
        assert!(busy.replay_for(a).is_some(), "a fresh drop replays again");
    }

    #[test]
    fn a_stopped_listener_replays_once_per_session_and_skips_what_it_saw() {
        let busy = Busy::default();
        let (a, b) = (SessionId::new(), SessionId::new());
        assert_eq!(busy.replay_for(a), None, "nothing stopped yet");
        assert!(busy.saw("wake-1"));
        assert!(!busy.saw("wake-1"), "the same id twice is a duplicate");
        assert!(busy.begin_switch());
        let Some(Replay::Window(ms)) = busy.replay_for(a) else {
            panic!("no position known: a window");
        };
        assert!(ms >= u64::try_from(REPLAY_SLACK.as_millis()).unwrap());
        assert!(
            busy.replay_for(a).is_some(),
            "until a stream opened with it"
        );
        busy.replayed(a);
        assert_eq!(busy.replay_for(a), None, "once per stop");
        assert!(busy.replay_for(b).is_some(), "each session replays");
        busy.end_switch();

        // The next process: the old one's stop time and seen ids, from the resume file.
        let next = Busy::default();
        let stopped = unix_ms(SystemTime::now()) - 5000;
        next.resume_from(Some(stopped), &busy.seen_ids());
        let Some(Replay::Window(ms)) = next.replay_for(a) else {
            panic!("no position known: a window");
        };
        assert!((65_000..67_000).contains(&ms), "{ms}");
        assert!(!next.saw("wake-1"), "taken by the old process: not again");
        assert!(next.saw("wake-2"), "published in the gap: delivered");

        // However many arrive, none still in reach of a replay is forgotten.
        for i in 0..5000 {
            assert!(next.saw(&format!("many-{i}")));
        }
        assert!(!next.saw("wake-1"));
        assert!(!next.saw("many-0"));
    }

    // A session whose stream reached a position replays from it, by the server's clock,
    // and the position crosses the exec in the session's wake book.
    #[test]
    fn a_known_position_is_replayed_from_and_carried_across_the_switch() {
        let busy = Busy::default();
        let (a, b) = (SessionId::new(), SessionId::new());
        busy.cursor(a, 1_700_000_000_000);
        busy.cursor(a, 1_700_000_030_000);
        busy.track_wakes(a, Arc::new(WakeBook::default));
        assert_eq!(busy.replay_for(a), None, "nothing stopped yet");
        assert!(busy.begin_switch());
        assert_eq!(busy.replay_for(a), Some(Replay::From(1_700_000_030_000)));
        assert!(matches!(busy.replay_for(b), Some(Replay::Window(_))));
        let books = busy.wake_books();
        assert_eq!(
            books,
            [(
                a,
                WakeBook {
                    cursor: Some(1_700_000_030_000),
                    ..WakeBook::default()
                }
            )]
        );

        let next = Busy::default();
        next.resume_from(Some(unix_ms(SystemTime::now())), &[]);
        next.restore_wake_books(
            serde_json::from_value(serde_json::to_value(&books).unwrap()).unwrap(),
        );
        assert_eq!(next.replay_for(a), Some(Replay::From(1_700_000_030_000)));
        next.replayed(a);
        assert_eq!(next.replay_for(a), None);
    }

    // A switch owes each session one reconcile, from its last position (else the stop
    // time); a stream that ended owes one from its position, else from when it opened;
    // settling clears both.
    // A reconcile still unsettled (its mail held) when the stream reconnects at a later
    // position is carried: the next one asks from the earlier boundary, marked so.
    #[test]
    fn an_unsettled_reconcile_is_carried_by_the_next() {
        let busy = Busy::default();
        let a = SessionId::new();
        busy.cursor(a, 1_700_000_000_000);
        busy.reconnected(a, 0);
        let first = busy.reconcile_for(a).expect("owed after a reconnect");
        assert!(!first.carried, "nothing earlier to carry");
        busy.reconciled(a);
        busy.reconcile_unsettled(a, first.from_ms);
        busy.cursor(a, 1_700_000_001_000);
        busy.reconnected(a, 0);
        let next = busy
            .reconcile_for(a)
            .expect("owed after the next reconnect");
        assert_eq!(next.from_ms, 1_700_000_000_000, "from the earlier boundary");
        assert!(next.carried, "carried from an earlier reconcile");
        // At the same position too: the held mail's boundary is the reconnect's own.
        let b = SessionId::new();
        busy.cursor(b, 1_700_000_000_000);
        busy.reconnected(b, 0);
        let held = busy.reconcile_for(b).expect("owed after a reconnect");
        busy.reconciled(b);
        busy.reconcile_unsettled(b, held.from_ms);
        busy.reconnected(b, 0);
        let same = busy.reconcile_for(b).expect("owed at the same position");
        assert_eq!(same.from_ms, held.from_ms);
        assert!(same.carried, "carried at the same position");
        let generation = busy.reconciled(a);
        busy.reconcile_settled(a, generation);
        busy.reconnected(a, 0);
        let settled = busy.reconcile_for(a).expect("owed after a reconnect");
        assert!(!settled.carried, "settled: nothing carried");
    }

    // A reconcile that stopped for a switch the process then abandoned is owed again by
    // this process's next stream, from its unsettled boundary and carried.
    #[test]
    fn an_abandoned_switch_re_arms_an_unsettled_reconcile() {
        let busy = Busy::default();
        let (a, idle) = (SessionId::new(), SessionId::new());
        busy.cursor(a, 1_700_000_000_000);
        busy.cursor(idle, 1_700_000_000_000);
        busy.reconnected(a, 0);
        let held = busy.reconcile_for(a).expect("owed after a reconnect");
        busy.reconciled(a);
        busy.reconcile_unsettled(a, held.from_ms);
        assert!(busy.begin_switch());
        busy.end_switch();
        let again = busy
            .reconcile_for(a)
            .expect("owed again after the abandoned switch");
        assert_eq!(again.from_ms, held.from_ms);
        assert!(again.carried);
        assert_eq!(
            busy.reconcile_for(idle),
            None,
            "nothing unsettled: nothing owed"
        );
    }

    #[test]
    fn reconciles_are_owed_once_per_switch_and_per_reconnect() {
        let busy = Busy::default();
        let (a, b) = (SessionId::new(), SessionId::new());
        assert_eq!(busy.reconcile_for(a), None, "nothing happened yet");
        busy.reconnected(a, 1_650_000_000_000);
        assert_eq!(
            busy.reconcile_for(a).map(|r| r.from_ms),
            Some(1_650_000_000_000),
            "no position: from when the stream opened"
        );
        let generation = busy.reconciled(a);
        busy.reconcile_settled(a, generation);
        assert_eq!(busy.reconcile_for(a), None);
        assert_eq!(busy.replay_for(a), None, "a replay never uses it");

        busy.resume_from(Some(1_700_000_100_000), &[]);
        busy.cursor(a, 1_700_000_000_000);
        let ra = busy.reconcile_for(a).expect("owed after a switch");
        assert_eq!(ra.from_ms, 1_700_000_000_000, "from the position");
        let rb = busy.reconcile_for(b).expect("each session");
        assert_eq!(
            rb.from_ms, 0,
            "else all of it: the stop is this machine's clock"
        );
        assert_ne!(ra.id, rb.id);
        busy.reconciled(a);
        assert_eq!(busy.reconcile_for(a), None, "once per switch");

        busy.reconnected(a, 0);
        let r = busy.reconcile_for(a).expect("owed after a reconnect");
        assert_eq!(r.from_ms, 1_700_000_000_000);
        assert_ne!(r.id, ra.id);
        busy.reconciled(a);
        assert_eq!(busy.reconcile_for(a), None);

        // A reconcile still unsettled (held mail) keeps later ones asking from its position.
        let generation = busy.reconciled(b);
        busy.reconcile_unsettled(b, 1_600_000_000_000);
        busy.cursor(b, 1_700_000_200_000);
        busy.reconnected(b, 0);
        assert_eq!(
            busy.reconcile_for(b).map(|r| r.from_ms),
            Some(1_600_000_000_000)
        );
        busy.reconcile_settled(b, generation);
        assert_eq!(
            busy.reconcile_for(b).map(|r| r.from_ms),
            Some(1_700_000_200_000),
            "settled: from the position again"
        );

        // An unsettled position crosses an in-place switch in the wake book.
        busy.reconcile_unsettled(b, 1_600_000_000_000);
        busy.track_wakes(b, Arc::new(WakeBook::default));
        let books = busy.wake_books();
        let next = Busy::default();
        next.resume_from(Some(1_700_000_300_000), &[]);
        next.restore_wake_books(books);
        assert_eq!(
            next.reconcile_for(b).map(|r| r.from_ms),
            Some(1_600_000_000_000)
        );

        // Streams that end before any position, over more than the look-back: the reconcile
        // still asks from before the first gap, also once a later stream reaches one.
        let fresh = Busy::default();
        let c = SessionId::new();
        let t0 = 1_800_000_000_000;
        for k in 0..3 {
            fresh.reconnected(c, t0 + k * 11 * 60_000);
        }
        assert_eq!(fresh.reconcile_for(c).map(|r| r.from_ms), Some(t0));
        fresh.cursor(c, t0 + 40 * 60_000);
        let rc = fresh.reconcile_for(c).unwrap();
        assert_eq!(rc.from_ms, t0, "the first gap's boundary is kept");
        let mail_ms = t0 + 1;
        let mail = uuid::Builder::from_unix_timestamp_millis(mail_ms, &[0; 10]).into_uuid();
        assert!(
            rc.after() < mail,
            "mail from the first gap is after the asked id"
        );

        // The id asked about is 10 minutes before the position, with no random bits.
        let after = r.after();
        let (secs, nanos) = after.get_timestamp().unwrap().to_unix();
        assert_eq!(
            secs * 1000 + u64::from(nanos / 1_000_000),
            1_700_000_000_000 - 600_000
        );
        assert_eq!(after.get_version_num(), 7);
    }

    #[tokio::test]
    async fn listeners_stop_reading_when_a_switch_starts() {
        let busy = Busy::default();
        let reading = busy.reading();
        let listener = {
            let busy = busy.clone();
            tokio::spawn(async move {
                busy.switch_started().await;
                drop(reading);
                busy.no_switch().await;
            })
        };
        assert!(!wait_readers(&busy, Duration::from_millis(50)).await);
        assert!(busy.begin_switch());
        assert!(wait_readers(&busy, Duration::from_secs(2)).await);
        busy.end_switch();
        tokio::time::timeout(Duration::from_secs(2), listener)
            .await
            .unwrap()
            .unwrap();
    }

    // A child the old image left unreaped is reaped by the new one; a pid that is not
    // this process's child is left alone.
    #[tokio::test]
    async fn leftover_children_are_reaped() {
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        drop(child);
        // A child still running when handed over is killed, then reaped.
        let live = std::process::Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; exec sleep 60"])
            .spawn()
            .unwrap();
        let live_pid = live.id();
        drop(live);
        reap(vec![pid, live_pid, 1]);
        let deadline = std::time::Instant::now() + KILL_AFTER + Duration::from_secs(5);
        for pid in [pid, live_pid] {
            // SAFETY: signal 0 only checks the pid; a zombie still answers.
            while unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), 0) } == 0 {
                assert!(std::time::Instant::now() < deadline, "{pid} not reaped");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    #[test]
    fn requests_are_in_flight_until_answered_or_cancelled() {
        let s = Shared::new();
        assert!(s.idle());
        s.incoming(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18"}}));
        s.incoming(&json!({"jsonrpc": "2.0", "id": "a", "method": "tools/call"}));
        s.incoming(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        assert!(!s.idle());
        assert_eq!(
            s.initialize().0,
            Some(json!({"protocolVersion": "2025-06-18"}))
        );
        s.incoming(
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": "a"}}),
        );
        assert_eq!(lock(&s.in_flight).len(), 1);
        // A client's reply to a request of ours is not a request.
        s.incoming(&json!({"jsonrpc": "2.0", "id": 9, "result": {}}));
        assert_eq!(lock(&s.in_flight).len(), 1);
    }

    #[test]
    fn lines_that_are_not_messages_are_skipped_or_refused() {
        assert!(parse_line(b"\n").is_none());
        assert!(parse_line(b"not json\n").is_none());
        // A custom notification is a message (rmcp passes it on); one it cannot read is
        // skipped, never answered.
        let custom = parse_line(b"{\"jsonrpc\":\"2.0\",\"method\":\"x/unknown\"}\n");
        assert!(matches!(custom, Some(Ok(_))));
        let bad = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":5}\n";
        assert!(!matches!(parse_line(bad), Some(Err(()))));
        assert!(matches!(parse_line(b"{\"x\":1}\n"), Some(Err(()))));
        let ok = parse_line(b"\xEF\xBB\xBF{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n");
        assert!(matches!(ok, Some(Ok(_))));
    }
}
