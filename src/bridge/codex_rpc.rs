//! A JSON-RPC client for the Codex app-server, over WebSocket (harness adapters design,
//! step 1): one JSON message per text frame and no `jsonrpc` field, as the app-server
//! speaks it. Two transports:
//!
//! - **proxy**: spawn `codex app-server proxy`, which relays its stdio to the managed
//!   daemon's control socket, and speak WebSocket over the child's stdin and stdout;
//! - **url**: `ws://host:port`, or `unix://PATH`, for an app-server `axl codex` started.
//!
//! Requests the app-server sends to its clients (approvals and the like) are left alone:
//! the TUI answers them, and an answer from Axle could decide something for the user.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

/// The WebSocket handshake and `initialize` together must finish within this.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// One request's answer must arrive within this.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest message Axle reads from the app-server. A `thread/resume` answer carries the
/// whole thread, and a long thread's runs to hundreds of MiB (tungstenite's default caps of
/// 16 MiB a frame and 64 MiB a message closed the connection on every resume).
pub const MAX_MESSAGE: usize = 1 << 30;
/// The JSON-RPC code for an unknown method.
const METHOD_NOT_FOUND: i64 = -32601;

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// The app-server answered with an error.
    Remote { code: Option<i64>, message: String },
    /// The connection is gone.
    Closed,
    /// The connection failed reading or writing; the transport's own error follows.
    Transport(String),
    /// No answer in time.
    Timeout,
}

impl RpcError {
    /// The app-server does not know the method, or did not accept the shape of its
    /// parameters: a protocol Axle has not verified, so the channel turns off.
    pub fn unsupported(&self) -> bool {
        match self {
            RpcError::Remote { code, message } => {
                let m = message.to_ascii_lowercase();
                *code == Some(METHOD_NOT_FOUND)
                    || m.contains("method not found")
                    || m.contains("unknown variant")
                    || m.contains("unknown method")
            }
            RpcError::Closed | RpcError::Transport(_) | RpcError::Timeout => false,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Remote { message, .. } => write!(f, "{message}"),
            RpcError::Closed => write!(f, "the Codex app-server connection closed"),
            RpcError::Transport(why) => {
                write!(f, "the Codex app-server connection failed: {why}")
            }
            RpcError::Timeout => write!(f, "the Codex app-server did not answer in time"),
        }
    }
}

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// The WebSocket limits for every app-server connection: no frame cap, `MAX_MESSAGE` a
/// message.
pub fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_frame_size(None)
        .max_message_size(Some(MAX_MESSAGE))
}

/// One connection to an app-server. Dropping it closes the connection and stops the proxy.
pub struct CodexRpc {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    notes: broadcast::Sender<Value>,
    closed: watch::Receiver<bool>,
    /// Why the connection ended, when a transport error ended it.
    failure: Arc<StdMutex<Option<String>>>,
    tasks: Vec<JoinHandle<()>>,
    /// The proxy process, until [`CodexRpc::stop_child`] takes it.
    child: StdMutex<Option<Proxy>>,
}

/// The pids of `app-server proxy` children this process holds and has not waited on: an
/// in-place switch signals and hands over the ones a connection still being opened holds.
static PROXIES: StdMutex<std::collections::BTreeSet<u32>> =
    StdMutex::new(std::collections::BTreeSet::new());

/// A proxy child, registered in `PROXIES` for as long as it is held. The registration is
/// dropped first, so a pid is never listed once the child may have been reaped.
type Proxy = (ProxyPid, tokio::process::Child);

struct ProxyPid(Option<u32>);

impl ProxyPid {
    fn new(pid: Option<u32>) -> Self {
        if let Some(pid) = pid {
            PROXIES.lock().expect("proxies lock").insert(pid);
        }
        Self(pid)
    }
}

impl Drop for ProxyPid {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            PROXIES.lock().expect("proxies lock").remove(&pid);
        }
    }
}

/// Before an in-place switch: sends SIGTERM to every proxy child still held (one a
/// connection being opened holds, which the adapter could not stop), and returns their
/// pids for the next process image to reap.
pub fn signal_held_proxies() -> Vec<u32> {
    // Locked throughout: a registration is dropped before its child, so no child listed
    // here can be dropped and reaped (and its pid reused) until every signal is sent.
    let held = PROXIES.lock().expect("proxies lock");
    for &pid in held.iter() {
        if let Ok(raw) = libc::pid_t::try_from(pid) {
            // SAFETY: a registered pid is a held, unwaited child, so it is not reused.
            unsafe { libc::kill(raw, libc::SIGTERM) };
        }
    }
    held.iter().copied().collect()
}

impl Drop for CodexRpc {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl CodexRpc {
    /// Spawns `<bin> app-server proxy` and opens a WebSocket over its stdio.
    pub async fn proxy(bin: &Path) -> std::io::Result<Self> {
        let mut child = tokio::process::Command::new(bin)
            .args(["app-server", "proxy"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let (Some(stdout), Some(stdin)) = (child.stdout.take(), child.stdin.take()) else {
            return Err(std::io::Error::other("codex app-server proxy has no stdio"));
        };
        let stream = tokio::io::join(stdout, stdin);
        let proxy = (ProxyPid::new(child.id()), child);
        Self::handshake(stream, Some(proxy), ws_config()).await
    }

    /// Connects to `ws://host:port` or `unix://PATH`.
    pub async fn connect(url: &str) -> std::io::Result<Self> {
        if let Some(path) = url.strip_prefix("unix://") {
            if !path.starts_with('/') {
                return Err(std::io::Error::other(format!(
                    "{url}: a unix:// app-server needs an absolute socket path"
                )));
            }
            let stream =
                tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::UnixStream::connect(path))
                    .await
                    .map_err(|_| timed_out())??;
            return Self::handshake(stream, None, ws_config()).await;
        }
        if !url.starts_with("ws://") {
            return Err(std::io::Error::other(format!(
                "{url}: only ws:// and unix:// app-servers are supported"
            )));
        }
        let (ws, _) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(url, Some(ws_config()), false),
        )
        .await
        .map_err(|_| timed_out())?
        .map_err(std::io::Error::other)?;
        Ok(Self::start(ws, None))
    }

    async fn handshake<S>(
        stream: S,
        child: Option<Proxy>,
        config: WebSocketConfig,
    ) -> std::io::Result<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (ws, _) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::client_async_with_config("ws://localhost/", stream, Some(config)),
        )
        .await
        .map_err(|_| timed_out())?
        .map_err(std::io::Error::other)?;
        Ok(Self::start(ws, child))
    }

    fn start<S>(ws: tokio_tungstenite::WebSocketStream<S>, child: Option<Proxy>) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sink, mut stream) = ws.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let (notes, _) = broadcast::channel(256);
        let (closed_tx, closed) = watch::channel(false);
        let closed_tx = Arc::new(closed_tx);
        let failure: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));

        let writer_closed = closed_tx.clone();
        let writer_failure = failure.clone();
        let writer = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if let Err(e) = sink.send(Message::text(text)).await {
                    writer_failure
                        .lock()
                        .expect("failure lock")
                        .get_or_insert_with(|| e.to_string());
                    break;
                }
            }
            let _ = sink.close().await;
            let _ = writer_closed.send(true);
        });

        let reader_pending = pending.clone();
        let reader_notes = notes.clone();
        let reader_failure = failure.clone();
        let reader = tokio::spawn(async move {
            while let Some(read) = stream.next().await {
                let msg = match read {
                    Ok(msg) => msg,
                    // A read error ends the connection; keep its text, so the requests it
                    // fails say why (a message over the size limit, say).
                    Err(e) => {
                        reader_failure
                            .lock()
                            .expect("failure lock")
                            .get_or_insert_with(|| e.to_string());
                        break;
                    }
                };
                let value = match &msg {
                    Message::Text(t) => serde_json::from_str::<Value>(t.as_str()),
                    Message::Close(_) => break,
                    _ => continue,
                };
                drop(msg);
                let Ok(value) = value else {
                    continue;
                };
                route(value, &reader_pending, &reader_notes);
            }
            let why = closed_error(&reader_failure);
            let _ = closed_tx.send(true);
            let waiting: Vec<_> = reader_pending
                .lock()
                .expect("pending lock")
                .drain()
                .collect();
            for (_, tx) in waiting {
                let _ = tx.send(Err(why.clone()));
            }
        });

        Self {
            out,
            pending,
            next: AtomicU64::new(1),
            notes,
            closed,
            failure,
            tasks: vec![writer, reader],
            child: StdMutex::new(child),
        }
    }

    /// Stops the proxy process, if any, before an in-place switch (`reexec`): an exec would
    /// leave it without its pipes, and unreaped. Returns its pid when it was not reaped
    /// within twice `grace`, for the next process image to reap.
    pub async fn stop_child(&self, grace: Duration) -> Option<u32> {
        let (registered, child) = self.child.lock().expect("child lock").take()?;
        // Unlisted before it is waited on: a listed pid is never one that may be reaped.
        drop(registered);
        stop_child(child, grace).await
    }

    /// Sends a request and waits for its answer (at most `REQUEST_TIMEOUT`).
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.request_within(method, params, REQUEST_TIMEOUT).await
    }

    pub async fn request_within(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value, RpcError> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        let frame = json!({ "id": id, "method": method, "params": params }).to_string();
        if self.out.send(frame).is_err() {
            self.pending.lock().expect("pending lock").remove(&id);
            return Err(self.closed_error());
        }
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(self.closed_error()),
            Err(_) => {
                self.pending.lock().expect("pending lock").remove(&id);
                Err(RpcError::Timeout)
            }
        }
    }

    /// Sends a notification (no answer).
    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        let frame = json!({ "method": method, "params": params }).to_string();
        self.out.send(frame).map_err(|_| self.closed_error())
    }

    /// The error for a request on a connection that is gone: the transport error that
    /// ended it, else `Closed`.
    fn closed_error(&self) -> RpcError {
        closed_error(&self.failure)
    }

    /// Every notification from here on (`{"method", "params"}`).
    pub fn notifications(&self) -> broadcast::Receiver<Value> {
        self.notes.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Resolves once the connection is gone.
    pub async fn closed(&self) {
        let mut closed = self.closed.clone();
        let _ = closed.wait_for(|c| *c).await;
    }
}

/// An answer goes to its waiting request; a notification to the subscribers; a request
/// from the server is ignored.
fn route(value: Value, pending: &Pending, notes: &broadcast::Sender<Value>) {
    let method = value.get("method").and_then(Value::as_str).is_some();
    match (value.get("id").and_then(Value::as_u64), method) {
        (Some(id), false) => {
            let Some(tx) = pending.lock().expect("pending lock").remove(&id) else {
                return;
            };
            let answer = match value.get("error") {
                Some(e) if !e.is_null() => Err(RpcError::Remote {
                    code: e.get("code").and_then(Value::as_i64),
                    message: e
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("the Codex app-server refused the request")
                        .to_string(),
                }),
                _ => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(answer);
        }
        (None, true) => {
            let _ = notes.send(value);
        }
        _ => {}
    }
}

fn closed_error(failure: &StdMutex<Option<String>>) -> RpcError {
    match failure.lock().expect("failure lock").clone() {
        Some(why) => RpcError::Transport(why),
        None => RpcError::Closed,
    }
}

fn timed_out() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the Codex app-server did not answer the WebSocket handshake in time",
    )
}

/// Sends `child` SIGTERM and waits up to `grace`, then SIGKILL and up to `grace` again;
/// the pid when it is still not reaped.
pub async fn stop_child(mut child: tokio::process::Child, grace: Duration) -> Option<u32> {
    let pid = child.id()?;
    if let Ok(raw) = libc::pid_t::try_from(pid) {
        // SAFETY: `pid` is our unreaped child (tokio has not waited on it), so not reused.
        unsafe { libc::kill(raw, libc::SIGTERM) };
    }
    if tokio::time::timeout(grace, child.wait()).await.is_ok() {
        return None;
    }
    let _ = child.start_kill();
    if tokio::time::timeout(grace, child.wait()).await.is_ok() {
        return None;
    }
    Some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gone(pid: u32) -> bool {
        // SAFETY: signal 0 only checks the pid; a zombie still answers.
        unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), 0) != 0 }
    }

    /// The proxy is stopped and reaped before an exec, even one that ignores SIGTERM.
    #[tokio::test]
    async fn a_child_is_stopped_and_reaped() {
        for (script, slow) in [
            ("exec sleep 30", false),
            ("trap '' TERM; exec sleep 30", true),
        ] {
            let child = tokio::process::Command::new("/bin/sh")
                .args(["-c", script])
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = child.id().unwrap();
            // Let the shell set its trap before it is signalled.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let started = std::time::Instant::now();
            assert_eq!(stop_child(child, Duration::from_millis(500)).await, None);
            assert_eq!(
                started.elapsed() >= Duration::from_millis(500),
                slow,
                "{script}"
            );
            assert!(gone(pid), "{script}: reaped, not a zombie");
        }
    }

    /// A proxy held by a connection still being opened is signalled and handed over;
    /// once dropped it is no longer listed.
    #[tokio::test]
    async fn a_held_proxy_is_signalled_and_listed() {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let registered = ProxyPid::new(Some(pid));
        assert!(signal_held_proxies().contains(&pid));
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("SIGTERM ends it")
            .unwrap();
        drop(registered);
        assert!(!signal_held_proxies().contains(&pid));
    }

    #[test]
    fn the_limits_admit_a_long_thread() {
        let c = ws_config();
        assert_eq!(c.max_frame_size, None);
        assert_eq!(c.max_message_size, Some(1 << 30));
    }

    #[test]
    fn a_transport_error_is_not_unsupported() {
        let e = RpcError::Transport("Space limit exceeded: Message too long".into());
        assert!(!e.unsupported());
        assert!(e.to_string().contains("Message too long"), "{e}");
    }

    /// An answer over the reader's limit ends the connection, and the waiting request fails
    /// with the read error's text, not a bare "closed".
    #[tokio::test]
    async fn the_read_error_reaches_the_request() {
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(server).await.unwrap();
            let Some(Ok(Message::Text(text))) = ws.next().await else {
                return;
            };
            let v: Value = serde_json::from_str(text.as_str()).unwrap();
            let big = json!({"id": v["id"], "result": {"pad": "x".repeat(8 * 1024)}});
            let _ = ws.send(Message::text(big.to_string())).await;
            // Hold the socket open: only the size limit may end the connection.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let small = WebSocketConfig::default().max_message_size(Some(1024));
        let rpc = CodexRpc::handshake(client, None, small).await.unwrap();
        let err = rpc
            .request_within("thread/resume", json!({}), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, RpcError::Transport(_)), "{err:?}");
        let text = err.to_string();
        assert!(
            text.to_ascii_lowercase().contains("message too long"),
            "{text}"
        );
        assert!(!err.unsupported());
        // A later request on the dead connection says the same.
        let again = rpc.request("turn/start", json!({})).await.unwrap_err();
        assert_eq!(again, err);
    }
}
