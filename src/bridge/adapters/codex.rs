//! Codex's app-server (harness adapters design, step 1). The SessionStart hook records the
//! session's thread id (`session_id` in its payload) in `<harness-pid>.<session>.wake.json`;
//! the bridge then attaches to the app-server that serves that thread and starts or steers
//! turns on it.
//!
//! - **Main path (`codex`, `codex resume`):** spawn `codex app-server proxy`, which relays to
//!   the managed daemon's control socket. The daemon must run with remote control on.
//! - **Fallback (`axl codex`):** the hook records the app-server URL the launcher started
//!   (`AXL_CODEX_APP_SERVER`), and the bridge connects to it.
//!
//! The handshake is `initialize { clientInfo, capabilities: { experimentalApi: true } }`, the
//! `initialized` notification, then `thread/resume { threadId }`. `turn/started` and
//! `turn/completed` give the turn. An idle thread gets `turn/start`; a busy one gets
//! `turn/steer { expectedTurnId }` only when the server allowed it for the wake (human mail,
//! or review or CI on an owned task), otherwise the wake waits for the turn to end.
//!
//! Fail closed: a Codex below `MINIMUM`, an unreadable version, a stopped daemon, remote
//! control off, an embedding host (Conductor, T3) that owns the thread, a failed handshake,
//! or an app-server that does not know a method all mean `wake: none`, and the hooks keep
//! delivering mail at the next turn.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::bridge::codex_rpc::{CodexRpc, RpcError};
use crate::bridge::embedding::EmbeddingHost;
use crate::bridge::project::Env;
use crate::bridge::session_file::{self, CodexVia};
use crate::bridge::wake::{Delivery, Gate, PokeOutcome, Version, WakeAdapter, WakeValidity};
use crate::domain::{SessionId, TurnState, WakeChannel};

/// `turn/steer` with `expectedTurnId` and `clientUserMessageId` (Concord's verified
/// baseline). The proxy subcommand itself exists from 0.125.0.
pub const MINIMUM: Version = Version(0, 147, 0);
/// How long `codex --version` and `codex app-server daemon version` may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest a wake that may not steer waits for the running turn to end.
pub const HOLD_MAX: Duration = Duration::from_secs(15 * 60);
const AUTONOMY_VALIDITY_POLL: Duration = Duration::from_secs(5);
/// How long a refused steer waits for the turn's `turn/completed` before it gives up.
const STALE_SETTLE: Duration = Duration::from_secs(2);
/// The wait after the first failed attempt to attach (connect, `initialize`,
/// `thread/resume`); it doubles with each further failure, up to `RETRY_MAX`.
pub const RETRY_FIRST: Duration = Duration::from_secs(30);
/// The longest wait between two attempts to attach.
pub const RETRY_MAX: Duration = Duration::from_secs(10 * 60);
/// How often an attached adapter asks the app-server for the account's rate limits.
pub const LIMIT_POLL: Duration = Duration::from_secs(5 * 60);
/// How long `account/rateLimits/read` may take.
const LIMIT_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The account's rate limits as the app-server last told them (`account/rateLimits/read`,
/// merged with each `account/rateLimits/updated`).
#[derive(Debug, Default)]
struct RateLimits {
    /// The merged `rateLimits` snapshot.
    snapshot: Option<Value>,
    /// One normalized terminal stop, never its raw event payload.
    stop: Option<crate::usage::limits::WireLimitStop>,
    /// The hashed `accountId` of the last read.
    account_ref: Option<String>,
    observed_at: Option<time::OffsetDateTime>,
    last_read: Option<std::time::Instant>,
    /// Changed since the bridge last took it.
    fresh: bool,
    /// The app-server does not know the method: no more reads this session.
    unsupported: bool,
}

impl RateLimits {
    fn merge(&mut self, update: &Value) {
        match self.snapshot.as_mut() {
            Some(base) => crate::usage::limits::merge_snapshot(base, update),
            None => self.snapshot = Some(update.clone()),
        }
        self.observed_at = Some(time::OffsetDateTime::now_utc());
        self.fresh = true;
    }
}

/// When to try attaching again after failed attempts. Each attempt spawns a proxy and makes
/// the daemon load and send the whole thread, so a thread that keeps failing is retried
/// less and less often, not at every heartbeat. A success, or another thread, starts over.
#[derive(Debug, Default)]
pub struct Backoff {
    failures: u32,
    thread: Option<String>,
    next: Option<std::time::Instant>,
}

impl Backoff {
    /// The wait after `failures` failed attempts in a row (at least one).
    pub fn delay(failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(16);
        RETRY_FIRST.saturating_mul(1 << doublings).min(RETRY_MAX)
    }

    /// Whether an attempt on `thread` must wait at `now`.
    pub fn waiting(&self, thread: &str, now: std::time::Instant) -> bool {
        self.thread.as_deref() == Some(thread) && self.next.is_some_and(|n| now < n)
    }

    /// Records a failed attempt on `thread` at `now`; returns the wait before the next.
    pub fn failed(&mut self, thread: &str, now: std::time::Instant) -> Duration {
        if self.thread.as_deref() != Some(thread) {
            self.failures = 0;
            self.thread = Some(thread.to_string());
        }
        self.failures = self.failures.saturating_add(1);
        let wait = Self::delay(self.failures);
        self.next = Some(now + wait);
        wait
    }

    /// Records a success: the next failure waits `RETRY_FIRST` again.
    pub fn succeeded(&mut self) {
        *self = Self::default();
    }
}

/// `codex --version`, parsed; `None` when it does not run or prints no version.
pub fn codex_version(bin: &Path) -> Option<Version> {
    let out = run(bin, &["--version"])?;
    Version::find(&out)
}

/// What `codex app-server daemon version` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonStatus {
    pub running: bool,
    pub version: Option<Version>,
}

/// `codex app-server daemon version` (JSON, `status: running` when it runs); `None` when
/// the command fails or prints something else.
pub fn daemon_status(bin: &Path) -> Option<DaemonStatus> {
    let out = run(bin, &["app-server", "daemon", "version"])?;
    let v: Value = serde_json::from_str(out.trim()).ok()?;
    let status = v.get("status")?.as_str()?;
    Some(DaemonStatus {
        running: status == "running",
        version: v
            .get("appServerVersion")
            .and_then(Value::as_str)
            .and_then(Version::find),
    })
}

/// `$CODEX_HOME`, else `~/.codex`.
pub fn codex_home(home: &Path, codex_home_env: Option<&str>) -> PathBuf {
    match codex_home_env.filter(|h| h.starts_with('/')) {
        Some(h) => PathBuf::from(h),
        None => home.join(".codex"),
    }
}

/// The daemon's settings file, where `codex app-server daemon enable-remote-control`
/// records `remoteControlEnabled`.
pub fn daemon_settings_path(codex_home: &Path) -> PathBuf {
    codex_home.join("app-server-daemon").join("settings.json")
}

/// Whether the daemon's settings say remote control is on. A missing or unreadable file is
/// `false`: without it Axle cannot tell, and fails closed.
pub fn remote_control_enabled(codex_home: &Path) -> bool {
    std::fs::read(daemon_settings_path(codex_home))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("remoteControlEnabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// `bin args…`'s stdout when it exits 0 within `PROBE_TIMEOUT`.
fn run(bin: &Path, args: &[&str]) -> Option<String> {
    let mut child = std::process::Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut out = String::new();
                std::io::Read::read_to_string(child.stdout.as_mut()?, &mut out).ok()?;
                return Some(out);
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// The first executable `codex` on `PATH`, else plain `codex`.
pub fn find_codex(path_env: Option<&str>) -> PathBuf {
    find_codex_in(path_env).unwrap_or_else(|| PathBuf::from("codex"))
}

/// The first executable `codex` in the `path_env` directories, if any.
pub fn find_codex_in(path_env: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path_env?)
        .map(|d| d.join("codex"))
        .find(|c| {
            std::fs::metadata(c)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// The Codex wake gate on this machine for the daemon path: the version, then the daemon
/// and its remote control. The same checks the adapter makes before it attaches, for
/// `axl status`.
pub fn machine_gate(bin: &Path, codex_home: &Path) -> Gate {
    let gate = Gate::check(codex_version(bin), MINIMUM);
    if !gate.supported() {
        return gate;
    }
    match daemon_status(bin) {
        None => Gate::ProbeFailed(
            "no Codex app-server daemon (codex app-server daemon version failed)".into(),
        ),
        Some(d) if !d.running => {
            Gate::ProbeFailed("the Codex app-server daemon is not running".into())
        }
        Some(_) if !remote_control_enabled(codex_home) => {
            Gate::ProbeFailed("remote control off (run axl install --codex-remote-control)".into())
        }
        Some(_) => gate,
    }
}

/// One attached thread.
struct Conn {
    rpc: CodexRpc,
    thread: String,
    /// The running turn's id, or `None` when idle.
    turn: watch::Receiver<Option<String>>,
    watcher: tokio::task::JoinHandle<()>,
}

/// The thread's own model and whether a planning wake switched it away: kept by the adapter,
/// so a reconnect in between still switches it back, and while switched also in a file
/// (`switch_path`), so a restarted bridge does too.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct ModelSwitch {
    /// The thread's model as `thread/resume` reported it while not switched.
    own: Option<String>,
    /// A planning wake started a turn on another model (`turn/start`'s `model` holds for
    /// later turns too), so the next other wake switches back to `own`.
    switched: bool,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// Wakes a Codex thread through its app-server.
pub struct CodexAdapter {
    bin: PathBuf,
    home: PathBuf,
    codex_home: PathBuf,
    harness_pid: u32,
    session: SessionId,
    /// `AXL_ACCOUNT` when Codex passed it to the bridge (it passes MCP servers only a few
    /// variables); else the account the SessionStart hook recorded is read.
    account: Option<String>,
    /// The embedding host in the bridge's own environment.
    host: Option<EmbeddingHost>,
    /// The version gate, computed once.
    version: tokio::sync::OnceCell<Gate>,
    conn: tokio::sync::Mutex<Option<Arc<Conn>>>,
    /// Set when the app-server refused a method: the channel stays off for this session.
    disabled: StdMutex<Option<String>>,
    reason: StdMutex<Option<String>>,
    /// Flips to true when the channel is turned off, so the active wake round ends.
    off: watch::Sender<bool>,
    /// When the next attempt to attach may run, after failed ones.
    retry: StdMutex<Backoff>,
    /// The account's rate limits; shared with the connection's notification watcher.
    rate_limits: Arc<StdMutex<RateLimits>>,
    limit_poll: Duration,
    /// `model/list` was asked on the current connection (reset when one opens).
    models_asked: StdMutex<bool>,
    model_switch: StdMutex<ModelSwitch>,
}

impl CodexAdapter {
    pub fn new(
        bin: PathBuf,
        home: PathBuf,
        harness_pid: u32,
        session: SessionId,
        env: &Env,
    ) -> Self {
        Self {
            bin,
            codex_home: codex_home(&home, env.get("CODEX_HOME")),
            home,
            harness_pid,
            session,
            account: crate::accounts::Running::from_vars(crate::accounts::Harness::Codex, &|k| {
                env.get(k).map(str::to_string)
            })
            .name,
            host: crate::bridge::embedding::embedding_host(env.iter()),
            version: tokio::sync::OnceCell::new(),
            conn: tokio::sync::Mutex::new(None),
            disabled: StdMutex::new(None),
            reason: StdMutex::new(None),
            off: watch::channel(false).0,
            retry: StdMutex::new(Backoff::default()),
            rate_limits: Arc::new(StdMutex::new(RateLimits::default())),
            limit_poll: LIMIT_POLL,
            models_asked: StdMutex::new(false),
            model_switch: StdMutex::new(ModelSwitch::default()),
        }
    }

    /// The ref this session's readings go under (`accounts::Running::account_ref`).
    fn account_ref(&self, native_id: Option<&str>) -> String {
        let name = self
            .account
            .clone()
            .or_else(|| crate::accounts::session_account(&self.home, self.harness_pid));
        crate::accounts::Running {
            name,
            config_dir: None,
        }
        .account_ref(&self.home, crate::accounts::Harness::Codex, native_id)
    }

    /// Asks for rate limits every `poll` instead of [`LIMIT_POLL`] (tests).
    pub fn with_limit_poll(mut self, poll: Duration) -> Self {
        self.limit_poll = poll;
        self
    }

    fn set_reason(&self, why: impl Into<String>) {
        *self.reason.lock().expect("reason lock") = Some(why.into());
    }

    /// Turns the channel off for the rest of the session: no further delivery, the active
    /// wake round ends (`closed` resolves), and the connection is closed by the next
    /// `deliver` or `check`.
    fn disable(&self, why: String) {
        self.set_reason(why.clone());
        *self.disabled.lock().expect("disabled lock") = Some(why);
        self.off.send_replace(true);
    }

    fn is_disabled(&self) -> bool {
        self.disabled.lock().expect("disabled lock").is_some()
    }

    /// Whether `thread` is still this session's, and no other live session's, right now.
    fn still_bound(&self, thread: &str) -> bool {
        crate::bridge::codex_binding::bound_to(&self.home, self.harness_pid, self.session, thread)
    }

    /// Refuses a turn whose thread binding no longer holds, and turns the channel off.
    fn unbound(&self) -> PokeOutcome {
        let why = crate::bridge::codex_binding::AMBIGUOUS.to_string();
        self.set_reason(why.clone());
        self.off.send_replace(true);
        PokeOutcome::Refused(format!(
            "{why}: the Codex thread is no longer bound to this session"
        ))
    }

    /// The thread record for this session, if the hook wrote one.
    fn record(&self) -> Option<(String, CodexVia, Option<String>)> {
        let path = session_file::session_wake_path(&self.home, self.harness_pid, self.session);
        let wake = session_file::read_wake(&path).filter(|w| w.session_id == self.session)?;
        let (thread, via, host) = wake.codex()?;
        Some((thread.to_string(), via.clone(), host.map(str::to_string)))
    }

    async fn version_gate(&self) -> Gate {
        self.version
            .get_or_init(|| async {
                let bin = self.bin.clone();
                let found = tokio::task::spawn_blocking(move || codex_version(&bin))
                    .await
                    .ok()
                    .flatten();
                Gate::check(found, MINIMUM)
            })
            .await
            .clone()
    }

    /// The daemon probe for the proxy path.
    async fn daemon_gate(&self) -> Result<(), String> {
        let bin = self.bin.clone();
        let status = tokio::task::spawn_blocking(move || daemon_status(&bin))
            .await
            .ok()
            .flatten();
        match status {
            None => {
                Err("no Codex app-server daemon (codex app-server daemon version failed)".into())
            }
            Some(d) if !d.running => Err("the Codex app-server daemon is not running".into()),
            Some(_) if !remote_control_enabled(&self.codex_home) => {
                Err("remote control off (run axl install --codex-remote-control)".into())
            }
            Some(_) => Ok(()),
        }
    }

    /// Connects, handshakes and resumes `thread`.
    async fn open(&self, thread: &str, via: &CodexVia) -> Result<Conn, String> {
        let rpc = match via {
            CodexVia::Proxy {} => CodexRpc::proxy(&self.bin).await,
            CodexVia::Url(url) => CodexRpc::connect(url).await,
        }
        .map_err(|e| format!("cannot reach the Codex app-server: {e}"))?;
        let unsupported = |e: &RpcError, what: &str| {
            if e.unsupported() {
                format!("the Codex app-server does not support {what} ({e})")
            } else {
                format!("Codex {what} failed: {e}")
            }
        };
        let init = json!({
            "clientInfo": { "name": "axle", "title": "Axle", "version": crate::version::VERSION },
            "capabilities": { "experimentalApi": true },
        });
        if let Err(e) = rpc
            .request_within(
                "initialize",
                init,
                crate::bridge::codex_rpc::CONNECT_TIMEOUT,
            )
            .await
        {
            if e.unsupported() {
                self.disable(unsupported(&e, "initialize"));
            }
            return Err(unsupported(&e, "initialize"));
        }
        rpc.notify("initialized", json!({}))
            .map_err(|e| format!("Codex initialized failed: {e}"))?;
        // Subscribe before resuming, so no turn notification is missed.
        let mut notes = rpc.notifications();
        let resumed = match rpc.request("thread/resume", resume_params(thread)).await {
            Ok(v) => v,
            Err(e) => {
                if e.unsupported() {
                    self.disable(unsupported(&e, "thread/resume"));
                }
                return Err(unsupported(&e, "thread/resume"));
            }
        };
        {
            // While switched, the thread reports the planning model: keep the own one, from
            // the file a bridge before a restart left.
            let mut sw = self.model_switch.lock().expect("model lock");
            if !sw.switched
                && let Some(saved) = std::fs::read(self.switch_path(thread))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<ModelSwitch>(&b).ok())
                    .filter(|saved| saved.switched)
            {
                *sw = saved;
            }
            if !sw.switched {
                sw.own = resumed
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        }
        let (tx, turn) = watch::channel(active_turn(&resumed));
        let ours = thread.to_string();
        let limits = self.rate_limits.clone();
        let watcher = tokio::spawn(async move {
            loop {
                let note = match notes.recv().await {
                    Ok(n) => n,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                };
                track_turn(&note, &ours, &tx);
                if let Some(stop) = crate::usage::limit_events::parse_codex_event(&note) {
                    let resets_at = stop.resets_at.and_then(|at| {
                        at.format(&time::format_description::well_known::Rfc3339)
                            .ok()
                    });
                    let mut limits = limits.lock().expect("limits lock");
                    limits.stop = Some(crate::usage::limits::WireLimitStop {
                        kind: stop.kind,
                        model: stop.model,
                        resets_at,
                    });
                    limits.observed_at = Some(time::OffsetDateTime::now_utc());
                    limits.fresh = true;
                }
                if note.get("method").and_then(Value::as_str) == Some("account/rateLimits/updated")
                    && let Some(update) =
                        note.pointer("/params/rateLimits").filter(|u| u.is_object())
                {
                    limits.lock().expect("limits lock").merge(update);
                }
            }
        });
        Ok(Conn {
            rpc,
            thread: thread.to_string(),
            turn,
            watcher,
        })
    }

    async fn current(&self) -> Option<Arc<Conn>> {
        if self.is_disabled() {
            return None;
        }
        let conn = self.conn.lock().await;
        conn.as_ref().filter(|c| !c.rpc.is_closed()).cloned()
    }

    async fn start(&self, conn: &Conn, d: &Delivery) -> PokeOutcome {
        if !self.still_bound(&conn.thread) {
            return self.unbound();
        }
        match self.turn_start(conn, d).await {
            Ok(()) => PokeOutcome::Sent,
            Err(e) => self.failed(&e, "turn/start"),
        }
    }

    /// `turn/start` for `d`: on a planning wake's model, or back on the thread's own model
    /// after one, else on whatever the thread runs.
    async fn turn_start(&self, conn: &Conn, d: &Delivery) -> Result<(), RpcError> {
        let (model, own, was_switched) = {
            let sw = self.model_switch.lock().expect("model lock");
            let model = match &d.model {
                Some(m) => Some(m.clone()),
                None if sw.switched => sw.own.clone(),
                None => None,
            };
            (model, sw.own.clone(), sw.switched)
        };
        let switching = d.model.is_some() && own.as_deref() != d.model.as_deref();
        let path = self.switch_path(&conn.thread);
        // Written before the switching turn starts, so a bridge that exits right after it
        // still knows the own model. Best effort: without the file a restarted bridge keeps
        // the planning model.
        if switching
            && let Ok(b) = serde_json::to_vec(&ModelSwitch {
                own: own.clone(),
                switched: true,
            })
        {
            let _ = std::fs::write(&path, b);
        }
        let started = conn
            .rpc
            .request(
                "turn/start",
                start_params(&conn.thread, d, model.as_deref()),
            )
            .await;
        if let Err(e) = started {
            if switching && !was_switched {
                let _ = std::fs::remove_file(&path);
            }
            return Err(e);
        }
        self.model_switch.lock().expect("model lock").switched = switching;
        if !switching {
            let _ = std::fs::remove_file(&path);
        }
        Ok(())
    }

    /// Where a switched thread's own model is kept across bridge restarts:
    /// `<pid>.codex-model.<thread>.json` beside the session files (removed with them once
    /// the harness process is gone).
    fn switch_path(&self, thread: &str) -> PathBuf {
        let thread: String = thread
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        session_file::path(&self.home, self.harness_pid)
            .with_extension(format!("codex-model.{thread}.json"))
    }

    fn failed(&self, e: &RpcError, what: &str) -> PokeOutcome {
        if e.unsupported() {
            self.disable(format!(
                "the Codex app-server does not support {what} ({e})"
            ));
        }
        PokeOutcome::Failed(format!("Codex {what} failed: {e}"))
    }
}

/// `turn/start` for delivery `d` on `thread`, on `model` when one is given (Codex keeps it
/// for the thread's later turns too).
pub fn start_params(thread: &str, d: &Delivery, model: Option<&str>) -> Value {
    let mut params = json!({
        "threadId": thread,
        "input": [{ "type": "text", "text": d.text }],
        "clientUserMessageId": d.id,
    });
    if let Some(model) = model {
        params["model"] = json!(model);
    }
    params
}

/// `thread/resume` without the thread's history: `excludeTurns` leaves `thread.turns` empty,
/// and `initialTurnsPage` asks for only the newest turn, without its items, which is all
/// Axle reads (is a turn running?). The answer stays small however long the thread is; a
/// full one runs to hundreds of MiB on a long thread. An older Codex that ignores these
/// fields answers with `thread.turns`, which `active_turn` still reads.
pub fn resume_params(thread: &str) -> Value {
    json!({
        "threadId": thread,
        "excludeTurns": true,
        "initialTurnsPage": { "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded" },
    })
}

/// The in-progress turn in a `thread/resume` answer, if any: from `initialTurnsPage.data`
/// when the answer has the page, else from `thread.turns`.
pub fn active_turn(resumed: &Value) -> Option<String> {
    let page = resumed
        .pointer("/initialTurnsPage/data")
        .and_then(Value::as_array);
    page.or_else(|| resumed.pointer("/thread/turns").and_then(Value::as_array))?
        .iter()
        .rev()
        .find(|t| t.get("status").and_then(Value::as_str) == Some("inProgress"))
        .and_then(|t| t.get("id").and_then(Value::as_str))
        .map(str::to_string)
}

/// Follows `turn/started` and `turn/completed` for `thread` (a notification that names no
/// thread is taken as ours: the connection resumed only this one).
fn track_turn(note: &Value, thread: &str, tx: &watch::Sender<Option<String>>) {
    let method = note.get("method").and_then(Value::as_str);
    let params = note.get("params");
    let for_us = params
        .and_then(|p| p.get("threadId"))
        .and_then(Value::as_str)
        .is_none_or(|t| t == thread);
    if !for_us {
        return;
    }
    let turn = params
        .and_then(|p| p.pointer("/turn/id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    match (method, turn) {
        (Some("turn/started"), Some(id)) => {
            let _ = tx.send(Some(id));
        }
        (Some("turn/completed"), Some(id)) => {
            tx.send_if_modified(|cur| {
                if cur.as_deref() == Some(id.as_str()) {
                    *cur = None;
                    true
                } else {
                    false
                }
            });
        }
        _ => {}
    }
}

#[async_trait]
impl WakeAdapter for CodexAdapter {
    fn channel(&self) -> WakeChannel {
        WakeChannel::CodexAppServer
    }

    async fn check(&self) -> bool {
        let disabled = self.disabled.lock().expect("disabled lock").clone();
        if let Some(why) = disabled {
            self.set_reason(why);
            *self.conn.lock().await = None;
            return false;
        }
        self.off.send_replace(false);
        if let Some(host) = self.host {
            self.set_reason(host.refusal());
            return false;
        }
        let record = self
            .record()
            .filter(|(thread, _, _)| self.still_bound(thread));
        let Some((thread, via, host)) = record else {
            *self.conn.lock().await = None;
            let others = crate::bridge::codex_binding::live_bridges(&self.home, self.harness_pid)
                .into_iter()
                .any(|s| s != self.session);
            self.set_reason(if others {
                crate::bridge::codex_binding::AMBIGUOUS
            } else {
                "no Codex thread recorded yet (the SessionStart hook has not run, or Codex has not trusted Axle's hooks)"
            });
            return false;
        };
        if let Some(host) = host.as_deref().and_then(EmbeddingHost::from_name) {
            self.set_reason(host.refusal());
            return false;
        }
        let mut conn = self.conn.lock().await;
        if let Some(c) = conn.as_ref()
            && !c.rpc.is_closed()
            && c.thread == thread
        {
            return true;
        }
        *conn = None;
        // A failed attempt's reason stays until the backoff lets the next one run.
        if self
            .retry
            .lock()
            .expect("retry lock")
            .waiting(&thread, std::time::Instant::now())
        {
            return false;
        }
        if let Some(why) = self.version_gate().await.reason() {
            self.set_reason(format!("Codex {why}"));
            return false;
        }
        if matches!(via, CodexVia::Proxy {})
            && let Err(why) = self.daemon_gate().await
        {
            self.set_reason(why);
            return false;
        }
        match self.open(&thread, &via).await {
            Ok(c) => {
                *conn = Some(Arc::new(c));
                *self.models_asked.lock().expect("models lock") = false;
                *self.reason.lock().expect("reason lock") = None;
                self.retry.lock().expect("retry lock").succeeded();
                true
            }
            Err(why) if self.is_disabled() => {
                self.set_reason(why);
                false
            }
            Err(why) => {
                let wait = self
                    .retry
                    .lock()
                    .expect("retry lock")
                    .failed(&thread, std::time::Instant::now());
                self.set_reason(format!("{why}; next attempt in {} s", wait.as_secs()));
                false
            }
        }
    }

    async fn turn_state(&self) -> Option<TurnState> {
        let conn = self.current().await?;
        let busy = conn.turn.borrow().is_some();
        Some(if busy {
            TurnState::Busy
        } else {
            TurnState::Idle
        })
    }

    async fn poke(&self, text: &str) -> PokeOutcome {
        self.deliver(&Delivery::new(text, None, false)).await
    }

    async fn deliver(&self, d: &Delivery) -> PokeOutcome {
        let Some(conn) = self.current().await else {
            return PokeOutcome::Failed(match self.reason() {
                Some(why) if self.is_disabled() => format!("no Codex wake channel ({why})"),
                _ => "no Codex app-server connection".into(),
            });
        };
        let outcome = self.deliver_on(&conn, d).await;
        if self.is_disabled() {
            // Closes the connection (and the proxy) once the last holder lets go.
            *self.conn.lock().await = None;
        }
        outcome
    }

    async fn deliver_guarded(
        &self,
        d: &Delivery,
        validity: &dyn WakeValidity,
    ) -> Option<PokeOutcome> {
        if !validity.autonomy() {
            return Some(self.deliver(d).await);
        }
        let Some(conn) = self.current().await else {
            return Some(PokeOutcome::Failed("no Codex app-server connection".into()));
        };
        let started = tokio::time::Instant::now();
        loop {
            if !validity.is_valid().await {
                return None;
            }
            let turn = conn.turn.borrow().clone();
            if turn.is_none() {
                return self.start_guarded(&conn, d, validity).await;
            }
            if started.elapsed() >= HOLD_MAX {
                return Some(PokeOutcome::Held(format!(
                    "the Codex turn did not end within {} min",
                    HOLD_MAX.as_secs() / 60
                )));
            }
            let mut turn = conn.turn.clone();
            tokio::select! {
                biased;
                () = validity.cancelled() => return None,
                () = conn.rpc.closed() => return Some(PokeOutcome::Failed(
                    "the Codex app-server connection closed while the turn ran".into()
                )),
                _ = tokio::time::sleep(AUTONOMY_VALIDITY_POLL) => {}
                _ = turn.changed() => {}
            }
        }
    }

    fn deliver_timeout(&self) -> Duration {
        HOLD_MAX + Duration::from_secs(60)
    }

    async fn closed(&self) {
        let mut off = self.off.subscribe();
        // The connection as `check` left it, closed or not: a connection that already
        // dropped resolves at once, and no connection at all means the round is over.
        let Some(conn) = self.conn.lock().await.clone() else {
            return;
        };
        tokio::select! {
            _ = off.wait_for(|o| *o) => {}
            () = conn.rpc.closed() => {}
        }
    }

    fn reason(&self) -> Option<String> {
        self.reason.lock().expect("reason lock").clone()
    }

    /// Reads the account's rate limits once after attaching and every `limit_poll` while
    /// attached, and reports a snapshot once each time it changed (a read or an update). An
    /// app-server without `account/rateLimits/read` stops the polling for the session and
    /// leaves the wake channel alone.
    async fn limits(&self) -> Option<crate::usage::limits::WireLimits> {
        let due = {
            let st = self.rate_limits.lock().expect("limits lock");
            !st.unsupported && st.last_read.is_none_or(|t| t.elapsed() >= self.limit_poll)
        };
        if due && let Some(conn) = self.current().await {
            self.rate_limits.lock().expect("limits lock").last_read =
                Some(std::time::Instant::now());
            let read = conn
                .rpc
                .request_within("account/rateLimits/read", json!({}), LIMIT_READ_TIMEOUT)
                .await;
            let mut st = self.rate_limits.lock().expect("limits lock");
            match read {
                Ok(v) => {
                    if let Some(snapshot) = v.get("rateLimits").filter(|r| r.is_object()) {
                        st.snapshot = Some(snapshot.clone());
                        st.account_ref =
                            Some(self.account_ref(v.get("accountId").and_then(Value::as_str)));
                        st.observed_at = Some(time::OffsetDateTime::now_utc());
                        st.fresh = true;
                    }
                }
                Err(e) if e.unsupported() => {
                    st.unsupported = true;
                    return None;
                }
                // A failed read is tried again at the next poll.
                Err(_) => {}
            }
        }
        let mut st = self.rate_limits.lock().expect("limits lock");
        if !st.fresh {
            return None;
        }
        st.fresh = false;
        let windows = st
            .snapshot
            .as_ref()
            .map_or_else(Vec::new, crate::usage::limits::snapshot_windows);
        let plan = st
            .snapshot
            .as_ref()
            .and_then(crate::usage::limits::snapshot_plan);
        let stop = st.stop.take();
        if windows.is_empty() && stop.is_none() {
            return None;
        }
        let name = self
            .account
            .clone()
            .or_else(|| crate::accounts::session_account(&self.home, self.harness_pid));
        crate::accounts::record_reading(
            &self.home,
            crate::accounts::Harness::Codex,
            name.as_deref(),
            &windows,
        );
        let observed = st
            .observed_at?
            .format(&time::format_description::well_known::Rfc3339)
            .ok()?;
        Some(crate::usage::limits::WireLimits {
            session_id: self.session,
            harness: "codex".into(),
            account_ref: st
                .account_ref
                .clone()
                .unwrap_or_else(|| self.account_ref(None)),
            account_name: name.filter(|n| crate::accounts::valid_name(n)),
            source: crate::shared::account_limits::LimitSource::CodexAppServer
                .as_str()
                .into(),
            plan,
            stop,
            observed_at: observed,
            windows,
        })
    }

    /// Asks `model/list` once per connection (again after a failed read). Fail open: an
    /// app-server without it, an error or an empty list reports nothing, and the wake
    /// channel is left alone.
    async fn stop_children(&self, grace: Duration) -> Vec<u32> {
        // Taken, so a switch that fails afterwards opens a new connection.
        let conn = self.conn.lock().await.take();
        match conn {
            Some(conn) => conn.rpc.stop_child(grace).await.into_iter().collect(),
            None => Vec::new(),
        }
    }

    async fn models(&self) -> Option<Vec<crate::shared::models::ReportedModel>> {
        let conn = self.current().await?;
        if *self.models_asked.lock().expect("models lock") {
            return None;
        }
        // Asked again after a failed read (at the next heartbeat), not after an answer or
        // an app-server without the method.
        let mut models = Vec::new();
        let mut cursor: Option<String> = None;
        // At most `MAX_REPORTED_MODELS` are kept, so a few pages are plenty.
        for _ in 0..5 {
            let answer = conn
                .rpc
                .request_within(
                    "model/list",
                    json!({"limit": 100, "cursor": cursor}),
                    LIMIT_READ_TIMEOUT,
                )
                .await;
            let answer = match answer {
                Ok(a) => a,
                // A later page failing still reports the pages read.
                Err(_) if !models.is_empty() => break,
                Err(e) => {
                    *self.models_asked.lock().expect("models lock") = e.unsupported();
                    return None;
                }
            };
            models.extend(crate::bridge::models::codex_models(&answer));
            cursor = answer
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() || models.len() >= crate::shared::models::MAX_REPORTED_MODELS {
                break;
            }
        }
        *self.models_asked.lock().expect("models lock") = true;
        Some(models).filter(|m| !m.is_empty())
    }
}

impl CodexAdapter {
    async fn start_guarded(
        &self,
        conn: &Conn,
        d: &Delivery,
        validity: &dyn WakeValidity,
    ) -> Option<PokeOutcome> {
        if !self.still_bound(&conn.thread) {
            return Some(self.unbound());
        }
        if !validity.is_valid().await {
            return None;
        }
        match self.turn_start(conn, d).await {
            Ok(()) => Some(PokeOutcome::Sent),
            Err(e) => Some(self.failed(&e, "turn/start")),
        }
    }

    async fn deliver_on(&self, conn: &Conn, d: &Delivery) -> PokeOutcome {
        let busy = conn.turn.borrow().clone();
        let Some(turn) = busy else {
            return self.start(conn, d).await;
        };
        if d.steer_ok {
            if !self.still_bound(&conn.thread) {
                return self.unbound();
            }
            let params = json!({
                "threadId": conn.thread,
                "expectedTurnId": turn,
                "input": [{ "type": "text", "text": d.text }],
                "clientUserMessageId": d.id,
            });
            return match conn.rpc.request("turn/steer", params).await {
                Ok(_) => PokeOutcome::Sent,
                Err(e) if e.unsupported() => self.failed(&e, "turn/steer"),
                // A stale `expectedTurnId`: the turn ended under us. Its `turn/completed`
                // may still be on its way, so give it a moment, then start one, once.
                Err(e) => {
                    let mut t = conn.turn.clone();
                    let idle = tokio::time::timeout(STALE_SETTLE, t.wait_for(Option::is_none))
                        .await
                        .is_ok_and(|r| r.is_ok());
                    if idle {
                        self.start(conn, d).await
                    } else {
                        PokeOutcome::Failed(format!("Codex turn/steer failed: {e}"))
                    }
                }
            };
        }
        // Not allowed to steer: wait for the turn to end, then start one.
        let mut turn = conn.turn.clone();
        let ended = tokio::select! {
            r = tokio::time::timeout(HOLD_MAX, turn.wait_for(Option::is_none)) => {
                matches!(r, Ok(Ok(_)))
            }
            () = conn.rpc.closed() => false,
        };
        if !ended {
            return if conn.rpc.is_closed() {
                PokeOutcome::Failed(
                    "the Codex app-server connection closed while the turn ran".into(),
                )
            } else {
                PokeOutcome::Held(format!(
                    "the Codex turn did not end within {} min",
                    HOLD_MAX.as_secs() / 60
                ))
            };
        }
        self.start(conn, d).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn resume_asks_for_no_history() {
        let p = resume_params("th");
        assert_eq!(p["threadId"], "th");
        assert_eq!(p["excludeTurns"], true);
        assert_eq!(p["initialTurnsPage"]["limit"], 1);
        assert_eq!(p["initialTurnsPage"]["sortDirection"], "desc");
        assert_eq!(p["initialTurnsPage"]["itemsView"], "notLoaded");
    }

    #[test]
    fn active_turn_reads_the_initial_page() {
        let running = json!({
            "thread": {"id": "th", "turns": []},
            "initialTurnsPage": {"data": [{"id": "t-7", "status": "inProgress", "items": []}],
                                 "nextCursor": null},
        });
        assert_eq!(active_turn(&running).as_deref(), Some("t-7"));
        let idle = json!({
            "thread": {"id": "th", "turns": []},
            "initialTurnsPage": {"data": [{"id": "t-7", "status": "completed", "items": []}]},
        });
        assert_eq!(active_turn(&idle), None);
    }

    #[test]
    fn active_turn_falls_back_to_thread_turns() {
        // An older Codex ignores `excludeTurns` and `initialTurnsPage`.
        let old = json!({"thread": {"id": "th", "turns": [
            {"id": "t-1", "status": "completed"},
            {"id": "t-2", "status": "inProgress"},
        ]}});
        assert_eq!(active_turn(&old).as_deref(), Some("t-2"));
        let null_page = json!({"initialTurnsPage": null, "thread": {"turns": [
            {"id": "t-3", "status": "inProgress"},
        ]}});
        assert_eq!(active_turn(&null_page).as_deref(), Some("t-3"));
        assert_eq!(active_turn(&json!({"thread": {"id": "th"}})), None);
    }

    #[test]
    fn backoff_doubles_to_the_cap() {
        let waits: Vec<u64> = (1..=8).map(|n| Backoff::delay(n).as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 600, 600, 600]);
        assert_eq!(Backoff::delay(u32::MAX), RETRY_MAX);
    }

    #[test]
    fn backoff_waits_then_lets_the_next_attempt_run() {
        let t0 = Instant::now();
        let mut b = Backoff::default();
        assert!(!b.waiting("t", t0), "the first attempt never waits");
        assert_eq!(b.failed("t", t0), Duration::from_secs(30));
        assert!(b.waiting("t", t0 + Duration::from_secs(29)));
        assert!(!b.waiting("t", t0 + Duration::from_secs(30)));
        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(b.failed("t", t1), Duration::from_secs(60));
        assert!(b.waiting("t", t1 + Duration::from_secs(59)));
        // Another thread is not held back by this one's failures, and starts over.
        assert!(!b.waiting("other", t1));
        assert_eq!(b.failed("other", t1), Duration::from_secs(30));
    }

    #[test]
    fn backoff_resets_on_success() {
        let t0 = Instant::now();
        let mut b = Backoff::default();
        for _ in 0..5 {
            b.failed("t", t0);
        }
        b.succeeded();
        assert!(!b.waiting("t", t0));
        assert_eq!(b.failed("t", t0), RETRY_FIRST);
    }
}
