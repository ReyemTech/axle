//! The GitHub Copilot CLI wake adapter against a fake Copilot server: a JSON-RPC 2.0
//! listener on loopback TCP with `Content-Length` framing, as `copilot --ui-server` opens.
//! Plus the frame codec, the launcher's version gate and the Claude Code hook's silence
//! inside Copilot.

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axle::bridge::adapters::CopilotAdapter;
use axle::bridge::copilot_rpc::{FrameError, decode_frames, encode_frame};
use axle::bridge::project::Env;
use axle::bridge::session_file::{self, ChannelRecord, WakeFile};
use axle::bridge::wake::{Delivery, Gate, PokeOutcome, Version, WakeAdapter};
use axle::domain::{SessionId, TurnState, WakeChannel};
use bytes::BytesMut;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const PID: u32 = 6161;
const NATIVE: &str = "copilot-session-1";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let mut bytes = [0u8; 6];
        getrandom::fill(&mut bytes).unwrap();
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("axl-cp-{suffix}"));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fake_copilot(dir: &Scratch, version: &str) -> PathBuf {
    common::fake_bin::fake_bin(
        &dir.0.join("bin"),
        "copilot",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'GitHub Copilot CLI {version}'; exit 0; fi\nexit 2\n"
        ),
    )
}

/// A fake Copilot server: every request it receives goes to `requests`; it answers each
/// one (`session.send` with a `messageId`), and sends whatever is pushed on the returned
/// sender as a notification to the newest connection. It accepts any number of
/// connections, as Copilot's does.
struct FakeServer {
    address: String,
    requests: mpsc::UnboundedReceiver<Value>,
    notify: mpsc::UnboundedSender<Value>,
}

async fn fake_server() -> FakeServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (req_tx, requests) = mpsc::unbounded_channel();
    let (notify, mut note_rx) = mpsc::unbounded_channel::<Value>();
    let newest: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>> = Arc::default();
    let notes_to = newest.clone();
    tokio::spawn(async move {
        while let Some(n) = note_rx.recv().await {
            if let Some(out) = notes_to.lock().unwrap().as_ref() {
                let _ = out.send(encode_frame(&n));
            }
        }
    });
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (mut read, mut write) = sock.into_split();
            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
            *newest.lock().unwrap() = Some(out_tx.clone());
            tokio::spawn(async move {
                while let Some(f) = out_rx.recv().await {
                    if write.write_all(&f).await.is_err() {
                        break;
                    }
                }
            });
            let req_tx = req_tx.clone();
            tokio::spawn(async move {
                let mut buf = BytesMut::new();
                loop {
                    match read.read_buf(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    for msg in decode_frames(&mut buf).unwrap() {
                        let id = msg["id"].clone();
                        let result = match msg["method"].as_str() {
                            Some("connect") => json!({"protocolVersion": 4}),
                            Some("session.send") => json!({"messageId": "m-1"}),
                            _ => json!({}),
                        };
                        let _ = req_tx.send(msg);
                        let _ = out_tx.send(encode_frame(
                            &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        ));
                    }
                }
            });
        }
    });
    FakeServer {
        address,
        requests,
        notify,
    }
}

fn event(session: &str, kind: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "session.event",
           "params": {"sessionId": session, "event": {"type": kind, "data": {}}}})
}

fn record(dir: &Scratch, session: SessionId, address: &str) {
    record_native(dir, session, address, NATIVE);
}

fn record_native(dir: &Scratch, session: SessionId, address: &str, native: &str) {
    session_file::write_wake(
        &session_file::wake_path(&dir.0, PID),
        &WakeFile {
            session_id: session,
            channels: vec![ChannelRecord::CopilotUi {
                address: address.into(),
                session_id: native.into(),
            }],
        },
    )
    .unwrap();
}

fn adapter(dir: &Scratch, bin: PathBuf, session: SessionId, env: &Env) -> CopilotAdapter {
    CopilotAdapter::new(bin, dir.0.clone(), PID, session, env)
}

async fn next(requests: &mut mpsc::UnboundedReceiver<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("a request in time")
        .expect("the server is up")
}

async fn turn_becomes(a: &CopilotAdapter, want: TurnState) {
    for _ in 0..100 {
        if a.turn_state().await == Some(want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the turn never became {want:?}");
}

/// Attaches an adapter to a fresh fake server and checks the handshake.
async fn attached(dir: &Scratch) -> (Arc<CopilotAdapter>, FakeServer) {
    let mut server = fake_server().await;
    let session = SessionId::new();
    record(dir, session, &server.address);
    let a = Arc::new(adapter(
        dir,
        fake_copilot(dir, "1.0.119"),
        session,
        &Env::from_pairs([("PATH", "/usr/bin")]),
    ));
    assert!(a.check().await, "{:?}", a.reason());
    let connect = next(&mut server.requests).await;
    assert_eq!(connect["method"], "connect");
    assert_eq!(connect["jsonrpc"], "2.0");
    assert_eq!(
        connect["params"],
        json!({"token": null, "supportedTaskKinds": []})
    );
    let resume = next(&mut server.requests).await;
    assert_eq!(resume["method"], "session.resume");
    assert_eq!(resume["params"]["sessionId"], NATIVE);
    (a, server)
}

#[test]
fn copilot_frame_round_trip() {
    let a = json!({"jsonrpc": "2.0", "id": 1, "method": "connect", "params": {"token": null}});
    let b = json!({"jsonrpc": "2.0", "method": "session.event", "params": {"text": "héllo ✓"}});
    let mut buf = BytesMut::new();
    let fa = encode_frame(&a);
    assert!(fa.starts_with(format!("Content-Length: {}\r\n\r\n", a.to_string().len()).as_bytes()));
    buf.extend_from_slice(&fa);
    let fb = encode_frame(&b);
    // The second frame arrives in two reads.
    buf.extend_from_slice(&fb[..7]);
    assert_eq!(decode_frames(&mut buf).unwrap(), vec![a]);
    buf.extend_from_slice(&fb[7..]);
    assert_eq!(decode_frames(&mut buf).unwrap(), vec![b]);
    assert!(buf.is_empty());
}

#[test]
fn copilot_frame_without_length_errors() {
    let mut buf = BytesMut::from(&b"Content-Type: application/json\r\n\r\n{}"[..]);
    assert_eq!(decode_frames(&mut buf), Err(FrameError::MissingLength));
    let mut buf = BytesMut::from(&b"Content-Length: lots\r\n\r\n{}"[..]);
    assert!(matches!(
        decode_frames(&mut buf),
        Err(FrameError::BadLength(_))
    ));
    let mut buf = BytesMut::from(&b"Content-Length: 3\r\n\r\nnop"[..]);
    assert!(matches!(
        decode_frames(&mut buf),
        Err(FrameError::BadJson(_))
    ));
    // A header that never ends is refused rather than buffered without bound.
    let mut buf = BytesMut::from(vec![b'x'; 16 << 10].as_slice());
    assert_eq!(decode_frames(&mut buf), Err(FrameError::HeaderTooLong));
}

#[tokio::test]
async fn copilot_resume_then_enqueue() {
    let dir = Scratch::new();
    let (a, mut server) = attached(&dir).await;
    // Until the store accepts `copilot-ui` (axl-280c2329) the heartbeat says none.
    assert_eq!(a.channel(), WakeChannel::None);
    // No event yet: the turn is not known, and the hooks' report stands.
    assert_eq!(a.turn_state().await, None);
    let out = a.deliver(&Delivery::new("mail for you", None, false)).await;
    assert_eq!(out, PokeOutcome::Sent);
    let send = next(&mut server.requests).await;
    assert_eq!(send["method"], "session.send");
    assert_eq!(
        send["params"],
        json!({"sessionId": NATIVE, "prompt": "mail for you", "mode": "enqueue"})
    );
    // A steer-allowed wake on an idle session starts a turn the same way.
    server.notify.send(event(NATIVE, "session.idle")).unwrap();
    turn_becomes(&a, TurnState::Idle).await;
    let out = a.deliver(&Delivery::new("human", None, true)).await;
    assert_eq!(out, PokeOutcome::Sent);
    assert_eq!(
        next(&mut server.requests).await["params"]["mode"],
        "enqueue"
    );
}

#[tokio::test]
async fn copilot_steer_immediate() {
    let dir = Scratch::new();
    let (a, mut server) = attached(&dir).await;
    server
        .notify
        .send(event(NATIVE, "assistant.turn_start"))
        .unwrap();
    turn_becomes(&a, TurnState::Busy).await;
    let out = a
        .deliver(&Delivery::new("from the owner", None, true))
        .await;
    assert_eq!(out, PokeOutcome::Sent);
    let send = next(&mut server.requests).await;
    assert_eq!(send["method"], "session.send");
    assert_eq!(send["params"]["mode"], "immediate");
    assert_eq!(send["params"]["prompt"], "from the owner");
}

#[tokio::test]
async fn copilot_busy_from_session_events() {
    let dir = Scratch::new();
    let (a, mut server) = attached(&dir).await;
    server.notify.send(event(NATIVE, "user.message")).unwrap();
    turn_becomes(&a, TurnState::Busy).await;
    // Another session's events do not move ours.
    server
        .notify
        .send(event("someone-else", "session.idle"))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(a.turn_state().await, Some(TurnState::Busy));

    // Peer mail never steers: it waits for the turn to end, then starts one.
    let waiting = {
        let a = a.clone();
        tokio::spawn(async move { a.deliver(&Delivery::new("peer", None, false)).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !waiting.is_finished(),
        "a peer wake went in during the turn"
    );
    assert!(server.requests.try_recv().is_err(), "sent during the turn");
    server.notify.send(event(NATIVE, "session.idle")).unwrap();
    let out = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out, PokeOutcome::Sent);
    let send = next(&mut server.requests).await;
    assert_eq!(send["params"]["mode"], "enqueue");
    assert_eq!(a.turn_state().await, Some(TurnState::Idle));
}

#[tokio::test]
async fn copilot_below_1_0_100_starts_plain() {
    use axle::cli::copilot::{launch_plan, refusal};
    let args = vec!["--model".to_string(), "x".to_string()];

    let old = Gate::check(Some(Version(1, 0, 99)), Version(1, 0, 100));
    let plan = launch_plan(&old, &args, 4321);
    assert_eq!(plan.args, args, "plain copilot with the user's arguments");
    assert_eq!(plan.server, None, "no server is exported");
    assert!(plan.notice.contains("1.0.99"), "{}", plan.notice);

    let unknown = Gate::check(None, Version(1, 0, 100));
    assert_eq!(launch_plan(&unknown, &args, 4321).server, None);

    let new = Gate::check(Some(Version(1, 0, 119)), Version(1, 0, 100));
    let plan = launch_plan(&new, &args, 4321);
    assert_eq!(plan.args, ["--ui-server", "--port", "4321", "--model", "x"]);
    assert_eq!(plan.server.as_deref(), Some("127.0.0.1:4321"));
    assert!(plan.notice.contains("without authentication"));

    assert!(refusal(&["--port".into(), "1".into()]).is_some());
    assert!(refusal(&["--ui-server".into()]).is_some());
    assert!(refusal(&["--".into(), "--port".into()]).is_none());
    assert!(refusal(&args).is_none());

    // The adapter fails closed on the same gate, even with a server recorded.
    let dir = Scratch::new();
    let mut server = fake_server().await;
    let session = SessionId::new();
    record(&dir, session, &server.address);
    let a = adapter(
        &dir,
        fake_copilot(&dir, "1.0.99"),
        session,
        &Env::from_pairs([("A", "b")]),
    );
    assert!(!a.check().await);
    assert!(
        a.reason().unwrap().contains("below the minimum"),
        "{:?}",
        a.reason()
    );
    assert!(server.requests.try_recv().is_err(), "connected anyway");
}

#[tokio::test]
async fn copilot_needs_a_loopback_server() {
    let dir = Scratch::new();
    let session = SessionId::new();
    let bin = fake_copilot(&dir, "1.0.119");
    // Nothing recorded and nothing in the environment.
    let a = adapter(&dir, bin.clone(), session, &Env::from_pairs([("A", "b")]));
    assert!(!a.check().await);
    assert!(a.reason().unwrap().contains("axl copilot"));
    // A record for another bridge session is not ours.
    record(&dir, SessionId::new(), "127.0.0.1:9");
    assert!(!a.check().await);
    // A non-loopback address is refused before any connection.
    record(&dir, session, "10.1.2.3:4321");
    assert!(!a.check().await);
    assert!(a.reason().unwrap().contains("loopback"));
}

#[tokio::test]
async fn copilot_server_from_the_environment() {
    let dir = Scratch::new();
    let mut server = fake_server().await;
    let env = Env::from_pairs([
        ("AXL_COPILOT_SERVER", server.address.as_str()),
        ("COPILOT_AGENT_SESSION_ID", "env-session"),
    ]);
    let a = adapter(&dir, fake_copilot(&dir, "1.0.119"), SessionId::new(), &env);
    assert!(a.check().await, "{:?}", a.reason());
    next(&mut server.requests).await;
    let resume = next(&mut server.requests).await;
    assert_eq!(resume["params"]["sessionId"], "env-session");
}

#[tokio::test]
async fn claude_hook_silent_inside_copilot() {
    use axle::hook::{Event, Harness, run};
    let dir = Scratch::new();
    let inside = |k: &str| (k == "COPILOT_AGENT_SESSION_ID").then(|| "s-1".to_string());
    for event in [Event::SessionStart, Event::PostToolUse, Event::Stop] {
        let out = run(event, Harness::ClaudeCode, "{}", Some(&dir.0), &inside).await;
        assert_eq!(out, axle::hook::Output::default(), "{event:?}");
    }
    // Outside Copilot the same hook prints the rules at SessionStart.
    let outside = |_: &str| None;
    let out = run(
        Event::SessionStart,
        Harness::ClaudeCode,
        "{}",
        Some(&dir.0),
        &outside,
    )
    .await;
    assert!(out.stdout.is_some());
    // Copilot's own hook speaks Copilot's shape there.
    let out = run(
        Event::SessionStart,
        Harness::Copilot,
        r#"{"sessionId":"s-1","cwd":"/tmp","source":"startup"}"#,
        Some(&dir.0),
        &inside,
    )
    .await;
    let v: Value = serde_json::from_str(out.stdout.as_deref().unwrap()).unwrap();
    assert!(v["additionalContext"].as_str().unwrap().contains("axle"));
    assert!(v.get("hookSpecificOutput").is_none());
}

/// A fake `/v1` that answers every request 200 and keeps each heartbeat body.
async fn fake_v1(beats: Arc<std::sync::Mutex<Vec<Value>>>) -> String {
    use axum::routing::post;
    let app = axum::Router::new()
        .route("/v1/register", post(|| async { "{}" }))
        .route(
            "/v1/heartbeat",
            post(move |body: axum::Json<Value>| async move {
                beats.lock().unwrap().push(body.0);
                "{}"
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

/// `axl bridge --harness copilot` as Copilot starts it from `axl copilot`.
fn spawn_copilot_bridge(
    home: &Scratch,
    server: &str,
    copilot: &str,
    bin: &Path,
) -> tokio::process::Child {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_axl"))
        .args(["bridge", "--harness", "copilot"])
        .current_dir(&home.0)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home.0)
        .env("AXL_SERVER_URL", server)
        .env("AXL_TOKEN", "tok-cp")
        .env("AXL_PROJECT", "github.com/reyemtech/copilot-turns")
        .env("AXL_HEARTBEAT_MS", "50")
        .env("AXL_COPILOT_BIN", bin)
        .env("AXL_COPILOT_SERVER", copilot)
        .env("COPILOT_AGENT_SESSION_ID", NATIVE)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// Until the store accepts `copilot-ui`, an attached Copilot session still reports its turn
/// from `session.event` on the heartbeat, with no wake channel; a gated-off one reports
/// nothing from the adapter.
#[tokio::test]
async fn copilot_turn_reaches_the_heartbeat_without_a_channel() {
    let beats: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
    let v1 = fake_v1(beats.clone()).await;
    let home = Scratch::new();
    let mut copilot = fake_server().await;
    let bin = fake_copilot(&home, "1.0.119");
    let _bridge = spawn_copilot_bridge(&home, &v1, &copilot.address, &bin);
    assert_eq!(next(&mut copilot.requests).await["method"], "connect");
    assert_eq!(
        next(&mut copilot.requests).await["method"],
        "session.resume"
    );
    copilot
        .notify
        .send(event(NATIVE, "assistant.turn_start"))
        .unwrap();
    let mut busy = None;
    for _ in 0..200 {
        busy = beats
            .lock()
            .unwrap()
            .iter()
            .find(|b| b["turn_state"] == "busy")
            .cloned();
        if busy.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let busy = busy.unwrap_or_else(|| panic!("{:?}", beats.lock().unwrap()));
    assert!(busy.get("wake_channel").is_none(), "{busy}");

    // Gated off (below 1.0.100): never attaches, so no turn from the adapter.
    let beats: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
    let v1 = fake_v1(beats.clone()).await;
    let home = Scratch::new();
    let mut copilot = fake_server().await;
    let bin = fake_copilot(&home, "1.0.99");
    let _bridge = spawn_copilot_bridge(&home, &v1, &copilot.address, &bin);
    for _ in 0..200 {
        if beats.lock().unwrap().len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let seen = beats.lock().unwrap().clone();
    assert!(seen.len() >= 5, "{seen:?}");
    assert!(
        seen.iter()
            .all(|b| b.get("turn_state").is_none() && b.get("wake_channel").is_none()),
        "{seen:?}"
    );
    assert!(copilot.requests.try_recv().is_err(), "connected anyway");
}

/// `/new` or `/resume` records another Copilot session while the connection stays open:
/// the round ends, the old session's busy turn stops showing, and the next `check`
/// attaches to the new session, whose events are then followed.
#[tokio::test]
async fn copilot_reattaches_when_the_recorded_session_changes() {
    let dir = Scratch::new();
    let mut server = fake_server().await;
    let session = SessionId::new();
    record(&dir, session, &server.address);
    let a = Arc::new(adapter(
        &dir,
        fake_copilot(&dir, "1.0.119"),
        session,
        &Env::from_pairs([("A", "b")]),
    ));
    assert!(a.check().await, "{:?}", a.reason());
    next(&mut server.requests).await;
    next(&mut server.requests).await;
    server
        .notify
        .send(event(NATIVE, "assistant.turn_start"))
        .unwrap();
    turn_becomes(&a, TurnState::Busy).await;

    // The round is watching; the hook records the new session.
    let closed = {
        let a = a.clone();
        tokio::spawn(async move { a.closed().await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!closed.is_finished(), "closed with nothing changed");
    record_native(&dir, session, &server.address, "copilot-session-2");
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .expect("the round ends on a new target")
        .unwrap();
    assert_eq!(a.turn_state().await, None, "the old busy turn still shows");

    // The next check attaches to the new session.
    assert!(a.check().await, "{:?}", a.reason());
    assert_eq!(next(&mut server.requests).await["method"], "connect");
    let resume = next(&mut server.requests).await;
    assert_eq!(resume["params"]["sessionId"], "copilot-session-2");
    // The old session's events no longer count; the new one's do.
    server
        .notify
        .send(event(NATIVE, "assistant.turn_start"))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        a.turn_state().await,
        None,
        "an old-session event moved the turn"
    );
    server
        .notify
        .send(event("copilot-session-2", "session.idle"))
        .unwrap();
    turn_becomes(&a, TurnState::Idle).await;
    let out = a.deliver(&Delivery::new("hi", None, false)).await;
    assert_eq!(out, PokeOutcome::Sent);
    let send = next(&mut server.requests).await;
    assert_eq!(send["params"]["sessionId"], "copilot-session-2");
}
