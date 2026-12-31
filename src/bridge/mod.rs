//! `axl bridge` (spec §5, §6): the stdio MCP server each harness session spawns. It
//! serves the same tools as `/mcp` and forwards every call to the server with the bearer
//! token and the `X-Axl-*` identity headers, so the model never sees either.
//!
//! It fails open: with no token or no reachable server it still starts, still lists the
//! tools, and answers every call with `axle unavailable: <reason>` (an `isError` result),
//! while it retries registration every 30 s. Logs go to stderr only (stdout is the MCP
//! channel), each distinct problem once; the token is never logged.

pub mod adapters;
pub mod codex_binding;
pub mod codex_rpc;
pub mod copilot_rpc;
pub mod drivers;
pub mod embedding;
pub mod models;
pub mod natives;
pub mod opencode_api;
pub mod project;
pub mod receiver;
pub mod reexec;
pub mod session_file;
pub mod sse;
pub mod wake;
pub mod workspace;

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderName, HeaderValue, StatusCode};
use futures_util::FutureExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
    ContentBlock, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::{RequestContext, RunningService, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt};
use serde_json::json;
use tokio::sync::Mutex;

use self::natives::{NativeMap, SessionSource};
use self::project::{Env, detect};
use self::session_file::{SessionFile, SessionInfo};
use crate::client::{AxlDir, DEFAULT_SERVER, read_token_for, resolve_host, target_or_default};
use crate::domain::{SessionId, TurnState, WakeChannel};
use crate::shared::labels::NAME_MAX;
use crate::shared::protocol::{
    FOLDER_HEADER, HARNESS_HEADER, HOST_HEADER, INSTRUCTIONS, PROJECT_HEADER, SESSION_HEADER,
    UNKNOWN,
};

pub use crate::client::DEFAULT_SERVER_URL;
/// How often the bridge heartbeats (or, while unregistered, retries registering).
pub const HEARTBEAT: Duration = Duration::from_secs(30);
/// Overrides `HEARTBEAT`, in milliseconds. For tests and tuning only; not a user setting.
pub const HEARTBEAT_ENV: &str = "AXL_HEARTBEAT_MS";
/// How often the bridge reopens its wake stream and heartbeats even though nothing looks
/// wrong (`poll_now`), so a wake lost to a stream that only looks healthy costs minutes.
pub const SAFETY_POLL: Duration = Duration::from_secs(5 * 60);
/// Overrides `SAFETY_POLL`, in milliseconds; `0` turns the safety poll off.
pub const SAFETY_POLL_ENV: &str = "AXL_BRIDGE_SAFETY_POLL_MS";
/// Every tool result while the server cannot be used starts with this.
pub const UNAVAILABLE: &str = "axle unavailable";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a one-shot run's `tools/list` waits for the server before it lists the catalog.
const ONE_SHOT_LIST_TIMEOUT: Duration = Duration::from_secs(3);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// A chat session (`SessionSource::RequestMeta`) not seen for this long stops heartbeating
/// and loses its upstream connection.
pub const NATIVE_IDLE: Duration = Duration::from_secs(10 * 60);
/// Overrides `NATIVE_IDLE`, in milliseconds. For tests only; not a user setting.
pub const NATIVE_IDLE_ENV: &str = "AXL_NATIVE_IDLE_MS";

/// Everything the bridge resolved at startup.
#[derive(Debug, Clone)]
pub struct Config {
    pub session_id: SessionId,
    pub harness: String,
    pub host: String,
    pub project_key: Option<String>,
    /// `project::folder_hash` of the session's folder; `None` when a pin decided the project.
    pub folder: Option<String>,
    /// Without a trailing `/`.
    pub server_url: String,
    /// The configured server's name (`default` for the top-level `server_url`); its token
    /// file is the one read.
    pub server: String,
    /// Sent as `X-Axl-Scope` on every request; `None` sends none.
    pub scope: Option<String>,
    /// `HEARTBEAT`, unless `AXL_HEARTBEAT_MS` (tests and tuning only) sets another.
    pub heartbeat: Duration,
    /// `AXL_TOKEN`, if set; otherwise the token is read from `~/.axl/token` on use, so
    /// a token written after startup is picked up by the next retry.
    env_token: Option<String>,
    pub home: Option<PathBuf>,
    /// The session's folder, where the workspace (`workspace::detect`) is looked up.
    pub cwd: PathBuf,
    /// Whether requests name their own session (OpenCode) or the process is the session.
    pub session_source: SessionSource,
    /// `NATIVE_IDLE`, unless `AXL_NATIVE_IDLE_MS` (tests only) sets another.
    pub native_idle: Duration,
    /// `SAFETY_POLL`, unless `AXL_BRIDGE_SAFETY_POLL_MS` sets another; zero is off.
    pub safety_poll: Duration,
    /// The pane this process runs in, from its own environment (`HERDR_PANE_ID`,
    /// `TMUX_PANE`); the hook's `pane.json` wins over it.
    pub pane: Option<drivers::Locator>,
    /// The harness's id for the conversation this bridge serves, when its environment
    /// names one (Antigravity or OpenHands); written to the session file for the hooks.
    pub harness_session: Option<String>,
    /// The canonical folder this bridge serves, recorded in the session file for hooks that
    /// pair with their bridge by workspace (OpenHands); `None` for every other harness.
    pub workspace: Option<String>,
    /// This process took over from an older `axl` in place (`reexec`) and keeps its Axle
    /// session: the presence loop heartbeats before it registers.
    pub resumed: bool,
    /// When this bridge enrols its session (`crate::session_mode`).
    pub enrol: Enrol,
    /// `AXL_FLEET_RUN`: the fleet run this bridge serves, written to the session file.
    pub fleet_run: Option<String>,
}

/// When a bridge enrols its Axle session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enrol {
    /// At start: the session file, presence and wakes run from the first moment.
    AtStart,
    /// A one-shot run (`codex exec`, `codex review`; the subcommand): nothing at start, and
    /// presence only once the run calls an Axle tool. No session file and no wakes.
    OnFirstCall(String),
    /// `AXL_SESSION=off`: never; every tool call answers `session_mode::SESSION_OFF`.
    Never,
}

/// The pid that names this bridge's files under `~/.axl/sessions` (`<pid>.json`, its turn,
/// pins and other companions). For every harness whose hooks find their bridge by walking up
/// the process tree it is the harness process (the bridge's parent). OpenHands' hooks pair
/// by workspace instead, and one parent may start the bridges of several conversations, so
/// each OpenHands bridge keys its files by its own pid: they never overwrite each other, and
/// one bridge's exit removes only its own.
pub fn state_pid(harness: &str) -> u32 {
    if harness == "openhands" {
        std::process::id()
    } else {
        std::os::unix::process::parent_id()
    }
}

impl Config {
    /// `state_pid` for this bridge's harness.
    pub fn state_pid(&self) -> u32 {
        state_pid(&self.harness)
    }

    pub fn resolve(harness: &str, cwd: &Path, env: &Env) -> Self {
        let harness_label = sanitize_label(harness);
        if harness_label != harness {
            eprintln!("axl: harness name {harness:?} used as {harness_label:?}");
        }
        // One resolver for the machine name: AXL_HOST, then ~/.axl/config.toml, then the
        // system host name. Read once: a rename takes effect when the harness restarts.
        let home_dir = env.get("HOME").map(|h| AxlDir::new(Path::new(h)));
        let (host, _) = resolve_host(env.get("AXL_HOST"), home_dir.as_ref());
        let detected = detect(cwd, env, &host);
        // The server and scope: `--server` / `--scope`, then this repository's binding,
        // then the current server. Read once: `axl server use` applies on restart.
        let target = home_dir.as_ref().map(|dir| {
            let (target, warning) = target_or_default(dir, Some(cwd));
            if let Some(w) = warning {
                eprintln!("{w}");
            }
            target
        });
        Self {
            session_id: SessionId::new(),
            host,
            project_key: detected.key,
            folder: detected.folder,
            server_url: env
                .get("AXL_SERVER_URL")
                .map(|u| u.trim_end_matches('/').to_string())
                .or_else(|| target.as_ref().map(|t| t.url.clone()))
                .unwrap_or_else(|| DEFAULT_SERVER_URL.to_string()),
            server: target
                .as_ref()
                .map_or_else(|| DEFAULT_SERVER.to_string(), |t| t.server.clone()),
            scope: target.as_ref().and_then(|t| t.scope.clone()),
            heartbeat: env
                .get(HEARTBEAT_ENV)
                .and_then(|ms| ms.parse::<u64>().ok())
                .filter(|&ms| ms > 0)
                .map_or(HEARTBEAT, Duration::from_millis),
            env_token: env.get("AXL_TOKEN").map(str::to_string),
            home: env.get("HOME").map(PathBuf::from),
            cwd: cwd.to_path_buf(),
            session_source: SessionSource::for_harness(&harness_label),
            native_idle: env
                .get(NATIVE_IDLE_ENV)
                .and_then(|ms| ms.parse::<u64>().ok())
                .filter(|&ms| ms > 0)
                .map_or(NATIVE_IDLE, Duration::from_millis),
            safety_poll: env
                .get(SAFETY_POLL_ENV)
                .and_then(|ms| ms.trim().parse::<u64>().ok())
                .map_or(SAFETY_POLL, Duration::from_millis),
            pane: drivers::Locator::from_env(&|k| env.get(k).map(str::to_string)),
            harness_session: match harness_label.as_str() {
                "antigravity" => env.get(crate::hook::format::antigravity::CONVERSATION_ENV),
                "openhands" => env.get(crate::hook::format::openhands::SESSION_ENV),
                _ => None,
            }
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
            workspace: (harness_label == "openhands")
                .then(|| crate::hook::canonical_dir(cwd))
                .flatten(),
            harness: harness_label,
            enrol: if crate::session_mode::off_by_env(env.get(crate::session_mode::SESSION_ENV)) {
                Enrol::Never
            } else {
                Enrol::AtStart
            },
            resumed: false,
            fleet_run: env.get(crate::shared::fleet::RUN_ENV).map(str::to_string),
        }
    }

    /// Continues as the bridge this process was before an in-place switch: the same Axle
    /// session, under the identity the old process resolved.
    pub fn apply_resume(&mut self, r: &reexec::Resume) {
        let id = &r.identity;
        self.session_id = r.session_id;
        self.host = id.host.clone();
        self.harness = id.harness.clone();
        self.project_key = id.project_key.clone();
        self.folder = id.folder.clone();
        self.server_url = id.server_url.clone();
        self.server = id.server.clone();
        self.scope = id.scope.clone();
        self.resumed = true;
        // Only an enrolled bridge switches in place (`run`), so this one is enrolled too.
        self.enrol = Enrol::AtStart;
    }

    /// The bearer token (`AXL_TOKEN`, else this server's token file), or why there is none.
    pub fn token(&self) -> Result<String, String> {
        let Some(home) = &self.home else {
            return match &self.env_token {
                Some(t) => Ok(t.clone()),
                None => Err("no token (set AXL_TOKEN or write ~/.axl/token)".to_string()),
            };
        };
        read_token_for(self.env_token.as_deref(), &AxlDir::new(home), &self.server)
    }

    /// The headers of every `/v1` request: the client version and the scope.
    pub fn client_headers(&self) -> reqwest::header::HeaderMap {
        crate::version::scoped_client_headers(self.scope.as_deref())
    }

    pub fn session_info(&self) -> SessionInfo {
        SessionInfo {
            session_id: self.session_id,
            project_key: self.project_key.clone(),
            server_url: self.server_url.clone(),
            harness: self.harness.clone(),
            server: Some(self.server.clone()),
            scope: self.scope.clone(),
            harness_session: self.harness_session.clone(),
            workspace: self.workspace.clone(),
            fleet_run: self.fleet_run.clone(),
        }
    }
}

/// `raw` within the identity charset (`[A-Za-z0-9._:@-]`, at most 64 bytes): any other
/// character becomes `-`; empty becomes `unknown`.
pub fn sanitize_label(raw: &str) -> String {
    let mut label: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._:@-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    label.truncate(NAME_MAX);
    if label.is_empty() {
        UNKNOWN.to_string()
    } else {
        label
    }
}

/// This machine's host name up to the first `.` (`mac.local` → `mac`).
pub fn short_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for `buf.len()` bytes; gethostname writes at most that.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return UNKNOWN.to_string();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]);
    name.split('.').next().unwrap_or_default().to_string()
}

/// The name `axl install` and `axl login` suggest for a machine that has none yet: on macOS
/// the Bonjour name (`scutil --get LocalHostName`, for example `MacMini`), since
/// `gethostname` there is often just `Mac` on every Mac; elsewhere, or when that fails, the
/// short host name. Sanitized to the identity charset.
pub fn default_hostname() -> String {
    if cfg!(target_os = "macos")
        && let Some(name) = scutil_local_host_name()
    {
        return sanitize_label(&name);
    }
    sanitize_label(&short_hostname())
}

fn scutil_local_host_name() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "LocalHostName"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Whether `host` is a name many machines share (`Mac`, `MacBook-Pro`, `localhost`, …), so
/// two of them would become one agent. `axl status` suggests a rename for these.
pub fn is_generic_host(host: &str) -> bool {
    const GENERIC: [&str; 13] = [
        "mac",
        "imac",
        "macbook",
        "macbook-air",
        "macbook-pro",
        "mac-mini",
        "mac-pro",
        "mac-studio",
        "localhost",
        "unknown",
        "ubuntu",
        "debian",
        "raspberrypi",
    ];
    let h = host.trim().to_ascii_lowercase();
    // `MacBook-Pro-2` and friends are what macOS makes of a clash: still generic.
    let base = h
        .rsplit_once('-')
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(h.as_str(), |(b, _)| b);
    GENERIC.contains(&base)
}

// ---------------------------------------------------------------- the proxy

type Upstream = RunningService<RoleClient, ClientConfig>;
/// A live connection and the workspace its headers carry (`None`: none sent).
type Slot = (Arc<Upstream>, Option<workspace::Detected>);

/// The tools whose calls record a task's workspace: the bridge sends the workspace headers
/// with them (reconnecting when the workspace changed since the connection was made).
const WORKSPACE_TOOLS: [&str; 3] = ["task_claim", "task_post", "task_complete"];

fn hook_delivers_mail(harness: &str) -> bool {
    matches!(
        harness,
        "claude-code"
            | "copilot"
            | "gemini"
            | "cursor"
            | "grok"
            | "kiro"
            | "devin"
            | "openhands"
            | "antigravity"
            | "hermes"
            | "codex"
    )
}

#[derive(Default)]
struct UrgentNoticeState {
    seen: VecDeque<String>,
    after: Option<String>,
}

fn append_usage_notice(
    mut result: CallToolResult,
    notice: crate::hook::Notice,
) -> (CallToolResult, bool) {
    let Some(text) = crate::hook::format_notices(&[notice]) else {
        return (result, false);
    };
    result.content.push(ContentBlock::text(text));
    (result, true)
}

fn append_urgent_notice(
    mut result: CallToolResult,
    session: SessionId,
    items: Vec<crate::hook::Item>,
    start_after: Option<&str>,
    next_after: Option<String>,
    states: &mut HashMap<SessionId, UrgentNoticeState>,
) -> CallToolResult {
    let state = states.entry(session).or_default();
    if state.after.as_deref() == start_after {
        state.after = next_after;
    }
    let selected: Vec<_> = items
        .into_iter()
        .filter(|i| i.importance == "urgent" && !state.seen.contains(&i.id))
        .collect();
    if selected.is_empty() {
        return result;
    }
    let text = crate::hook::urgent_mail_notice_block(&selected);
    let notice = crate::hook::Notice {
        kind: crate::hook::NoticeKind::UrgentMail,
        id: selected
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>()
            .join(","),
        text,
    };
    let Some(text) = crate::hook::format_notices(&[notice]) else {
        return result;
    };
    for item in selected {
        if state.seen.len() == 500 {
            state.seen.pop_front();
        }
        state.seen.push_back(item.id);
    }
    result.content.push(ContentBlock::text(text));
    result
}

/// The stdio MCP server; cheap to clone.
#[derive(Clone)]
pub struct Bridge {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    /// Bumped by `Bridge::poll_now`: every wake stream reopens and the presence loop
    /// heartbeats at once.
    poll: tokio::sync::watch::Sender<u64>,
    /// Each session's live connection and the workspace its headers carry (`None`: none
    /// sent). Headers are fixed per connection, so every session has its own.
    upstream: Mutex<HashMap<SessionId, Slot>>,
    /// Native chat id -> Axle session, for a `SessionSource::RequestMeta` harness.
    natives: StdMutex<NativeMap>,
    /// The chat sessions this process has served: when each was last seen, and whether it
    /// is registered. The presence loop heartbeats those seen within `NATIVE_IDLE`.
    native_seen: StdMutex<HashMap<SessionId, NativeSeen>>,
    /// The last problem logged, so each distinct one is logged once.
    last_problem: StdMutex<Option<String>>,
    /// Where this harness's hooks record their last turn report (`<harness-pid>.turn`).
    turn_file: Option<PathBuf>,
    /// The wake channel each session's adapter last checked as working (absent: `none`).
    wake_channels: StdMutex<HashMap<SessionId, WakeChannel>>,
    /// The OpenCode session id each chat session was mapped from in this process; only
    /// these sessions are woken, each through its own chat.
    chats: adapters::opencode::Chats,
    /// The wake adapter, once the wake loop runs: its exact turn state beats the hooks'.
    adapter: StdMutex<Option<Arc<dyn wake::WakeAdapter>>>,
    /// Set when the server refused this axl as too old (426): every tool call answers with
    /// it. Cleared by the next successful register.
    too_old: StdMutex<Option<String>>,
    /// Where `axl statusline` leaves this harness's rate-limit reading
    /// (`<harness-pid>.limits`).
    limits_file: Option<PathBuf>,
    /// The limits file as last sent, and when: an unchanged file is not sent again, and a
    /// changed one at most once per `LIMITS_FILE_EVERY`.
    limits_sent: StdMutex<(Option<Vec<u8>>, Option<Instant>)>,
    /// Last time held leases were read to inspect local worktree activity.
    lease_check: WorkspaceLiveCache,
    /// Urgent message IDs already shown, per Axle session.
    urgent_notices_seen: StdMutex<HashMap<SessionId, UrgentNoticeState>>,
    /// `Enrol::OnFirstCall`: the presence loop the first tool call started.
    late_presence: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    /// The harness declared the MCP Skills extension: upstream connections say so
    /// (`SKILLS_HEADER`), so the server leaves those skills out of `whoami`'s list.
    harness_skills: std::sync::atomic::AtomicBool,
    /// Whether this process wrote or removed the harness's skills marker
    /// (`session_file::skills_marker_path`) yet: once, at its first request.
    skills_marker_set: std::sync::atomic::AtomicBool,
    /// Wakes and resets being delivered: an in-place switch waits for them.
    busy: reexec::Busy,
    /// Set once the server turned out to be from before the `X-Axl-Session` header: no
    /// wake stream subscribes again in this process (`wake::wake_loop`).
    /// The server has no `POST /v1/wake/pending` (it answered 404): an older server, never
    /// asked again by this process.
    wake_pending_missing: std::sync::atomic::AtomicBool,
    /// Claude Code's model probe (`models::probe_claude`): tries started, at most
    /// `CLAUDE_PROBE_TRIES` per process; whether one runs now; whether one succeeded.
    claude_probe_tries: std::sync::atomic::AtomicU8,
    claude_probe_running: std::sync::atomic::AtomicBool,
    claude_probe_done: std::sync::atomic::AtomicBool,
    /// Models whose `POST /v1/models` failed, sent again after the next heartbeat.
    models_unsent: StdMutex<Option<Vec<crate::shared::models::ReportedModel>>>,
    events_too_old: std::sync::atomic::AtomicBool,
    /// The warnings logged so far (`Bridge::warn`), oldest first.
    warnings: StdMutex<Vec<String>>,
}

#[derive(Default)]
struct WorkspaceLiveCache {
    checks: StdMutex<HashMap<SessionId, (Instant, Option<bool>)>>,
}

impl WorkspaceLiveCache {
    fn begin(&self, session: SessionId, now: Instant) -> (bool, Option<bool>) {
        let mut checks = self.checks.lock().expect("lease check lock");
        if let Some((checked_at, cached)) = checks.get(&session)
            && now.duration_since(*checked_at)
                < Duration::from_secs(if cached.is_some() { 5 * 60 } else { 60 })
        {
            return (false, *cached);
        }
        checks.insert(session, (now, None));
        (true, None)
    }

    fn finish(&self, session: SessionId, result: Option<bool>) {
        let mut checks = self.checks.lock().expect("lease check lock");
        if let Some((_, cached)) = checks.get_mut(&session) {
            *cached = result;
        }
    }
}

/// How many times a bridge probes Claude Code for its models before it gives up.
const CLAUDE_PROBE_TRIES: u8 = 3;
/// The shortest time between two sends of the statusline's limits file.
const LIMITS_FILE_EVERY: Duration = Duration::from_secs(60);

/// One chat session's presence (`Inner::native_seen`).
#[derive(Debug, Clone, Copy)]
pub struct NativeSeen {
    pub last_seen: Instant,
    pub registered: bool,
}

/// The chat sessions due a presence round at `now` (seen within `idle`), with whether each
/// is registered, and the idle ones, which stop heartbeating and lose their upstream
/// connection until their chat sends again (their session id is kept).
pub fn due_natives(
    seen: &HashMap<SessionId, NativeSeen>,
    now: Instant,
    idle: Duration,
) -> (Vec<(SessionId, bool)>, Vec<SessionId>) {
    let (mut due, mut gone) = (Vec::new(), Vec::new());
    for (id, s) in seen {
        if now.saturating_duration_since(s.last_seen) < idle {
            due.push((*id, s.registered));
        } else {
            gone.push(*id);
        }
    }
    due.sort();
    gone.sort();
    (due, gone)
}

/// The mapped chat sessions seen within `idle`: the ones that keep a wake worker. A chat
/// idle longer loses its worker (as it loses its heartbeat) but keeps its mapping, so its
/// next request brings both back.
pub fn active_chats(
    chats: &HashMap<SessionId, String>,
    seen: &HashMap<SessionId, NativeSeen>,
    now: Instant,
    idle: Duration,
) -> Vec<SessionId> {
    let mut active: Vec<_> = chats
        .keys()
        .filter(|id| {
            seen.get(id)
                .is_some_and(|s| now.saturating_duration_since(s.last_seen) < idle)
        })
        .copied()
        .collect();
    active.sort();
    active
}

impl Bridge {
    /// The pane driver of this harness (session handoff): the SessionStart hook's
    /// `<pid>.pane.json`, else this process's own `HERDR_PANE_ID` / `TMUX_PANE` (read at
    /// startup into `Config::pane`). The file is read each time, so one written after start
    /// is picked up.
    pub fn pane_driver(&self) -> Option<Box<dyn drivers::Driver>> {
        let config = &self.inner.config;
        drivers::locate(
            config.home.as_deref(),
            config.state_pid(),
            config.pane.clone(),
            crate::shared::handoff_text::harness_subagents_survive_clear(&config.harness),
        )
    }

    /// `active_chats` now.
    pub fn active_chat_sessions(&self) -> Vec<SessionId> {
        let chats = self.inner.chats.lock().expect("chats lock").clone();
        let seen = self.inner.native_seen.lock().expect("seen lock");
        active_chats(&chats, &seen, Instant::now(), self.inner.config.native_idle)
    }

    pub fn new(config: Config) -> Self {
        let harness_pid = config.state_pid();
        let turn_file = config
            .home
            .as_deref()
            .map(|h| session_file::turn_path(h, harness_pid));
        let limits_file = config
            .home
            .as_deref()
            .map(|h| crate::statusline::limits_path(h, harness_pid));
        let natives = match (config.session_source, config.home.as_deref()) {
            (SessionSource::RequestMeta(_), Some(home)) => {
                NativeMap::load(Some(natives::path(home, harness_pid)))
            }
            _ => NativeMap::load(None),
        };
        Self {
            inner: Arc::new(Inner {
                turn_file,
                config,
                poll: tokio::sync::watch::channel(0).0,
                upstream: Mutex::new(HashMap::new()),
                natives: StdMutex::new(natives),
                native_seen: StdMutex::new(HashMap::new()),
                last_problem: StdMutex::new(None),
                wake_channels: StdMutex::new(HashMap::new()),
                chats: Default::default(),
                adapter: StdMutex::new(None),
                too_old: StdMutex::new(None),
                limits_file,
                limits_sent: StdMutex::new((None, None)),
                lease_check: WorkspaceLiveCache::default(),
                urgent_notices_seen: Default::default(),
                late_presence: StdMutex::new(None),
                harness_skills: std::sync::atomic::AtomicBool::new(false),
                skills_marker_set: std::sync::atomic::AtomicBool::new(false),
                busy: reexec::Busy::default(),
                events_too_old: std::sync::atomic::AtomicBool::new(false),
                wake_pending_missing: std::sync::atomic::AtomicBool::new(false),
                claude_probe_tries: std::sync::atomic::AtomicU8::new(0),
                claude_probe_running: std::sync::atomic::AtomicBool::new(false),
                claude_probe_done: std::sync::atomic::AtomicBool::new(false),
                models_unsent: StdMutex::new(None),
                warnings: StdMutex::default(),
            }),
        }
    }

    /// The chat sessions an older `axl` in this process had mapped (`reexec`).
    /// Each with how long ago it was last active, so the next process keeps idle chats idle.
    fn restore_chats(&self, chats: &[reexec::ResumedChat]) {
        let now = Instant::now();
        let mut seen = self.inner.native_seen.lock().expect("seen lock");
        let mut mapped = self.inner.chats.lock().expect("chats lock");
        for c in chats {
            mapped.insert(c.session, c.native.clone());
            // Never seen active, or longer ago than this clock can say: not active.
            let Some(last_seen) = c
                .idle_ms
                .and_then(|ms| now.checked_sub(Duration::from_millis(ms)))
            else {
                continue;
            };
            seen.insert(
                c.session,
                NativeSeen {
                    last_seen,
                    registered: c.registered,
                },
            );
        }
    }

    /// Continues the wake listeners of the process this one replaced in place (`reexec`):
    /// each session's next stream asks the server to replay what was published since
    /// `stopped_ms` (Unix milliseconds), skipping the wake and reset ids in `seen`, which
    /// that process already took.
    pub fn resume_listeners(&self, stopped_ms: Option<u64>, seen: &[String]) {
        self.inner.busy.resume_from(stopped_ms, seen);
    }

    /// Each session's wake book from the process this one replaced in place (`reexec`),
    /// with the last stream position its next stream replays and reconciles from.
    pub fn restore_wake_books(&self, books: Vec<(SessionId, reexec::WakeBook)>) {
        self.inner.busy.restore_wake_books(books);
    }

    /// The mapped chat sessions as an in-place switch hands them over (`reexec`).
    fn resumed_chats(&self) -> Vec<reexec::ResumedChat> {
        let now = Instant::now();
        let seen = self.inner.native_seen.lock().expect("seen lock");
        let mut chats: Vec<_> = self
            .inner
            .chats
            .lock()
            .expect("chats lock")
            .iter()
            .map(|(id, native)| {
                let s = seen.get(id);
                reexec::ResumedChat {
                    session: *id,
                    native: native.clone(),
                    idle_ms: s.map(|s| {
                        u64::try_from(now.saturating_duration_since(s.last_seen).as_millis())
                            .unwrap_or(u64::MAX)
                    }),
                    registered: s.is_some_and(|s| s.registered),
                }
            })
            .collect();
        chats.sort_by_key(|c| c.session);
        chats
    }

    fn set_adapter(&self, adapter: Arc<dyn wake::WakeAdapter>) {
        *self.inner.adapter.lock().expect("adapter lock") = Some(adapter);
    }

    /// The adapter's exact turn state, while its channel is up, or (for an adapter whose
    /// channel the store cannot hold yet) while it says it is attached.
    async fn adapter_turn(&self) -> Option<TurnState> {
        let adapter = self.inner.adapter.lock().expect("adapter lock").clone()?;
        if self.wake_channel(self.inner.config.session_id) == WakeChannel::None
            && !adapter.turns_without_channel()
        {
            return None;
        }
        adapter
            .turn_state()
            .await
            .filter(|t| *t != TurnState::Unknown)
    }

    fn set_wake_channel(&self, session: SessionId, channel: WakeChannel) {
        self.inner
            .wake_channels
            .lock()
            .expect("channel lock")
            .insert(session, channel);
    }

    /// The wake channel `session`'s adapter last checked as working.
    fn wake_channel(&self, session: SessionId) -> WakeChannel {
        self.inner
            .wake_channels
            .lock()
            .expect("channel lock")
            .get(&session)
            .copied()
            .unwrap_or_default()
    }

    /// The chat sessions this process has mapped, with their OpenCode session ids.
    pub fn chats(&self) -> adapters::opencode::Chats {
        self.inner.chats.clone()
    }

    /// Logs `reason` unless it is the problem logged last.
    fn problem(&self, reason: &str) {
        let mut last = self.inner.last_problem.lock().expect("log lock");
        if last.as_deref() != Some(reason) {
            eprintln!("{UNAVAILABLE}: {reason}");
            *last = Some(reason.to_string());
        }
    }

    /// Logs a warning to stderr (the bridge log) and keeps it ([`Bridge::warnings`]).
    fn warn(&self, warning: &str) {
        eprintln!("axl: warning: {warning}");
        self.inner
            .warnings
            .lock()
            .expect("warnings lock")
            .push(warning.to_string());
    }

    /// The warnings this bridge has logged, oldest first.
    pub fn warnings(&self) -> Vec<String> {
        self.inner.warnings.lock().expect("warnings lock").clone()
    }

    /// Logs that the server is usable again, after a logged problem.
    fn recovered(&self) {
        let mut last = self.inner.last_problem.lock().expect("log lock");
        if last.take().is_some() {
            eprintln!("axl: connected to {}", self.inner.config.server_url);
        }
    }

    /// The Axle session a request belongs to. For a `RequestMeta` harness, a request whose
    /// `_meta` names its chat gets that chat's session (minted and saved on first sight);
    /// every other request is the process session. The map belongs to the current server,
    /// scope, project and token (`natives::context`): after a token, server or scope change
    /// its chats get
    /// fresh sessions, and the old ones are dropped.
    async fn session_for(&self, meta: &serde_json::Map<String, serde_json::Value>) -> SessionId {
        let c = &self.inner.config;
        let SessionSource::RequestMeta(key) = c.session_source else {
            return c.session_id;
        };
        let Some(native) = natives::request_native_id(meta, key) else {
            return c.session_id;
        };
        // No token: the call fails anyway, and nothing is minted for it.
        let Ok(token) = c.token() else {
            return c.session_id;
        };
        let ctx = natives::context(
            &c.server_url,
            c.scope.as_deref(),
            c.project_key.as_deref(),
            &token,
        );
        let (id, dropped, saved) = {
            let mut map = self.inner.natives.lock().expect("natives lock");
            let dropped = map.ensure_context(&ctx);
            let (id, minted) = map.session_for(&native);
            let saved = (minted || !dropped.is_empty()).then(|| map.save());
            (id, dropped, saved)
        };
        if let Some(Err(e)) = saved {
            self.problem(&format!("cannot write the chat session map: {e}"));
        }
        self.drop_natives(&dropped).await;
        self.inner
            .chats
            .lock()
            .expect("chats lock")
            .insert(id, native);
        let now = Instant::now();
        self.inner
            .native_seen
            .lock()
            .expect("seen lock")
            .entry(id)
            .and_modify(|s| s.last_seen = now)
            .or_insert(NativeSeen {
                last_seen: now,
                registered: false,
            });
        id
    }

    /// Stops serving chat sessions `sessions`: no more heartbeats, connections closed.
    async fn drop_natives(&self, sessions: &[SessionId]) {
        if sessions.is_empty() {
            return;
        }
        {
            let mut seen = self.inner.native_seen.lock().expect("seen lock");
            let mut chats = self.inner.chats.lock().expect("chats lock");
            if let Ok(mut notices) = self.inner.urgent_notices_seen.try_lock() {
                for session in sessions {
                    notices.remove(session);
                }
            }
            for s in sessions {
                seen.remove(s);
                chats.remove(s);
            }
        }
        self.evict(sessions).await;
    }

    /// Forgets chat session `session`, which the server refused (it belongs to another
    /// token), so its chat gets a new session; whether it was a mapped chat session.
    async fn forget_native(&self, session: SessionId) -> bool {
        let saved = {
            let mut map = self.inner.natives.lock().expect("natives lock");
            map.forget(session).then(|| map.save())
        };
        match saved {
            None => false,
            Some(saved) => {
                if let Err(e) = saved {
                    self.problem(&format!("cannot write the chat session map: {e}"));
                }
                self.drop_natives(&[session]).await;
                true
            }
        }
    }

    /// Registers chat session `session` if this process has not yet; a failure is logged
    /// and retried by the presence loop. The process session is the presence loop's.
    async fn ensure_registered(&self, session: SessionId) {
        if session == self.inner.config.session_id {
            return;
        }
        let registered = self
            .inner
            .native_seen
            .lock()
            .expect("seen lock")
            .get(&session)
            .is_some_and(|s| s.registered);
        if registered {
            return;
        }
        let Ok(http) = reqwest::Client::builder()
            .default_headers(self.inner.config.client_headers())
            .timeout(HTTP_TIMEOUT)
            .build()
        else {
            return;
        };
        let ok = self.presence_round(&http, session, false).await;
        self.mark_registered(session, ok);
    }

    fn mark_registered(&self, session: SessionId, registered: bool) {
        if let Some(s) = self
            .inner
            .native_seen
            .lock()
            .expect("seen lock")
            .get_mut(&session)
        {
            s.registered = registered;
        }
    }

    /// Reads the cursor without keeping a mutex guard in an async state machine.
    fn urgent_notice_cursor(&self, session: SessionId) -> Option<Option<String>> {
        let states = self.inner.urgent_notices_seen.try_lock().ok()?;
        Some(states.get(&session).and_then(|state| state.after.clone()))
    }

    /// The identity headers for `session` plus, when given, the workspace headers
    /// (percent-encoded).
    fn headers(
        &self,
        session: SessionId,
        ws: Option<&workspace::Detected>,
    ) -> HashMap<HeaderName, HeaderValue> {
        let mut headers = self.identity_headers(session);
        if self
            .inner
            .harness_skills
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            headers.insert(
                HeaderName::from_static(crate::shared::protocol::SKILLS_HEADER),
                HeaderValue::from_static("mcp"),
            );
        }
        if let Some(ws) = ws {
            let mut put = |name: &'static str, value: &str| {
                if let Ok(v) = HeaderValue::from_str(&workspace::encode(value)) {
                    headers.insert(HeaderName::from_static(name), v);
                }
            };
            put(workspace::CWD_HEADER, &ws.cwd);
            if let Some(w) = &ws.worktree {
                put(workspace::WORKTREE_HEADER, w);
            }
            if let Some(b) = &ws.branch {
                put(workspace::BRANCH_HEADER, b);
            }
        }
        headers
    }

    fn identity_headers(&self, session: SessionId) -> HashMap<HeaderName, HeaderValue> {
        let c = &self.inner.config;
        let mut headers = HashMap::new();
        let mut put = |name: &'static str, value: &str| {
            if let Ok(v) = HeaderValue::from_str(value) {
                headers.insert(HeaderName::from_static(name), v);
            }
        };
        put(
            crate::version::CLIENT_VERSION_HEADER,
            crate::version::VERSION,
        );
        put(HARNESS_HEADER, &c.harness);
        put(HOST_HEADER, &c.host);
        put(SESSION_HEADER, &session.to_string());
        if let Some(p) = &c.project_key {
            put(PROJECT_HEADER, p);
        }
        if let Some(f) = &c.folder {
            put(FOLDER_HEADER, f);
        }
        if let Some(s) = &c.scope {
            put(crate::shared::protocol::SCOPE_HEADER, s);
        }
        headers
    }

    /// `session`'s live MCP client to `/mcp`, connecting first if there is none. With `ws`,
    /// the connection must carry that workspace in its headers: one made with another (or
    /// none) is replaced. Headers are fixed per connection, so a changed branch costs one
    /// reconnect; the session stays the same (`X-Axl-Session`).
    async fn upstream(
        &self,
        session: SessionId,
        ws: Option<workspace::Detected>,
    ) -> Result<Arc<Upstream>, String> {
        if let Some(reason) = self.too_old() {
            return Err(reason);
        }
        let token = self.inner.config.token()?;
        let mut slots = self.inner.upstream.lock().await;
        if let Some((c, sent)) = slots.get(&session).filter(|(c, _)| !c.is_closed())
            && (ws.is_none() || ws == *sent)
        {
            return Ok(c.clone());
        }
        // Keep sending the last workspace on a plain reconnect.
        let ws = ws.or_else(|| slots.get(&session).and_then(|(_, sent)| sent.clone()));
        if let Some((old, _)) = slots.remove(&session) {
            // Replaced, not failed: close the old session in the background.
            tokio::spawn(async move {
                if let Ok(old) = Arc::try_unwrap(old) {
                    let _ = old.cancel().await;
                }
            });
        }
        let url = format!("{}/mcp", self.inner.config.server_url);
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url.as_str())
                .auth_header(token)
                .custom_headers(self.headers(session, ws.as_ref())),
        );
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("axle-bridge", env!("CARGO_PKG_VERSION")),
        );
        let connected = match tokio::time::timeout(CONNECT_TIMEOUT, client.serve(transport)).await {
            Err(_) => return Err(format!("server at {url} did not answer within 10 s")),
            Ok(Err(e)) => {
                // A 426 is one reason a connect fails: the probe says whether it was.
                drop(slots);
                if let Some(reason) = self.probe_too_old().await {
                    return Err(reason);
                }
                return Err(format!("cannot reach the server at {url}: {e}"));
            }
            Ok(Ok(c)) => c,
        };
        let connected = Arc::new(connected);
        slots.insert(session, (connected.clone(), ws));
        Ok(connected)
    }

    /// Why the server refuses this axl, if it does.
    fn too_old(&self) -> Option<String> {
        self.inner.too_old.lock().expect("version lock").clone()
    }

    /// Records that the server needs `min_client` or newer (`None`: it accepted us).
    fn set_too_old(&self, min_client: Option<&str>) -> Option<String> {
        let reason = min_client.map(|min| bridge_too_old_text(&self.inner.config.server_url, min));
        *self.inner.too_old.lock().expect("version lock") = reason.clone();
        reason
    }

    /// `GET /healthz` and its version headers: the too-old reason when this axl is below
    /// the server's `min_client`. Anything else (no answer, no headers) is `None`.
    async fn probe_too_old(&self) -> Option<String> {
        let http = reqwest::Client::builder()
            .default_headers(crate::version::client_headers())
            .timeout(Duration::from_secs(3))
            .build()
            .ok()?;
        let url = format!("{}/healthz", self.inner.config.server_url);
        let res = http.get(url).send().await.ok()?;
        let server = crate::version::ServerVersions::from_headers(res.headers())?;
        (server.compat()? == crate::version::Compat::TooOld)
            .then(|| self.set_too_old(Some(&server.min_client)))
            .flatten()
    }

    /// The sessions that have a cached upstream connection now. For tests.
    #[doc(hidden)]
    pub async fn upstream_sessions(&self) -> Vec<SessionId> {
        let mut ids: Vec<_> = self.inner.upstream.lock().await.keys().copied().collect();
        ids.sort();
        ids
    }

    /// Closes and drops the upstream connections of `sessions` (idle chats). Their session
    /// ids stay mapped, so a chat that comes back reconnects as the same session.
    async fn evict(&self, sessions: &[SessionId]) {
        if sessions.is_empty() {
            return;
        }
        let mut slots = self.inner.upstream.lock().await;
        for session in sessions {
            if let Some((old, _)) = slots.remove(session) {
                tokio::spawn(async move {
                    if let Ok(old) = Arc::try_unwrap(old) {
                        let _ = old.cancel().await;
                    }
                });
            }
        }
    }

    /// Drops `client` as the cached connection (the next call reconnects).
    async fn discard(&self, client: &Arc<Upstream>) {
        self.inner
            .upstream
            .lock()
            .await
            .retain(|_, (c, _)| !Arc::ptr_eq(c, client));
    }

    /// Forwards one call. `Err` (the server is unusable) only for transport failures and
    /// timeouts, which also drop the connection.
    /// For Codex: records what this call says about the bridge's thread (codex_binding):
    /// the thread its `_meta` names, if any, and the call itself, which a PostToolUse hook
    /// can match to tie its thread to exactly this bridge.
    fn note_codex_call(
        &self,
        request: &CallToolRequestParams,
        meta: &serde_json::Map<String, serde_json::Value>,
    ) {
        let c = &self.inner.config;
        let Some(home) = c.home.as_deref().filter(|_| c.harness == "codex") else {
            return;
        };
        let pid = std::os::unix::process::parent_id();
        if let Some(thread) = codex_binding::meta_thread(meta) {
            codex_binding::record_meta(home, pid, c.session_id, &thread);
        }
        // A hook's bind probe is not the model's call: a PostToolUse never matches it.
        if codex_binding::is_probe(&request.name, meta) {
            return;
        }
        let args = request.arguments.clone().map_or(
            serde_json::Value::Object(Default::default()),
            serde_json::Value::Object,
        );
        codex_binding::record_call(
            home,
            pid,
            c.session_id,
            &request.name,
            &args,
            time::OffsetDateTime::now_utc().unix_timestamp(),
        );
    }

    async fn forward(
        &self,
        session: SessionId,
        request: CallToolRequestParams,
    ) -> Result<CallToolResult, String> {
        let ws = if WORKSPACE_TOOLS.contains(&request.name.as_ref()) {
            Some(workspace::detect(&self.inner.config.cwd).await)
        } else {
            None
        };
        let client = self.upstream(session, ws).await?;
        match tokio::time::timeout(CALL_TIMEOUT, client.call_tool(request)).await {
            Ok(Ok(result)) => Ok(result),
            // The server answered with a JSON-RPC error (an unknown tool, say): that is its
            // answer to this call, and the connection is fine.
            Ok(Err(ServiceError::McpError(e))) => {
                Ok(CallToolResult::error(vec![ContentBlock::text(
                    e.message.to_string(),
                )]))
            }
            Ok(Err(e)) => {
                self.discard(&client).await;
                Err(format!("call to the server failed: {e}"))
            }
            Err(_) => {
                self.discard(&client).await;
                Err("the server did not answer within 60 s".to_string())
            }
        }
    }

    // ------------------------------------------------------------ presence

    /// Re-reads the server's state now rather than on the next timer: every wake stream
    /// reopens (replaying what it missed and reconciling mail) and the presence loop
    /// heartbeats, so the server sees the session live and sends what it held for it. Sent
    /// after the machine resumes from sleep and by the safety poll (`wake::poll_loop`).
    pub fn poll_now(&self) {
        self.inner.poll.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Registers the session, then heartbeats every `heartbeat` (30 s by default); while
    /// unregistered (no token, server down, rejected) it retries on the same schedule. A
    /// failing (even panicking) round never ends the loop; it runs until the process ends.
    pub async fn presence_loop(self) {
        let http = match reqwest::Client::builder()
            .default_headers(self.inner.config.client_headers())
            .timeout(HTTP_TIMEOUT)
            .build()
        {
            Ok(h) => h,
            Err(e) => {
                self.problem(&format!("cannot build an HTTP client: {e}"));
                return;
            }
        };
        let process = self.inner.config.session_id;
        // A resumed bridge's session is registered already: heartbeat it (a server that
        // forgot it answers 404, and it registers again).
        let mut registered = self.inner.config.resumed;
        // OpenCode has no SessionStart hook: its bridge reports the installed plugins once,
        // when the session is registered (`hook::plugins::read_opencode`).
        let mut plugins_due = self.inner.config.harness == "opencode";
        let mut tick = tokio::time::interval(self.inner.config.heartbeat);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut poll = self.inner.poll.subscribe();
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                Ok(()) = poll.changed() => tick.reset(),
            }
            registered = self.guarded_round(&http, process, registered).await;
            if registered && plugins_due {
                plugins_due = false;
                if let Some(plugins) = self
                    .inner
                    .config
                    .home
                    .as_deref()
                    // A panic on an odd config entry must not end the presence loop.
                    .and_then(|home| {
                        std::panic::catch_unwind(|| crate::hook::plugins::read_opencode(home))
                            .ok()
                            .flatten()
                    })
                {
                    let body = json!({ "session_id": process, "plugins": plugins });
                    let _ = self.post(&http, "plugin-installs", body).await;
                }
            }
            let (due, idle) = due_natives(
                &self.inner.native_seen.lock().expect("seen lock"),
                Instant::now(),
                self.inner.config.native_idle,
            );
            self.evict(&idle).await;
            for (session, was) in due {
                let now = self.guarded_round(&http, session, was).await;
                self.mark_registered(session, now);
            }
        }
    }

    /// `presence_round`, where a panic counts as unregistered.
    async fn guarded_round(
        &self,
        http: &reqwest::Client,
        session: SessionId,
        registered: bool,
    ) -> bool {
        match AssertUnwindSafe(self.presence_round(http, session, registered))
            .catch_unwind()
            .await
        {
            Ok(registered) => registered,
            Err(_) => {
                self.problem("presence round failed unexpectedly; retrying");
                false
            }
        }
    }

    /// One heartbeat (when `registered`) or registration of `session`; whether it is now
    /// registered. The hooks' turn report and the wake channel belong to the process
    /// session only.
    async fn presence_round(
        &self,
        http: &reqwest::Client,
        session: SessionId,
        registered: bool,
    ) -> bool {
        let c = &self.inner.config;
        let process = session == c.session_id;
        if registered {
            // The hooks' last turn report rides along, so one the server missed heals here.
            let exact = if process {
                self.adapter_turn().await
            } else {
                None
            };
            let turn = match exact {
                Some(exact) => Some((exact, Some(time::OffsetDateTime::now_utc()))),
                None => self
                    .inner
                    .turn_file
                    .as_deref()
                    .filter(|_| process)
                    .and_then(session_file::read_turn_at),
            };
            // The bridge reads no unread count or leases back: a Postgres server skips them.
            let mut body = json!({ "session_id": session, "summary": false });
            let (check_workspace, cached_live) =
                self.inner.lease_check.begin(session, Instant::now());
            let live = if check_workspace {
                let result = self.local_workspace_live(http, session).await;
                self.inner.lease_check.finish(session, result);
                result
            } else {
                cached_live
            };
            if let Some(live) = live {
                body["workspace_live"] = json!(live);
            }
            if let Some((turn, at)) = turn {
                body["turn_state"] = json!(turn);
                // Sent as written, so the server can drop it if a newer report arrived.
                if let Some(at) = at.and_then(|at| {
                    at.format(&time::format_description::well_known::Rfc3339)
                        .ok()
                }) {
                    body["turn_state_at"] = json!(at);
                }
            }
            let channel = self.wake_channel(session);
            if channel != WakeChannel::None {
                body["wake_channel"] = json!(channel);
            }
            if process && let Some(d) = self.pane_driver() {
                body["driver"] = json!({ "driver": d.kind(), "pane_id": d.pane() });
                body["driver_usable"] = json!(d.usable().await);
            }
            match self.post(http, "heartbeat", body).await {
                Ok(()) => {
                    if process {
                        self.report_limits(http).await;
                    }
                    return true;
                }
                // The server forgot the session (e.g. a fresh database): register again.
                Err(Rejected::NotFound) => {}
                Err(Rejected::Other(reason)) => {
                    self.problem(&reason);
                    return true;
                }
            }
        }
        let body = json!({
            "session_id": session,
            "host": c.host,
            "harness": c.harness,
            "project_key": c.project_key,
            "folder": c.folder,
            // The harness process: session handoff re-keys work by it.
            "harness_pid": std::os::unix::process::parent_id(),
        });
        match self.post(http, "register", body).await {
            Ok(()) => {
                self.recovered();
                true
            }
            Err(Rejected::NotFound) => {
                self.problem("register: the server has no /v1/register");
                false
            }
            Err(Rejected::Other(reason)) => {
                self.problem(&reason);
                false
            }
        }
    }

    async fn local_workspace_live(
        &self,
        http: &reqwest::Client,
        session: SessionId,
    ) -> Option<bool> {
        #[derive(serde::Deserialize)]
        struct Lease {
            workspace_host: Option<String>,
            workspace_path: Option<String>,
        }
        let token = self.inner.config.token().ok()?;
        let url = format!("{}/v1/leases", self.inner.config.server_url);
        let leases: Vec<Lease> = http
            .get(url)
            .bearer_auth(token)
            .header(SESSION_HEADER, session.to_string())
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let host = &self.inner.config.host;
        let cutoff = std::time::SystemTime::now().checked_sub(Duration::from_secs(10 * 60))?;
        for lease in leases {
            let Some(workspace_host) = lease.workspace_host else {
                continue;
            };
            let Some(path) = lease.workspace_path else {
                continue;
            };
            if recent_worktree_activity(&workspace_host, host, Path::new(&path), cutoff) {
                return Some(true);
            }
        }
        Some(false)
    }

    /// Sends the harness's newest rate-limit reading, when there is one the server has not
    /// had: the wake adapter's (the Codex app-server poll). Fail-open: a refusal or an outage
    /// is not a bridge problem, and the reading is dropped (a newer one follows).
    async fn report_limits(&self, http: &reqwest::Client) {
        let adapter = self.inner.adapter.lock().expect("adapter lock").clone();
        if let Some(adapter) = &adapter
            && let Some(reading) = adapter.limits().await
            && let Ok(body) = serde_json::to_value(&reading)
        {
            let _ = self.post(http, "limits", body).await;
        }
        let unsent = self.inner.models_unsent.lock().expect("models lock").take();
        if let Some(models) = unsent {
            self.report_models(http, models).await;
        }
        if let Some(adapter) = &adapter
            && let Some(models) = adapter.models().await
        {
            self.report_models(http, models).await;
        }
        self.probe_claude_models(http);
        if let Some(body) = self.statusline_limits() {
            let _ = self.post(http, "limits", body).await;
        }
    }

    /// Claude Code lists its models only to a probe of its own: run in the background (it
    /// can take seconds), one at a time, until one succeeds or `CLAUDE_PROBE_TRIES` failed.
    fn probe_claude_models(&self, http: &reqwest::Client) {
        use std::sync::atomic::Ordering::SeqCst;
        let inner = &self.inner;
        if inner.config.harness != "claude-code"
            || inner.claude_probe_done.load(SeqCst)
            || inner.claude_probe_tries.load(SeqCst) >= CLAUDE_PROBE_TRIES
            || inner.claude_probe_running.swap(true, SeqCst)
        {
            return;
        }
        let Some(bin) = models::find_claude(std::env::var("PATH").ok().as_deref()) else {
            inner.claude_probe_done.store(true, SeqCst);
            inner.claude_probe_running.store(false, SeqCst);
            return;
        };
        inner.claude_probe_tries.fetch_add(1, SeqCst);
        let (bridge, http) = (self.clone(), http.clone());
        tokio::spawn(async move {
            if let Some(models) = models::probe_claude(&bin, models::CLAUDE_PROBE_TIMEOUT).await {
                bridge.inner.claude_probe_done.store(true, SeqCst);
                bridge.report_models(&http, models).await;
            }
            bridge.inner.claude_probe_running.store(false, SeqCst);
        });
    }

    /// Sends the harness's models (`POST /v1/models`); fail-open like the limits, but a
    /// failed send is kept and sent again after the next heartbeat.
    async fn report_models(
        &self,
        http: &reqwest::Client,
        models: Vec<crate::shared::models::ReportedModel>,
    ) {
        let session = self.inner.config.session_id;
        let harness = &self.inner.config.harness;
        let body = json!({ "session_id": session, "harness": harness, "models": models });
        if self.post(http, "models", body).await.is_err() {
            *self.inner.models_unsent.lock().expect("models lock") = Some(models);
        }
    }

    /// The statusline's limits file as a `POST /v1/limits` body, when it changed since it
    /// was last sent and the last send is at least `LIMITS_FILE_EVERY` ago.
    fn statusline_limits(&self) -> Option<serde_json::Value> {
        let path = self.inner.limits_file.as_deref()?;
        let bytes = std::fs::read(path).ok()?;
        let mut sent = self.inner.limits_sent.lock().expect("limits lock");
        if sent.0.as_deref() == Some(bytes.as_slice())
            || sent.1.is_some_and(|at| at.elapsed() < LIMITS_FILE_EVERY)
        {
            return None;
        }
        *sent = (Some(bytes.clone()), Some(Instant::now()));
        let file: crate::statusline::LimitsFile = serde_json::from_slice(&bytes).ok()?;
        let c = &self.inner.config;
        serde_json::to_value(crate::usage::limits::WireLimits {
            session_id: c.session_id,
            harness: c.harness.clone(),
            account_ref: file.account_ref,
            account_name: file.account_name,
            source: file.source,
            plan: file.plan,
            stop: None,
            observed_at: file.observed_at,
            windows: file.windows,
        })
        .ok()
    }

    async fn post(
        &self,
        http: &reqwest::Client,
        what: &str,
        body: serde_json::Value,
    ) -> Result<(), Rejected> {
        let token = self.inner.config.token().map_err(Rejected::Other)?;
        let url = format!("{}/v1/{what}", self.inner.config.server_url);
        let response = http
            .post(&url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|e| Rejected::Other(format!("cannot reach the server at {url}: {e}")))?;
        let status = response.status();
        if status.is_success() {
            // The server accepts this axl (again, after a rollback of its minimum).
            self.set_too_old(None);
            return Ok(());
        }
        if status == StatusCode::NOT_FOUND {
            return Err(Rejected::NotFound);
        }
        if status == StatusCode::UPGRADE_REQUIRED {
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            let min = body
                .get("min_client")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("a newer version");
            let reason = self.set_too_old(Some(min)).unwrap_or_default();
            return Err(Rejected::Other(reason));
        }
        let body = response.text().await.unwrap_or_default();
        let detail: String = body.chars().take(200).collect();
        Err(Rejected::Other(format!(
            "{what} rejected ({status}): {detail}"
        )))
    }

    /// Checks that an autonomy wake still owns a live reservation before delivering it.
    /// A missing route, failed request, or malformed response is returned to the caller so
    /// autonomy wakes fail closed.
    async fn validate_wake(
        &self,
        http: &reqwest::Client,
        session: SessionId,
        wake_id: &str,
    ) -> Result<bool, Rejected> {
        let token = self.inner.config.token().map_err(Rejected::Other)?;
        let url = format!("{}/v1/wake/validate", self.inner.config.server_url);
        let response = http
            .post(&url)
            .bearer_auth(token)
            .json(&json!({ "session_id": session, "wake_id": wake_id }))
            .send()
            .await
            .map_err(|e| Rejected::Other(format!("cannot reach the server at {url}: {e}")))?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Err(Rejected::NotFound);
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let detail: String = body.chars().take(200).collect();
            return Err(Rejected::Other(format!(
                "wake validation rejected ({status}): {detail}"
            )));
        }
        response
            .json::<serde_json::Value>()
            .await
            .map_err(|e| Rejected::Other(format!("wake validation response was invalid: {e}")))?
            .get("valid")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| Rejected::Other("wake validation response omitted `valid`".into()))
    }
}

fn recent_worktree_activity(
    workspace_host: &str,
    own_host: &str,
    root: &Path,
    cutoff: std::time::SystemTime,
) -> bool {
    if workspace_host != own_host {
        return false;
    }
    let dotgit = root.join(".git");
    let gitdir = match std::fs::metadata(&dotgit) {
        Ok(meta) if meta.is_dir() => dotgit,
        Ok(_) => {
            let Ok(text) = std::fs::read_to_string(&dotgit) else {
                return false;
            };
            let Some(value) = text.trim().strip_prefix("gitdir: ") else {
                return false;
            };
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        }
        Err(_) => return false,
    };
    ["HEAD", "index", "logs/HEAD"].into_iter().any(|relative| {
        std::fs::metadata(gitdir.join(relative))
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .is_some_and(|modified| modified >= cutoff)
    })
}

impl Bridge {
    /// Whether direct mail newer than `after` would wake `session` now (`POST
    /// /v1/wake/pending`). A server without the route answers `Rejected::NotFound`.
    async fn wake_pending(
        &self,
        http: &reqwest::Client,
        session: SessionId,
        after: uuid::Uuid,
    ) -> Result<wake::PendingMail, Rejected> {
        use std::sync::atomic::Ordering;
        if self.inner.wake_pending_missing.load(Ordering::SeqCst) {
            return Err(Rejected::NotFound);
        }
        let token = self.inner.config.token().map_err(Rejected::Other)?;
        let url = format!("{}/v1/wake/pending", self.inner.config.server_url);
        let response = http
            .post(&url)
            .bearer_auth(token)
            .json(&json!({ "session_id": session, "after": after }))
            .send()
            .await
            .map_err(|e| Rejected::Other(format!("cannot reach the server at {url}: {e}")))?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            // A route this server lacks is a bare 404; an unknown session's names its error
            // and says nothing about the other sessions.
            let body = response.text().await.unwrap_or_default();
            if serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("error").cloned())
                .is_none()
            {
                self.inner
                    .wake_pending_missing
                    .store(true, Ordering::SeqCst);
            }
            return Err(Rejected::NotFound);
        }
        if !status.is_success() {
            return Err(Rejected::Other(format!(
                "wake reconcile rejected ({status})"
            )));
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| Rejected::Other(format!("wake reconcile answer was invalid: {e}")))?;
        let number = |key: &str| {
            body.get(key)
                .and_then(serde_json::Value::as_u64)
                .and_then(|c| u32::try_from(c).ok())
                .unwrap_or(0)
        };
        Ok(
            if body.get("wake").and_then(serde_json::Value::as_bool) == Some(true) {
                wake::PendingMail::Wake {
                    count: number("count").max(1),
                    held: number("held"),
                    newest: body
                        .get("cursor")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                }
            } else if number("held") > 0 {
                wake::PendingMail::Held
            } else {
                wake::PendingMail::Nothing
            },
        )
    }
}

enum Rejected {
    NotFound,
    Other(String),
}

/// What every tool call answers while the server refuses this axl as too old.
fn bridge_too_old_text(server_url: &str, min_client: &str) -> String {
    format!(
        "this axl ({}) is older than the server at {server_url} accepts (it needs {min_client} \
         or newer). Ask the human to run `axl upgrade`, then restart this session.",
        crate::version::VERSION
    )
}

/// `whoami`'s answer with `client` added: this bridge's axl version, the cached latest
/// release, whether this axl is outdated and the command to upgrade it
/// (`latest_release::client_view`). Added here, like the identity headers, because only the
/// machine knows which axl runs; the cache is read, never the network. An error, or an
/// answer that is not a JSON object, passes through unchanged.
pub fn with_client_view(mut result: CallToolResult, home: Option<&Path>) -> CallToolResult {
    if result.is_error == Some(true) {
        return result;
    }
    let Some(ContentBlock::Text(text)) = result.content.first_mut() else {
        return result;
    };
    let Ok(serde_json::Value::Object(mut map)) = serde_json::from_str(&text.text) else {
        return result;
    };
    map.insert(
        "client".to_string(),
        crate::latest_release::client_view(home),
    );
    text.text = serde_json::Value::Object(map).to_string();
    result
}

fn unavailable(reason: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!("{UNAVAILABLE}: {reason}"))])
}

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .enable_skills()
                .build(),
        )
        .with_server_info(Implementation::new("axle", env!("CARGO_PKG_VERSION")))
        .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.note_harness(&context);
        // With the session off no request reaches the server. A one-shot run lists the
        // server's tools (an embedder's too): listing resolves no caller, so it enrols nothing.
        if self.inner.config.enrol == Enrol::Never {
            return Ok(ListToolsResult::with_all_items(
                crate::shared::catalog::tools(),
            ));
        }
        let fetch = async {
            match self.upstream(self.inner.config.session_id, None).await {
                Ok(client) => {
                    match tokio::time::timeout(CALL_TIMEOUT, client.list_all_tools()).await {
                        Ok(Ok(tools)) => Some(tools),
                        _ => {
                            self.discard(&client).await;
                            None
                        }
                    }
                }
                Err(reason) => {
                    self.problem(&reason);
                    None
                }
            }
        };
        // A one-shot run is not held up by an outage: it waits briefly, then lists the catalog.
        let remote = if self.inner.config.enrol == Enrol::AtStart {
            fetch.await
        } else {
            tokio::time::timeout(ONE_SHOT_LIST_TIMEOUT, fetch)
                .await
                .ok()
                .flatten()
        };
        Ok(ListToolsResult::with_all_items(
            remote.unwrap_or_else(crate::shared::catalog::tools),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // rmcp moves the request's `_meta` into the context; a client that kept it on the
        // params is read too.
        self.note_harness(&context);
        let meta: serde_json::Map<String, serde_json::Value> = match request.meta.as_ref() {
            Some(meta) if context.meta.is_empty() => (***meta).clone(),
            _ => (**context.meta).clone(),
        };
        match &self.inner.config.enrol {
            Enrol::Never => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    crate::session_mode::SESSION_OFF,
                )])
                .into());
            }
            Enrol::OnFirstCall(_) => self.start_late_presence(),
            Enrol::AtStart => {}
        }
        self.note_codex_call(&request, &meta);
        // A hook's bind probe (codex_binding): the meta is recorded above; it is answered
        // here, never forwarded, so it works with the server down and costs it nothing.
        if codex_binding::is_probe(&request.name, &meta) {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                codex_binding::PROBE_ANSWER,
            )])
            .into());
        }
        let mut session = self.session_for(&meta).await;
        let mut result = self.call_as(session, request.clone()).await;
        // A mapped chat session the server says belongs to another token (one left from
        // before a token change): forget it and retry once as a new session.
        if session != self.inner.config.session_id
            && crate::shared::protocol::error_code(&result)
                == Some(crate::shared::protocol::SESSION_TOKEN_MISMATCH)
            && self.forget_native(session).await
        {
            session = self.session_for(&meta).await;
            result = self.call_as(session, request.clone()).await;
        }
        if request.name == codex_binding::PROBE_TOOL {
            result = with_client_view(result, self.inner.config.home.as_deref());
        }
        Ok(result.into())
    }

    /// SEP-2640 `skills/list`, forwarded: the server answers for this session's project.
    async fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListSkillsResult, ErrorData> {
        if self.inner.config.enrol == Enrol::Never {
            return Ok(Default::default());
        }
        self.note_harness(&context);
        self.forward_skills(|c| async move { c.list_skills(request).await })
            .await
    }

    async fn get_skill(
        &self,
        request: rmcp::model::GetSkillRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetSkillResult, ErrorData> {
        self.note_harness(&context);
        self.forward_skills(|c| async move { c.get_skill(request).await })
            .await
    }

    /// `resources/read` of a skill file, forwarded.
    async fn read_resource(
        &self,
        request: rmcp::model::ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ReadResourceResponse, ErrorData> {
        self.note_harness(&context);
        self.forward_skills(|c| async move { c.read_resource(request).await })
            .await
            .map(Into::into)
    }
}

impl Bridge {
    /// Records whether the harness declared the MCP Skills extension (its capabilities come
    /// with every request), before any upstream connection is made for it.
    /// The first request also leaves the answer on disk for the next SessionStart hook of this
    /// harness, which runs before negotiation (best effort).
    fn note_harness(&self, context: &RequestContext<RoleServer>) {
        let declared =
            crate::shared::protocol::skills_negotiated(context.client_capabilities().as_ref());
        if declared {
            self.inner
                .harness_skills
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if self
            .inner
            .skills_marker_set
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let Some(path) = self
            .inner
            .config
            .home
            .as_deref()
            .and_then(|h| session_file::skills_marker_path(h, &self.inner.config.harness))
        else {
            return;
        };
        if declared {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, b"");
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }

    /// One skills request to the server as this process's session. The server's JSON-RPC
    /// error is passed on as is; a failed connection is an internal error.
    async fn forward_skills<T, F>(
        &self,
        send: impl FnOnce(Arc<Upstream>) -> F,
    ) -> Result<T, ErrorData>
    where
        F: Future<Output = Result<T, ServiceError>>,
    {
        if self.inner.config.enrol == Enrol::Never {
            return Err(ErrorData::invalid_params(
                crate::session_mode::SESSION_OFF,
                None,
            ));
        }
        let client = self
            .upstream(self.inner.config.session_id, None)
            .await
            .map_err(|reason| {
                ErrorData::internal_error(format!("{UNAVAILABLE}: {reason}"), None)
            })?;
        match tokio::time::timeout(CALL_TIMEOUT, send(client.clone())).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(ServiceError::McpError(e))) => Err(e),
            Ok(Err(e)) => {
                self.discard(&client).await;
                Err(ErrorData::internal_error(
                    format!("{UNAVAILABLE}: call to the server failed: {e}"),
                    None,
                ))
            }
            Err(_) => {
                self.discard(&client).await;
                Err(ErrorData::internal_error(
                    format!("{UNAVAILABLE}: the server did not answer within 60 s"),
                    None,
                ))
            }
        }
    }

    /// `Enrol::OnFirstCall`: starts the presence loop (it registers at once) unless a
    /// call already did.
    fn start_late_presence(&self) {
        let mut late = self.inner.late_presence.lock().expect("presence lock");
        if late.is_none() {
            *late = Some(tokio::spawn(self.clone().presence_loop()));
        }
    }

    /// Registers `session` if it is a new chat session, then forwards one call as it.
    async fn call_as(&self, session: SessionId, request: CallToolRequestParams) -> CallToolResult {
        self.ensure_registered(session).await;
        match self.forward(session, request).await {
            Ok(result) => {
                self.recovered();
                let result = self.with_urgent_notice(session, result).await;
                self.with_usage_warning(session, result).await
            }
            Err(reason) => {
                self.problem(&reason);
                unavailable(&reason)
            }
        }
    }

    async fn with_usage_warning(
        &self,
        session: SessionId,
        result: CallToolResult,
    ) -> CallToolResult {
        let (Some(home), Ok(token)) =
            (self.inner.config.home.as_deref(), self.inner.config.token())
        else {
            return result;
        };
        let Ok(http) = reqwest::Client::builder()
            .default_headers(self.inner.config.client_headers())
            .timeout(Duration::from_secs(3))
            .build()
        else {
            return result;
        };
        let url = format!("{}/v1/session/usage-warnings", self.inner.config.server_url);
        let Ok(response) = http
            .get(url)
            .headers(self.identity_headers(session).into_iter().collect())
            .bearer_auth(token)
            .send()
            .await
        else {
            return result;
        };
        if !response.status().is_success() {
            return result;
        }
        let Ok(Some(snapshot)) = response
            .json::<Option<crate::shared::limits::UsageWarningSnapshot>>()
            .await
        else {
            return result;
        };
        let path = session_file::usage_warning_path(home, session);
        let Ok(reservations) = crate::hook::usage_warning::reserve(&path, &snapshot) else {
            return result;
        };
        let Some(text) = crate::hook::usage_warning::line(&snapshot, &reservations) else {
            return result;
        };
        let notice = crate::hook::Notice {
            kind: crate::hook::NoticeKind::Usage,
            id: reservations
                .iter()
                .map(|r| r.crossing_id.as_str())
                .collect::<Vec<_>>()
                .join(","),
            text,
        };
        let (result, emitted) = append_usage_notice(result, notice);
        let _ = crate::hook::usage_warning::finish(&path, &reservations, emitted);
        result
    }

    /// Appends urgent unread mail to one successful tool result for hookless harnesses.
    /// Every failure leaves the tool result untouched.
    async fn with_urgent_notice(
        &self,
        session: SessionId,
        result: CallToolResult,
    ) -> CallToolResult {
        if hook_delivers_mail(&self.inner.config.harness) {
            return result;
        }
        let Ok(token) = self.inner.config.token() else {
            return result;
        };
        let Ok(http) = reqwest::Client::builder()
            .default_headers(self.inner.config.client_headers())
            .timeout(Duration::from_secs(3))
            .build()
        else {
            return result;
        };
        let Some(start_after) = self.urgent_notice_cursor(session) else {
            return result;
        };
        let mut items = Vec::new();
        let mut after = start_after.clone();
        for _ in 0..5 {
            let mut url = format!(
                "{}/v1/inbox/summary?limit=100&min_importance=urgent",
                self.inner.config.server_url
            );
            if let Some(id) = &after {
                url.push_str("&after=");
                url.push_str(id);
            }
            let Ok(response) = http
                .get(url)
                .headers(self.identity_headers(session).into_iter().collect())
                .bearer_auth(&token)
                .send()
                .await
            else {
                return result;
            };
            if !response.status().is_success() {
                return result;
            }
            let Ok(page) = response.json::<Vec<crate::hook::Item>>().await else {
                return result;
            };
            if page.is_empty() {
                break;
            }
            after = page.last().map(|item| item.id.clone());
            let done = page.len() < 100;
            items.extend(page);
            if done {
                break;
            }
        }
        // Lock contention is fail-open; the next tool call can try again.
        let Ok(mut seen) = self.inner.urgent_notices_seen.try_lock() else {
            return result;
        };
        append_urgent_notice(
            result,
            session,
            items,
            start_after.as_deref(),
            after,
            &mut seen,
        )
    }
}

// ---------------------------------------------------------------- run

/// Runs the bridge until stdin closes or `stop` resolves, then removes the session file.
/// Never fails: every problem is logged and the bridge keeps serving (or exits cleanly).
pub async fn run(harness: &str, stop: impl Future<Output = ()>) {
    let env = Env::from_process();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let start = reexec::Start::detect(env.get(reexec::RESUME_ENV), std::process::id());
    let mut config = Config::resolve(harness, &cwd, &env);
    if let Some(r) = start.resumed() {
        // Only an enrolled bridge switches in place: the one it took over from was one.
        config.apply_resume(r);
    }
    // Codex starts its MCP servers for `codex exec` and `codex review` too, with only a few
    // environment variables: its own arguments tell a one-shot run. A fleet run is a session.
    if config.enrol == Enrol::AtStart
        && !config.resumed
        && config.harness == "codex"
        && let Some(command) = crate::session_mode::one_shot_unless_fleet(
            std::os::unix::process::parent_id(),
            env.get(crate::shared::fleet::RUN_ENV),
        )
    {
        config.enrol = Enrol::OnFirstCall(command);
    }
    if config.enrol != Enrol::AtStart {
        return run_unenrolled(config, start, stop).await;
    }
    let watch = reexec::enabled(env.get(reexec::AUTO_ENV))
        .then(|| watch_setup(&env, &cwd, start.resumed()))
        .flatten();
    // A Codex bridge marks itself live, so a hook can tell whether its thread can be tied
    // to exactly one bridge under the shared daemon.
    let session_id = config.session_id;
    let codex_mark = config.home.clone().filter(|home| {
        config.harness == "codex"
            && codex_binding::mark_bridge(home, std::os::unix::process::parent_id(), session_id)
                .is_ok()
    });
    let session_file = match &config.home {
        None => {
            eprintln!("axl: HOME is not set; not writing a session file");
            None
        }
        Some(home) => {
            // Files of harnesses killed before their bridge could clean up; never a live pid.
            session_file::sweep_dead(home);
            let path = session_file::path(home, config.state_pid());
            match SessionFile::write(path, &config.session_info()) {
                Ok(f) => Some(f),
                Err(e) => {
                    eprintln!("axl: cannot write the session file: {e}");
                    None
                }
            }
        }
    };
    let adapter: Arc<dyn wake::WakeAdapter> =
        Arc::from(wake::select_adapter(&config, &env, config.state_pid()));
    let bridge = Bridge::new(config);
    if let Some(r) = start.resumed() {
        bridge.restore_chats(&r.chats);
        bridge.inner.busy.restore(r.deferred.clone());
        bridge.resume_listeners(r.listeners_stopped_ms, &r.seen);
        bridge.restore_wake_books(r.wake_books.clone());
        reexec::reap(r.children.clone());
    }
    let presence = tokio::spawn(bridge.clone().presence_loop());
    let polls = tokio::spawn(wake::poll_loop(bridge.clone()));
    let wakes = if bridge.inner.config.harness == "opencode" {
        tokio::spawn(adapters::opencode_wakes(bridge.clone(), env))
    } else {
        let session = bridge.inner.config.session_id;
        tokio::spawn(wake::wake_loop(bridge.clone(), adapter, session))
    };

    tokio::select! {
        served = serve_stdio(bridge, start, watch) => {
            if let Err(e) = served {
                eprintln!("axl: stdio MCP session ended: {e}");
            }
        }
        () = stop => {}
    }
    presence.abort();
    polls.abort();
    wakes.abort();
    if let Some(home) = codex_mark.as_deref() {
        codex_binding::unmark_bridge(home, std::os::unix::process::parent_id(), session_id);
    }
    drop(session_file);
}

/// A bridge that has not enrolled (`Enrol::OnFirstCall` or `Never`): no session file, no
/// Codex mark, no presence and no wakes; it serves the tools until stdin closes.
async fn run_unenrolled(config: Config, start: reexec::Start, stop: impl Future<Output = ()>) {
    match &config.enrol {
        Enrol::Never => eprintln!("axl: AXL_SESSION=off: no Axle session for this run"),
        Enrol::OnFirstCall(command) => eprintln!(
            "axl: one-shot `{} {command}` run: an Axle session starts only if it calls a tool",
            config.harness
        ),
        Enrol::AtStart => {}
    }
    let bridge = Bridge::new(config);
    tokio::select! {
        // No in-place switch: a run this short is not worth one.
        served = serve_stdio(bridge.clone(), start, None) => {
            if let Err(e) = served {
                eprintln!("axl: stdio MCP session ended: {e}");
            }
        }
        () = stop => {}
    }
    if let Some(presence) = bridge
        .inner
        .late_presence
        .lock()
        .expect("presence lock")
        .take()
    {
        presence.abort();
    }
}

/// How the in-place switch watches this process's binary; `None` when it cannot tell
/// which file that is.
fn watch_setup(env: &Env, cwd: &Path, resumed: Option<&reexec::Resume>) -> Option<reexec::Watch> {
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let path_env = env.get("PATH").map(std::ffi::OsStr::new);
    let launch = argv
        .first()
        .and_then(|a0| reexec::launch_path(a0, path_env, cwd))
        .or_else(|| std::env::current_exe().ok())?;
    Some(reexec::Watch {
        launch,
        argv,
        poll: reexec::millis(env.get(reexec::POLL_ENV), reexec::POLL),
        min_age: reexec::millis(env.get(reexec::MIN_AGE_ENV), reexec::MIN_AGE),
        last_switch: resumed.map(|r| std::time::UNIX_EPOCH + Duration::from_secs(r.at)),
    })
}

/// Serves MCP on stdin and stdout. With the switch on (or after one), through
/// `reexec::StdioTransport`, which can hand the pipes to a new binary; with it off, through
/// rmcp's own stdio transport.
async fn serve_stdio(
    bridge: Bridge,
    start: reexec::Start,
    watch: Option<reexec::Watch>,
) -> Result<(), String> {
    if watch.is_none() && !start.is_switch() {
        let service = bridge
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| e.to_string())?;
        service.waiting().await.map_err(|e| e.to_string())?;
        return Ok(());
    }
    let (transport, shared) = reexec::StdioTransport::start(&start);
    let service = bridge
        .clone()
        .serve(transport)
        .await
        .map_err(|e| e.to_string())?;
    if start.is_switch() {
        // The tools may differ in this version: the client lists them again.
        if let Err(e) = service.peer().notify_tool_list_changed().await {
            eprintln!("axl: cannot tell the client the tools changed: {e}");
        }
    }
    let watcher = watch.map(|w| tokio::spawn(reexec::watch(bridge, shared, w)));
    let served = service.waiting().await.map_err(|e| e.to_string());
    if let Some(w) = watcher {
        w.abort();
    }
    served.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_live_result_is_carried_until_the_next_five_minute_check() {
        let cache = WorkspaceLiveCache::default();
        let session = SessionId::new();
        let start = Instant::now();

        assert_eq!(cache.begin(session, start), (true, None));
        cache.finish(session, Some(true));
        assert_eq!(
            cache.begin(session, start + Duration::from_secs(30)),
            (false, Some(true))
        );
        assert_eq!(
            cache.begin(session, start + Duration::from_secs(5 * 60)),
            (true, None)
        );
        cache.finish(session, None);
        assert_eq!(
            cache.begin(session, start + Duration::from_secs(5 * 60 + 30)),
            (false, None)
        );
        assert_eq!(
            cache.begin(session, start + Duration::from_secs(6 * 60)),
            (true, None)
        );
    }

    #[test]
    fn worktree_activity_checks_own_host_and_resolves_gitdir_file() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root =
            std::env::temp_dir().join(format!("axl-bridge-worktree-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let _cleanup = TempDir(root.clone());
        let gitdir = root.join("gitdir");
        std::fs::create_dir_all(gitdir.join("logs")).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir(root.join("worktree")).unwrap();
        std::fs::write(
            root.join("worktree/.git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        let cutoff = std::time::SystemTime::now() - Duration::from_secs(10 * 60);

        assert!(recent_worktree_activity(
            "creed",
            "creed",
            &root.join("worktree"),
            cutoff
        ));
        assert!(!recent_worktree_activity(
            "other-host",
            "creed",
            &root.join("missing-worktree"),
            cutoff
        ));
    }

    fn urgent_item(id: &str) -> crate::hook::Item {
        crate::hook::Item {
            id: id.into(),
            from: "peer".into(),
            from_human: false,
            subject_from: None,
            subject: None,
            project: Some("project".into()),
            importance: "urgent".into(),
            preview: "please review".into(),
            task: None,
        }
    }

    #[test]
    fn bridge_formats_usage_notice_through_the_shared_notice_seam() {
        let result = CallToolResult::success(vec![ContentBlock::text("tool output")]);
        let (result, emitted) = append_usage_notice(
            result,
            crate::hook::Notice {
                kind: crate::hook::NoticeKind::Usage,
                id: "opaque-window".into(),
                text: "Usage warning: Claude (mbp) 5h at 90%, resets 14:00.".into(),
            },
        );
        assert!(emitted);
        assert_eq!(result.content.len(), 2);
        assert!(
            result.content[1]
                .as_text()
                .unwrap()
                .text
                .contains("Usage warning")
        );
    }

    #[test]
    fn bridge_appends_urgent_notice_only_once_per_session() {
        let session = SessionId::new();
        let mut seen = HashMap::new();
        let original = CallToolResult::success(vec![ContentBlock::text("tool output")]);
        let first = append_urgent_notice(
            original.clone(),
            session,
            vec![urgent_item("m1")],
            None,
            Some("m1".into()),
            &mut seen,
        );
        assert_eq!(first.content.len(), 2);
        assert!(
            first.content[1]
                .as_text()
                .is_some_and(|c| c.text.contains("Urgent axl message"))
        );

        let second = append_urgent_notice(
            original,
            session,
            vec![urgent_item("m1")],
            Some("m1"),
            Some("m1".into()),
            &mut seen,
        );
        assert_eq!(second.content.len(), 1);
        assert_eq!(second.content[0].as_text().unwrap().text, "tool output");
    }

    #[test]
    fn urgent_notice_cursor_advances_after_a_parsed_page() {
        let session = SessionId::new();
        let mut states = HashMap::new();
        let initial = CallToolResult::success(vec![]);
        let first_page = (0..100).map(|n| urgent_item(&format!("m{n}"))).collect();
        let _ = append_urgent_notice(
            initial,
            session,
            first_page,
            None,
            Some("m99".into()),
            &mut states,
        );
        assert_eq!(states[&session].after.as_deref(), Some("m99"));

        let next_page = CallToolResult::success(vec![]);
        let _ = append_urgent_notice(
            next_page,
            session,
            vec![urgent_item("m100")],
            Some("m99"),
            Some("m100".into()),
            &mut states,
        );
        assert_eq!(states[&session].after.as_deref(), Some("m100"));
        assert_eq!(
            states[&session].seen.back().map(String::as_str),
            Some("m100")
        );
    }

    #[test]
    fn hook_harnesses_skip_bridge_mail_notices() {
        for harness in [
            "claude-code",
            "copilot",
            "gemini",
            "cursor",
            "grok",
            "kiro",
            "devin",
            "openhands",
            "antigravity",
            "hermes",
            "codex",
        ] {
            assert!(hook_delivers_mail(harness), "{harness}");
        }
        for harness in ["opencode", "test-harness", "continue"] {
            assert!(!hook_delivers_mail(harness), "{harness}");
        }
    }

    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            let mut bytes = [0u8; 8];
            getrandom::fill(&mut bytes).unwrap();
            let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let dir = std::env::temp_dir().join(format!("axl-bridge-cfg-{suffix}"));
            std::fs::create_dir_all(dir.join(".axl")).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_reads_server_url_from_config_toml() {
        let home = TempHome::new();
        std::fs::write(
            home.0.join(".axl").join("config.toml"),
            "server_url = \"https://axle.example.com/\"\n",
        )
        .unwrap();
        let home_str = home.0.to_str().unwrap();
        let env = Env::from_pairs([("HOME", home_str)]);
        let cfg = Config::resolve("claude", &home.0, &env);
        assert_eq!(cfg.server_url, "https://axle.example.com");

        let env = Env::from_pairs([
            ("HOME", home_str),
            ("AXL_SERVER_URL", "http://10.0.0.5:7420/"),
        ]);
        let cfg = Config::resolve("claude", &home.0, &env);
        assert_eq!(cfg.server_url, "http://10.0.0.5:7420");
        assert_eq!(cfg.session_source, SessionSource::Process);
        let cfg = Config::resolve("opencode", &home.0, &env);
        assert_eq!(
            cfg.session_source,
            SessionSource::RequestMeta(natives::OPENCODE_SESSION_META)
        );
    }

    #[test]
    fn antigravity_bridge_records_its_conversation() {
        let home = TempHome::new();
        let home_str = home.0.to_str().unwrap();
        let env = Env::from_pairs([
            ("HOME", home_str),
            ("ANTIGRAVITY_CONVERSATION_ID", "conv-9"),
        ]);
        let cfg = Config::resolve("antigravity", &home.0, &env);
        assert_eq!(
            cfg.session_info().harness_session.as_deref(),
            Some("conv-9")
        );
        // Only Antigravity's bridge reads it.
        let cfg = Config::resolve("claude-code", &home.0, &env);
        assert_eq!(cfg.session_info().harness_session, None);
        let env = Env::from_pairs([("HOME", home_str)]);
        let cfg = Config::resolve("antigravity", &home.0, &env);
        assert_eq!(cfg.session_info().harness_session, None);
    }

    #[test]
    fn openhands_bridge_records_its_canonical_workspace() {
        let home = TempHome::new();
        let home_str = home.0.to_str().unwrap();
        let env = Env::from_pairs([("HOME", home_str)]);
        let ws = home.0.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let link = home.0.join("ws-link");
        std::os::unix::fs::symlink(&ws, &link).unwrap();
        let want = std::fs::canonicalize(&ws)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let cfg = Config::resolve("openhands", &link, &env);
        assert_eq!(cfg.session_info().workspace.as_deref(), Some(want.as_str()));
        // No conversation id in the MCP server's environment: the hooks pin one later.
        assert_eq!(cfg.session_info().harness_session, None);
        // Only the OpenHands bridge records it.
        let cfg = Config::resolve("claude-code", &ws, &env);
        assert_eq!(cfg.session_info().workspace, None);
    }

    #[test]
    fn idle_native_session_stops_heartbeat() {
        let now = Instant::now();
        let (fresh, idle, new) = (SessionId::new(), SessionId::new(), SessionId::new());
        let seen = HashMap::from([
            (
                fresh,
                NativeSeen {
                    last_seen: now - Duration::from_secs(60),
                    registered: true,
                },
            ),
            (
                idle,
                NativeSeen {
                    last_seen: now - NATIVE_IDLE,
                    registered: true,
                },
            ),
            (
                new,
                NativeSeen {
                    last_seen: now,
                    registered: false,
                },
            ),
        ]);
        let mut want = vec![(fresh, true), (new, false)];
        want.sort();
        assert_eq!(due_natives(&seen, now, NATIVE_IDLE), (want, vec![idle]));
    }

    #[test]
    fn idle_chat_loses_its_wake_worker_but_keeps_its_mapping() {
        let now = Instant::now();
        let (fresh, idle, unseen) = (SessionId::new(), SessionId::new(), SessionId::new());
        let chats = HashMap::from([
            (fresh, "ses_fresh".to_string()),
            (idle, "ses_idle".to_string()),
            (unseen, "ses_unseen".to_string()),
        ]);
        let seen_at = |ago| NativeSeen {
            last_seen: now - ago,
            registered: true,
        };
        let mut seen = HashMap::from([
            (fresh, seen_at(Duration::from_secs(60))),
            (idle, seen_at(NATIVE_IDLE)),
        ]);
        assert_eq!(active_chats(&chats, &seen, now, NATIVE_IDLE), [fresh]);
        // The chat calls again: same mapping, worker back.
        seen.insert(idle, seen_at(Duration::ZERO));
        let mut want = vec![fresh, idle];
        want.sort();
        assert_eq!(active_chats(&chats, &seen, now, NATIVE_IDLE), want);
        assert_eq!(chats.len(), 3, "nothing is unmapped");
    }
    /// A stub adapter: a fixed turn, and whether it may report it without a channel.
    struct Stub {
        turn: Option<TurnState>,
        without_channel: bool,
    }

    #[async_trait::async_trait]
    impl wake::WakeAdapter for Stub {
        fn channel(&self) -> WakeChannel {
            WakeChannel::None
        }
        async fn check(&self) -> bool {
            true
        }
        fn turns_without_channel(&self) -> bool {
            self.without_channel
        }
        async fn turn_state(&self) -> Option<TurnState> {
            self.turn
        }
        async fn poke(&self, _text: &str) -> wake::PokeOutcome {
            wake::PokeOutcome::Failed("stub".into())
        }
    }

    #[test]
    fn a_switch_keeps_idle_chats_idle() {
        let home = TempHome::new();
        let env = Env::from_pairs([("HOME", home.0.to_str().unwrap())]);
        let old = Bridge::new(Config::resolve("opencode", &home.0, &env));
        let (active, idle, unseen) = (SessionId::new(), SessionId::new(), SessionId::new());
        let now = Instant::now();
        {
            let mut chats = old.inner.chats.lock().unwrap();
            chats.insert(active, "ses_active".into());
            chats.insert(idle, "ses_idle".into());
            chats.insert(unseen, "ses_unseen".into());
            let mut seen = old.inner.native_seen.lock().unwrap();
            seen.insert(
                active,
                NativeSeen {
                    last_seen: now - Duration::from_secs(5),
                    registered: true,
                },
            );
            seen.insert(
                idle,
                NativeSeen {
                    last_seen: now - NATIVE_IDLE - Duration::from_secs(60),
                    registered: true,
                },
            );
        }
        assert_eq!(old.active_chat_sessions(), [active]);
        let handed: Vec<reexec::ResumedChat> =
            serde_json::from_value(serde_json::to_value(old.resumed_chats()).unwrap()).unwrap();

        let new = Bridge::new(Config::resolve("opencode", &home.0, &env));
        new.restore_chats(&handed);
        assert_eq!(new.active_chat_sessions(), [active], "idle chats stay idle");
        assert_eq!(new.inner.chats.lock().unwrap().len(), 3, "all stay mapped");
        let (due, gone) = due_natives(
            &new.inner.native_seen.lock().unwrap(),
            Instant::now(),
            NATIVE_IDLE,
        );
        assert_eq!(due, [(active, true)], "only the active chat heartbeats");
        assert_eq!(gone, [idle]);
        let seen = new.inner.native_seen.lock().unwrap();
        let ago = Instant::now().saturating_duration_since(seen[&active].last_seen);
        assert!(
            ago >= Duration::from_secs(5) && ago < Duration::from_secs(10),
            "{ago:?}"
        );
        assert!(!seen.contains_key(&unseen));
    }

    #[tokio::test]
    async fn adapter_turn_needs_a_channel_unless_the_adapter_says_otherwise() {
        let home = TempHome::new();
        let env = Env::from_pairs([("HOME", home.0.to_str().unwrap())]);
        let bridge = Bridge::new(Config::resolve("copilot", &home.0, &env));
        let session = bridge.inner.config.session_id;
        let set = |turn, without_channel| {
            bridge.set_adapter(Arc::new(Stub {
                turn,
                without_channel,
            }))
        };
        // Codex, OpenCode, Claude: nothing from the adapter while the channel is none.
        set(Some(TurnState::Busy), false);
        assert_eq!(bridge.adapter_turn().await, None);
        bridge.set_wake_channel(session, WakeChannel::CodexAppServer);
        assert_eq!(bridge.adapter_turn().await, Some(TurnState::Busy));
        bridge.set_wake_channel(session, WakeChannel::None);
        // Copilot attached: its turn goes through with the channel still none.
        set(Some(TurnState::Busy), true);
        assert_eq!(bridge.adapter_turn().await, Some(TurnState::Busy));
        // Copilot not attached (or gated off): nothing.
        set(None, true);
        assert_eq!(bridge.adapter_turn().await, None);
        set(Some(TurnState::Unknown), true);
        assert_eq!(bridge.adapter_turn().await, None);
    }
}
