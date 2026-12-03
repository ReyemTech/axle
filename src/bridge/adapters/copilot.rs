//! The GitHub Copilot CLI's embedded server (harness adapters design, step 5).
//!
//! `axl copilot` starts `copilot --ui-server --port <free>` and exports
//! `AXL_COPILOT_SERVER=127.0.0.1:<port>`. Copilot passes its environment on to its hooks
//! and its MCP servers, so the hooks record `{address, sessionId}` as a `copilot-ui` record
//! in `<copilot-pid>.wake.json`, and the bridge finds the same address in its own
//! environment, with Copilot's session id in `COPILOT_AGENT_SESSION_ID` as a fallback until
//! a hook has run.
//!
//! The bridge connects over loopback TCP and speaks JSON-RPC 2.0 with `Content-Length`
//! framing (`copilot_rpc`): `connect { token: null, supportedTaskKinds: [] }`, then
//! `session.resume { sessionId }`. A wake is `session.send { sessionId, prompt, mode }`:
//! `enqueue` starts a turn on an idle session, `immediate` adds to a running turn and is
//! used only when the server allowed the wake to steer (human mail, or review or CI on an
//! owned task). A wake that may not steer waits in the bridge until the turn ends.
//! `session.event` notifications give the turn: `user.message` and `assistant.turn_start`
//! mean busy, `session.idle` means idle.
//!
//! Fail closed: a Copilot below `MINIMUM`, an unreadable version, no recorded server, an
//! address that is not loopback, a failed handshake, or a server that does not know a
//! method all mean `wake: none`, and the hooks keep delivering mail at the next turn.
//!
//! Until the store accepts the `copilot-ui` channel (axl-280c2329, harness adapters plan
//! Task 1b), the heartbeat reports `none` even while the adapter is attached: the server
//! cannot store the value yet. The adapter's turn state still reaches the server.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::bridge::copilot_rpc::{CopilotRpc, RpcError};
use crate::bridge::project::Env;
use crate::bridge::session_file;
use crate::bridge::wake::{Delivery, Gate, PokeOutcome, Version, WakeAdapter};
use crate::domain::{SessionId, TurnState, WakeChannel};

/// `--ui-server`, the server beside the TUI that SDK clients can attach to.
pub const MINIMUM: Version = Version(1, 0, 100);
/// The environment variable `axl copilot` sets to the server it asked Copilot to open.
pub const SERVER_ENV: &str = "AXL_COPILOT_SERVER";
/// Copilot's session id, which it gives its MCP servers and shell commands.
pub const SESSION_ENV: &str = "COPILOT_AGENT_SESSION_ID";
/// The binary to probe instead of the first `copilot` on `PATH`.
pub const BIN_ENV: &str = "AXL_COPILOT_BIN";
/// The channel name the store will accept once axl-280c2329 (Task 1b) lands.
// TODO(axl-280c2329): report `WakeChannel::CopilotUi` from `channel()` once the store's
// `wake_channel` CHECK allows `copilot-ui`.
pub const CHANNEL_NAME: &str = "copilot-ui";
/// How long `copilot --version` may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest a wake that may not steer waits for the running turn to end.
pub const HOLD_MAX: Duration = Duration::from_secs(15 * 60);
/// How long a failed `immediate` waits for the turn's `session.idle` before giving up.
const STALE_SETTLE: Duration = Duration::from_secs(2);
/// How often an attached adapter re-reads the wake file for a new target (`/new`,
/// `/resume` and a restarted `axl copilot` record another session or server).
pub const TARGET_POLL: Duration = Duration::from_secs(1);
/// The longest a Copilot session id taken from a record or the environment, in bytes.
const ID_MAX: usize = 256;

/// The first executable `copilot` in the `path_env` directories, if any.
pub fn find_copilot_in(path_env: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path_env?)
        .map(|d| d.join("copilot"))
        .find(|c| {
            std::fs::metadata(c)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// `$AXL_COPILOT_BIN` when set, else the first `copilot` on `PATH`, else plain `copilot`.
pub fn find_copilot(env: &Env) -> PathBuf {
    env.get(BIN_ENV)
        .filter(|b| !b.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| find_copilot_in(env.get("PATH")))
        .unwrap_or_else(|| PathBuf::from("copilot"))
}

/// `copilot --version`, parsed; `None` when it does not run in time, fails, or prints no
/// version.
pub async fn copilot_version(bin: &Path) -> Option<Version> {
    let run = tokio::process::Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(PROBE_TIMEOUT, run).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    Version::find(&String::from_utf8_lossy(&out.stdout))
}

/// The wake gate for the Copilot at `bin`.
pub async fn gate(bin: &Path) -> Gate {
    Gate::check(copilot_version(bin).await, MINIMUM)
}

/// `address` when it is a loopback `ip:port`: the embedded server is unauthenticated, and
/// Axle never sends a prompt anywhere else.
pub fn loopback(address: &str) -> Option<String> {
    let addr: SocketAddr = address.trim().parse().ok()?;
    addr.ip().is_loopback().then(|| addr.to_string())
}

fn valid_id(id: &str) -> Option<String> {
    let id = id.trim();
    (!id.is_empty() && id.len() <= ID_MAX).then(|| id.to_string())
}

/// What a `session.event` notification says about `session`'s turn, if anything.
pub fn turn_from_event(note: &Value, session: &str) -> Option<TurnState> {
    if note.get("method").and_then(Value::as_str) != Some("session.event") {
        return None;
    }
    let params = note.get("params")?;
    if params.get("sessionId").and_then(Value::as_str) != Some(session) {
        return None;
    }
    match params.pointer("/event/type").and_then(Value::as_str)? {
        "user.message" | "assistant.turn_start" => Some(TurnState::Busy),
        "session.idle" => Some(TurnState::Idle),
        _ => None,
    }
}

/// The `connect` handshake: no token (the `--ui-server` listener takes none) and no task
/// kinds, so the server hands Axle no work of its own.
pub fn connect_params() -> Value {
    json!({ "token": null, "supportedTaskKinds": [] })
}

/// One wake as `session.send`.
pub fn send_params(session: &str, text: &str, mode: &str) -> Value {
    json!({ "sessionId": session, "prompt": text, "mode": mode })
}

/// One attached Copilot session.
struct Conn {
    rpc: CopilotRpc,
    address: String,
    session: String,
    /// The turn as `session.event` last told it; `Unknown` until the first event.
    turn: watch::Receiver<TurnState>,
    watcher: tokio::task::JoinHandle<()>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// Wakes a Copilot CLI session through its embedded server.
pub struct CopilotAdapter {
    bin: PathBuf,
    home: PathBuf,
    harness_pid: u32,
    session: SessionId,
    /// `AXL_COPILOT_SERVER` and `COPILOT_AGENT_SESSION_ID` from the bridge's environment.
    env_target: Option<(String, String)>,
    version: tokio::sync::OnceCell<Gate>,
    conn: tokio::sync::Mutex<Option<Arc<Conn>>>,
    /// Set when the server refused a method: the channel stays off for this session.
    disabled: StdMutex<Option<String>>,
    reason: StdMutex<Option<String>>,
    /// Flips to true when the channel is turned off, so the active wake round ends.
    off: watch::Sender<bool>,
    /// The note about the channel being stored only after axl-280c2329 was logged.
    noted: AtomicBool,
}

impl CopilotAdapter {
    pub fn new(
        bin: PathBuf,
        home: PathBuf,
        harness_pid: u32,
        session: SessionId,
        env: &Env,
    ) -> Self {
        let env_target = env
            .get(SERVER_ENV)
            .zip(env.get(SESSION_ENV))
            .and_then(|(a, s)| Some((a.trim().to_string(), valid_id(s)?)));
        Self {
            bin,
            home,
            harness_pid,
            session,
            env_target,
            version: tokio::sync::OnceCell::new(),
            conn: tokio::sync::Mutex::new(None),
            disabled: StdMutex::new(None),
            reason: StdMutex::new(None),
            off: watch::channel(false).0,
            noted: AtomicBool::new(false),
        }
    }

    fn set_reason(&self, why: impl Into<String>) {
        *self.reason.lock().expect("reason lock") = Some(why.into());
    }

    fn disable(&self, why: String) {
        self.set_reason(why.clone());
        *self.disabled.lock().expect("disabled lock") = Some(why);
        self.off.send_replace(true);
    }

    fn is_disabled(&self) -> bool {
        self.disabled.lock().expect("disabled lock").is_some()
    }

    /// The server and Copilot session to attach to: the hook's record for this bridge
    /// session first (it follows `/resume` and `/new`), else the bridge's environment.
    fn target(&self) -> Option<(String, String)> {
        let path = session_file::wake_path(&self.home, self.harness_pid);
        let recorded = session_file::read_wake(&path)
            .filter(|w| w.session_id == self.session)
            .and_then(|w| {
                w.copilot()
                    .and_then(|(a, s)| Some((a.to_string(), valid_id(s)?)))
            });
        recorded.or_else(|| self.env_target.clone())
    }

    async fn version_gate(&self) -> Gate {
        self.version.get_or_init(|| gate(&self.bin)).await.clone()
    }

    async fn open(&self, address: &str, session: &str) -> Result<Conn, String> {
        let rpc = CopilotRpc::connect(address)
            .await
            .map_err(|e| format!("cannot reach the Copilot server at {address}: {e}"))?;
        let what = |e: &RpcError, method: &str| {
            if e.unsupported() {
                format!("the Copilot server does not support {method} ({e})")
            } else {
                format!("Copilot {method} failed: {e}")
            }
        };
        if let Err(e) = rpc
            .request_within(
                "connect",
                connect_params(),
                crate::bridge::copilot_rpc::CONNECT_TIMEOUT,
            )
            .await
        {
            if e.unsupported() {
                self.disable(what(&e, "connect"));
            }
            return Err(what(&e, "connect"));
        }
        // Subscribe before resuming, so no turn event is missed.
        let mut notes = rpc.notifications();
        if let Err(e) = rpc
            .request("session.resume", json!({ "sessionId": session }))
            .await
        {
            if e.unsupported() {
                self.disable(what(&e, "session.resume"));
            }
            return Err(what(&e, "session.resume"));
        }
        let (tx, turn) = watch::channel(TurnState::Unknown);
        let ours = session.to_string();
        let watcher = tokio::spawn(async move {
            loop {
                let note = match notes.recv().await {
                    Ok(n) => n,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                };
                if let Some(state) = turn_from_event(&note, &ours) {
                    tx.send_replace(state);
                }
            }
        });
        Ok(Conn {
            rpc,
            address: address.to_string(),
            session: session.to_string(),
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

    async fn send(&self, conn: &Conn, d: &Delivery, mode: &str) -> Result<(), RpcError> {
        conn.rpc
            .request("session.send", send_params(&conn.session, &d.text, mode))
            .await
            .map(|_| ())
    }

    fn failed(&self, e: &RpcError) -> PokeOutcome {
        if e.unsupported() {
            self.disable(format!(
                "the Copilot server does not support session.send ({e})"
            ));
        }
        PokeOutcome::Failed(format!("Copilot session.send failed: {e}"))
    }

    async fn deliver_on(&self, conn: &Conn, d: &Delivery) -> PokeOutcome {
        let busy = *conn.turn.borrow() == TurnState::Busy;
        if busy && d.steer_ok {
            return match self.send(conn, d, "immediate").await {
                Ok(()) => PokeOutcome::Sent,
                Err(e) if e.unsupported() => self.failed(&e),
                // The turn may have ended under us: give its `session.idle` a moment, then
                // start one, once.
                Err(e) => {
                    let mut t = conn.turn.clone();
                    let idle =
                        tokio::time::timeout(STALE_SETTLE, t.wait_for(|s| *s != TurnState::Busy))
                            .await
                            .is_ok_and(|r| r.is_ok());
                    if idle {
                        self.enqueue(conn, d).await
                    } else {
                        PokeOutcome::Failed(format!("Copilot session.send failed: {e}"))
                    }
                }
            };
        }
        if busy {
            // Not allowed to steer: wait for the turn to end, then start one.
            let mut turn = conn.turn.clone();
            let ended = tokio::select! {
                r = tokio::time::timeout(HOLD_MAX, turn.wait_for(|s| *s != TurnState::Busy)) => {
                    matches!(r, Ok(Ok(_)))
                }
                () = conn.rpc.closed() => false,
            };
            if !ended {
                return if conn.rpc.is_closed() {
                    PokeOutcome::Failed(
                        "the Copilot server connection closed while the turn ran".into(),
                    )
                } else {
                    PokeOutcome::Held(format!(
                        "the Copilot turn did not end within {} min",
                        HOLD_MAX.as_secs() / 60
                    ))
                };
            }
        }
        // Idle, or not known: `enqueue` starts a turn on an idle session and queues behind
        // a running one, so it never adds to a turn.
        self.enqueue(conn, d).await
    }

    async fn enqueue(&self, conn: &Conn, d: &Delivery) -> PokeOutcome {
        match self.send(conn, d, "enqueue").await {
            Ok(()) => PokeOutcome::Sent,
            Err(e) => self.failed(&e),
        }
    }
}

#[async_trait]
impl WakeAdapter for CopilotAdapter {
    fn channel(&self) -> WakeChannel {
        // TODO(axl-280c2329): `WakeChannel::CopilotUi` (`CHANNEL_NAME`) once the store
        // accepts it.
        WakeChannel::None
    }

    async fn check(&self) -> bool {
        let disabled = self.disabled.lock().expect("disabled lock").clone();
        if let Some(why) = disabled {
            self.set_reason(why);
            *self.conn.lock().await = None;
            return false;
        }
        self.off.send_replace(false);
        let Some((address, session)) = self.target() else {
            *self.conn.lock().await = None;
            self.set_reason(
                "no Copilot server recorded (start Copilot with `axl copilot` to make it wakeable)",
            );
            return false;
        };
        let Some(address) = loopback(&address) else {
            *self.conn.lock().await = None;
            self.set_reason(format!(
                "the Copilot server address {address:?} is not a loopback ip:port"
            ));
            return false;
        };
        let mut conn = self.conn.lock().await;
        if let Some(c) = conn.as_ref()
            && !c.rpc.is_closed()
            && c.address == address
            && c.session == session
        {
            return true;
        }
        *conn = None;
        if let Some(why) = self.version_gate().await.reason() {
            self.set_reason(format!("Copilot {why}"));
            return false;
        }
        match self.open(&address, &session).await {
            Ok(c) => {
                *conn = Some(Arc::new(c));
                *self.reason.lock().expect("reason lock") = None;
                if !self.noted.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "axl: Copilot wake attached; the {CHANNEL_NAME} channel is reported as \
                         none until the server can store it"
                    );
                }
                true
            }
            Err(why) => {
                self.set_reason(why);
                false
            }
        }
    }

    /// Attached, the turn from `session.event` is exact even though the channel reports
    /// `none` until the store accepts `copilot-ui` (axl-280c2329); unattached, disabled or
    /// gated off, `turn_state` is `None`.
    fn turns_without_channel(&self) -> bool {
        true
    }

    async fn turn_state(&self) -> Option<TurnState> {
        let conn = self.current().await?;
        let state = *conn.turn.borrow();
        (state != TurnState::Unknown).then_some(state)
    }

    async fn poke(&self, text: &str) -> PokeOutcome {
        self.deliver(&Delivery::new(text, None, false)).await
    }

    async fn deliver(&self, d: &Delivery) -> PokeOutcome {
        let Some(conn) = self.current().await else {
            return PokeOutcome::Failed(match self.reason() {
                Some(why) if self.is_disabled() => format!("no Copilot wake channel ({why})"),
                _ => "no Copilot server connection".into(),
            });
        };
        let outcome = self.deliver_on(&conn, d).await;
        if self.is_disabled() {
            *self.conn.lock().await = None;
        }
        outcome
    }

    fn deliver_timeout(&self) -> Duration {
        HOLD_MAX + Duration::from_secs(60)
    }

    /// Resolves when the channel is turned off, the connection drops, or the hooks record
    /// another target (session id or address) than the attached one. On a new target the
    /// connection is dropped at once, so the old session's turn stops overriding the hooks'
    /// report, and the next `check` attaches to the new one.
    async fn closed(&self) {
        let mut off = self.off.subscribe();
        let Some(conn) = self.conn.lock().await.clone() else {
            return;
        };
        let moved = async {
            let mut tick = tokio::time::interval(TARGET_POLL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let same = self
                    .target()
                    .and_then(|(a, s)| Some((loopback(&a)?, s)))
                    .is_some_and(|(a, s)| a == conn.address && s == conn.session);
                if !same {
                    return;
                }
            }
        };
        let target_changed = tokio::select! {
            _ = off.wait_for(|o| *o) => false,
            () = conn.rpc.closed() => false,
            () = moved => true,
        };
        if target_changed {
            let mut current = self.conn.lock().await;
            if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn)) {
                *current = None;
            }
        }
    }

    fn reason(&self) -> Option<String> {
        self.reason.lock().expect("reason lock").clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_addresses() {
        assert_eq!(
            loopback("127.0.0.1:4321").as_deref(),
            Some("127.0.0.1:4321")
        );
        assert_eq!(loopback("[::1]:4321").as_deref(), Some("[::1]:4321"));
        assert_eq!(loopback("10.0.0.2:4321"), None);
        assert_eq!(loopback("localhost:4321"), None);
        assert_eq!(loopback("127.0.0.1"), None);
    }

    #[test]
    fn events_for_other_sessions_are_ignored() {
        let note = |s: &str, t: &str| json!({"method": "session.event", "params": {"sessionId": s, "event": {"type": t}}});
        assert_eq!(
            turn_from_event(&note("a", "assistant.turn_start"), "a"),
            Some(TurnState::Busy)
        );
        assert_eq!(
            turn_from_event(&note("a", "user.message"), "a"),
            Some(TurnState::Busy)
        );
        assert_eq!(
            turn_from_event(&note("a", "session.idle"), "a"),
            Some(TurnState::Idle)
        );
        assert_eq!(turn_from_event(&note("b", "session.idle"), "a"), None);
        assert_eq!(turn_from_event(&note("a", "assistant.message"), "a"), None);
    }
}
