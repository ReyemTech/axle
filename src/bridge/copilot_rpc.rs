//! A JSON-RPC 2.0 client for the GitHub Copilot CLI's embedded server (harness adapters
//! design, step 5): the server `copilot --ui-server --port <p>` opens beside its TUI, on
//! loopback TCP.
//!
//! Framing is the Language Server Protocol's, which `vscode-jsonrpc`'s `StreamMessageReader`
//! (what the Copilot SDK uses) reads: a `Content-Length: <bytes>` header, optional other
//! headers, a blank line (`\r\n\r\n`), then exactly that many bytes of JSON.
//!
//! Requests the server sends to its clients (user input, permissions and the like) are left
//! alone: the TUI answers them, and an answer from Axle could decide something for the user.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use bytes::{Buf, BytesMut};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// Connecting must finish within this.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// One request's answer must arrive within this.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest message Axle reads from the server. A `session.resume` answer can carry the
/// session's state; anything above this ends the connection.
pub const MAX_MESSAGE: usize = 64 << 20;
/// The longest header block read before the blank line, in bytes.
const MAX_HEADER: usize = 8 << 10;
/// The JSON-RPC code for an unknown method.
const METHOD_NOT_FOUND: i64 = -32601;

/// Why a buffer could not be read as frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// A header block without a `Content-Length` header.
    MissingLength,
    /// A `Content-Length` that is not a number, or is over `MAX_MESSAGE`.
    BadLength(String),
    /// A header block longer than the limit without a blank line.
    HeaderTooLong,
    /// A body that is not JSON.
    BadJson(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::MissingLength => write!(f, "a frame without a Content-Length header"),
            FrameError::BadLength(v) => write!(f, "a frame with a bad Content-Length ({v})"),
            FrameError::HeaderTooLong => write!(f, "a frame header over {MAX_HEADER} bytes"),
            FrameError::BadJson(e) => write!(f, "a frame body that is not JSON ({e})"),
        }
    }
}

impl std::error::Error for FrameError {}

/// One message as a frame: the `Content-Length` header, a blank line, then the JSON.
pub fn encode_frame(msg: &Value) -> Vec<u8> {
    let body = msg.to_string();
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(body.as_bytes());
    out
}

/// Takes every complete frame off the front of `buf`, leaving a partial one in place for
/// the next read. A malformed frame is an error: the stream cannot be resynchronised, so
/// the caller ends the connection.
pub fn decode_frames(buf: &mut BytesMut) -> Result<Vec<Value>, FrameError> {
    let mut out = Vec::new();
    loop {
        let Some(end) = find(buf, b"\r\n\r\n") else {
            if buf.len() > MAX_HEADER {
                return Err(FrameError::HeaderTooLong);
            }
            return Ok(out);
        };
        if end > MAX_HEADER {
            return Err(FrameError::HeaderTooLong);
        }
        let header = String::from_utf8_lossy(&buf[..end]).into_owned();
        let mut length = None;
        for line in header.split("\r\n") {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("content-length") {
                let value = value.trim();
                let n: usize = value
                    .parse()
                    .map_err(|_| FrameError::BadLength(value.to_string()))?;
                if n > MAX_MESSAGE {
                    return Err(FrameError::BadLength(value.to_string()));
                }
                length = Some(n);
            }
        }
        let length = length.ok_or(FrameError::MissingLength)?;
        let start = end + 4;
        if buf.len() < start + length {
            buf.reserve(start + length - buf.len());
            return Ok(out);
        }
        buf.advance(start);
        let body = buf.split_to(length);
        let value =
            serde_json::from_slice(&body).map_err(|e| FrameError::BadJson(e.to_string()))?;
        out.push(value);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// The server answered with an error.
    Remote { code: Option<i64>, message: String },
    /// The connection is gone.
    Closed,
    /// The connection failed reading or writing; the transport's own error follows.
    Transport(String),
    /// No answer in time.
    Timeout,
}

impl RpcError {
    /// The server does not know the method: a protocol Axle has not verified, so the
    /// channel turns off.
    pub fn unsupported(&self) -> bool {
        match self {
            RpcError::Remote { code, message } => {
                let m = message.to_ascii_lowercase();
                *code == Some(METHOD_NOT_FOUND)
                    || m.contains("method not found")
                    || m.contains("unhandled method")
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
            RpcError::Closed => write!(f, "the Copilot server connection closed"),
            RpcError::Transport(why) => write!(f, "the Copilot server connection failed: {why}"),
            RpcError::Timeout => write!(f, "the Copilot server did not answer in time"),
        }
    }
}

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// One connection to a Copilot server. Dropping it closes the connection.
pub struct CopilotRpc {
    out: mpsc::UnboundedSender<Vec<u8>>,
    pending: Pending,
    next: AtomicU64,
    notes: broadcast::Sender<Value>,
    closed: watch::Receiver<bool>,
    failure: Arc<StdMutex<Option<String>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for CopilotRpc {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl CopilotRpc {
    /// Connects to `host:port` over TCP.
    pub async fn connect(address: &str) -> std::io::Result<Self> {
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(address))
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("no answer from the Copilot server at {address}"),
                )
            })??;
        let _ = stream.set_nodelay(true);
        Ok(Self::start(stream))
    }

    /// Speaks JSON-RPC over `stream`.
    pub fn start<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (mut read, mut write) = tokio::io::split(stream);
        let (out, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let (notes, _) = broadcast::channel(256);
        let (closed_tx, closed) = watch::channel(false);
        let closed_tx = Arc::new(closed_tx);
        let failure: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));

        let writer_closed = closed_tx.clone();
        let writer_failure = failure.clone();
        let writer = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if let Err(e) = write.write_all(&frame).await {
                    writer_failure
                        .lock()
                        .expect("failure lock")
                        .get_or_insert_with(|| e.to_string());
                    break;
                }
            }
            let _ = write.shutdown().await;
            let _ = writer_closed.send(true);
        });

        let reader_pending = pending.clone();
        let reader_notes = notes.clone();
        let reader_failure = failure.clone();
        let reader = tokio::spawn(async move {
            let mut buf = BytesMut::with_capacity(16 << 10);
            loop {
                match read.read_buf(&mut buf).await {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => {
                        reader_failure
                            .lock()
                            .expect("failure lock")
                            .get_or_insert_with(|| e.to_string());
                        break;
                    }
                }
                match decode_frames(&mut buf) {
                    Ok(frames) => {
                        for v in frames {
                            route(v, &reader_pending, &reader_notes);
                        }
                    }
                    Err(e) => {
                        reader_failure
                            .lock()
                            .expect("failure lock")
                            .get_or_insert_with(|| e.to_string());
                        break;
                    }
                }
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
            return Err(closed_error(&self.failure));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        let frame = encode_frame(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        }));
        if self.out.send(frame).is_err() {
            self.pending.lock().expect("pending lock").remove(&id);
            return Err(closed_error(&self.failure));
        }
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(closed_error(&self.failure)),
            Err(_) => {
                self.pending.lock().expect("pending lock").remove(&id);
                Err(RpcError::Timeout)
            }
        }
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
/// from the server (it has both `id` and `method`) is ignored.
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
                        .unwrap_or("the Copilot server refused the request")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_frame_waits_for_the_rest() {
        let frame = encode_frame(&json!({"id": 1, "result": {}}));
        let mut buf = BytesMut::from(&frame[..frame.len() - 3]);
        assert_eq!(decode_frames(&mut buf).unwrap(), Vec::<Value>::new());
        buf.extend_from_slice(&frame[frame.len() - 3..]);
        assert_eq!(
            decode_frames(&mut buf).unwrap(),
            vec![json!({"id": 1, "result": {}})]
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn other_headers_and_case_are_accepted() {
        let body = br#"{"a":1}"#;
        let mut buf = BytesMut::new();
        buf.extend_from_slice(
            format!(
                "content-type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        );
        buf.extend_from_slice(body);
        assert_eq!(decode_frames(&mut buf).unwrap(), vec![json!({"a": 1})]);
    }

    #[test]
    fn an_oversized_length_is_refused() {
        let mut buf = BytesMut::from(&b"Content-Length: 999999999999\r\n\r\n"[..]);
        assert!(matches!(
            decode_frames(&mut buf),
            Err(FrameError::BadLength(_))
        ));
    }

    #[test]
    fn unhandled_method_is_unsupported() {
        let e = RpcError::Remote {
            code: Some(-32603),
            message: "Unhandled method connect".into(),
        };
        assert!(e.unsupported());
        assert!(!RpcError::Timeout.unsupported());
    }
}
