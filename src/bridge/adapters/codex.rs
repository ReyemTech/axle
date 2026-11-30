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
use crate::bridge::wake::{Delivery, Gate, PokeOutcome, Version, WakeAdapter};
use crate::domain::{SessionId, TurnState, WakeChannel};

/// `turn/steer` with `expectedTurnId` and `clientUserMessageId` (Concord's verified
/// baseline). The proxy subcommand itself exists from 0.125.0.
pub const MINIMUM: Version = Version(0, 147, 0);
/// How long `codex --version` and `codex app-server daemon version` may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest a wake that may not steer waits for the running turn to end.
pub const HOLD_MAX: Duration = Duration::from_secs(15 * 60);
/// How long a refused steer waits for the turn's `turn/completed` before it gives up.
const STALE_SETTLE: Duration = Duration::from_secs(2);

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
            host: crate::bridge::embedding::embedding_host(env.iter()),
            version: tokio::sync::OnceCell::new(),
            conn: tokio::sync::Mutex::new(None),
            disabled: StdMutex::new(None),
            reason: StdMutex::new(None),
            off: watch::channel(false).0,
        }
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
        let resumed = match rpc
            .request("thread/resume", json!({ "threadId": thread }))
            .await
        {
            Ok(v) => v,
            Err(e) => {
                if e.unsupported() {
                    self.disable(unsupported(&e, "thread/resume"));
                }
                return Err(unsupported(&e, "thread/resume"));
            }
        };
        let (tx, turn) = watch::channel(active_turn(&resumed));
        let ours = thread.to_string();
        let watcher = tokio::spawn(async move {
            loop {
                let note = match notes.recv().await {
                    Ok(n) => n,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                };
                track_turn(&note, &ours, &tx);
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
        let params = json!({
            "threadId": conn.thread,
            "input": [{ "type": "text", "text": d.text }],
            "clientUserMessageId": d.id,
        });
        match conn.rpc.request("turn/start", params).await {
            Ok(_) => PokeOutcome::Sent,
            Err(e) => self.failed(&e, "turn/start"),
        }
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

/// The in-progress turn in a `thread/resume` answer, if any.
fn active_turn(resumed: &Value) -> Option<String> {
    resumed
        .pointer("/thread/turns")
        .and_then(Value::as_array)?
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
                *self.reason.lock().expect("reason lock") = None;
                true
            }
            Err(why) => {
                self.set_reason(why);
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
}

impl CodexAdapter {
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
