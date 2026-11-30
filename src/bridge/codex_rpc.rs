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

/// The WebSocket handshake and `initialize` together must finish within this.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// One request's answer must arrive within this.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The JSON-RPC code for an unknown method.
const METHOD_NOT_FOUND: i64 = -32601;

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// The app-server answered with an error.
    Remote { code: Option<i64>, message: String },
    /// The connection is gone.
    Closed,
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
            RpcError::Closed | RpcError::Timeout => false,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Remote { message, .. } => write!(f, "{message}"),
            RpcError::Closed => write!(f, "the Codex app-server connection closed"),
            RpcError::Timeout => write!(f, "the Codex app-server did not answer in time"),
        }
    }
}

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// One connection to an app-server. Dropping it closes the connection and stops the proxy.
pub struct CodexRpc {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    notes: broadcast::Sender<Value>,
    closed: watch::Receiver<bool>,
    tasks: Vec<JoinHandle<()>>,
    _child: Option<tokio::process::Child>,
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
        Self::handshake(stream, Some(child)).await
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
            return Self::handshake(stream, None).await;
        }
        if !url.starts_with("ws://") {
            return Err(std::io::Error::other(format!(
                "{url}: only ws:// and unix:// app-servers are supported"
            )));
        }
        let (ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(url))
            .await
            .map_err(|_| timed_out())?
            .map_err(std::io::Error::other)?;
        Ok(Self::start(ws, None))
    }

    async fn handshake<S>(stream: S, child: Option<tokio::process::Child>) -> std::io::Result<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (ws, _) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::client_async("ws://localhost/", stream),
        )
        .await
        .map_err(|_| timed_out())?
        .map_err(std::io::Error::other)?;
        Ok(Self::start(ws, child))
    }

    fn start<S>(
        ws: tokio_tungstenite::WebSocketStream<S>,
        child: Option<tokio::process::Child>,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sink, mut stream) = ws.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let (notes, _) = broadcast::channel(256);
        let (closed_tx, closed) = watch::channel(false);
        let closed_tx = Arc::new(closed_tx);

        let writer_closed = closed_tx.clone();
        let writer = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
            let _ = writer_closed.send(true);
        });

        let reader_pending = pending.clone();
        let reader_notes = notes.clone();
        let reader = tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                route(value, &reader_pending, &reader_notes);
            }
            let _ = closed_tx.send(true);
            let waiting: Vec<_> = reader_pending
                .lock()
                .expect("pending lock")
                .drain()
                .collect();
            for (_, tx) in waiting {
                let _ = tx.send(Err(RpcError::Closed));
            }
        });

        Self {
            out,
            pending,
            next: AtomicU64::new(1),
            notes,
            closed,
            tasks: vec![writer, reader],
            _child: child,
        }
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
            return Err(RpcError::Closed);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        let frame = json!({ "id": id, "method": method, "params": params }).to_string();
        if self.out.send(frame).is_err() {
            self.pending.lock().expect("pending lock").remove(&id);
            return Err(RpcError::Closed);
        }
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(RpcError::Closed),
            Err(_) => {
                self.pending.lock().expect("pending lock").remove(&id);
                Err(RpcError::Timeout)
            }
        }
    }

    /// Sends a notification (no answer).
    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        let frame = json!({ "method": method, "params": params }).to_string();
        self.out.send(frame).map_err(|_| RpcError::Closed)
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

fn timed_out() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the Codex app-server did not answer the WebSocket handshake in time",
    )
}
