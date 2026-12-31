//! The Codex app-server wake adapter against a stub app-server: a small WebSocket JSON-RPC
//! server on a Unix socket, reached through a fake `codex` whose `app-server proxy` relays
//! its stdio to that socket (as the real one relays to the daemon's control socket).

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axle::bridge::adapters::CodexAdapter;
use axle::bridge::project::Env;
use axle::bridge::session_file::{self, ChannelRecord, CodexVia, WakeFile};
use axle::bridge::wake::{Delivery, PokeOutcome, WakeAdapter, WakeValidity};
use axle::domain::{SessionId, TurnState, WakeChannel};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

struct TestValidity(AtomicBool);

#[async_trait::async_trait]
impl WakeValidity for TestValidity {
    async fn is_valid(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    async fn cancelled(&self) {
        std::future::pending().await
    }

    fn autonomy(&self) -> bool {
        true
    }
}

const PID: u32 = 5151;
const THREAD: &str = "019a-thread-1";

/// A short temp directory: Unix socket paths are limited to about 104 bytes.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let mut bytes = [0u8; 6];
        getrandom::fill(&mut bytes).unwrap();
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = PathBuf::from("/tmp").join(format!("axlc-{suffix}"));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        Self(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("a.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Relays stdin to the socket and the socket to stdout, like `codex app-server proxy`.
const RELAY: &str = r#"
import os, socket, sys, threading
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sys.argv[1])
def up():
    while True:
        b = os.read(0, 65536)
        if not b:
            try: s.shutdown(socket.SHUT_WR)
            except OSError: pass
            return
        s.sendall(b)
threading.Thread(target=up, daemon=True).start()
while True:
    b = s.recv(65536)
    if not b:
        break
    os.write(1, b)
"#;

/// How the fake `codex` answers.
struct Fake<'a> {
    version: &'a str,
    daemon: bool,
}

/// Writes the fake `codex` (and the daemon's settings, remote control on) and returns it.
fn fake_codex(dir: &Scratch, fake: Fake<'_>) -> PathBuf {
    std::fs::write(dir.0.join("relay.py"), RELAY).unwrap();
    let daemon = if fake.daemon {
        r#"echo '{"status":"running","appServerVersion":"0.172.0"}'; exit 0"#
    } else {
        "echo 'no daemon' >&2; exit 1"
    };
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo 'codex-cli {v}'; exit 0; fi\n\
         if [ \"$1 $2 $3\" = \"app-server daemon version\" ]; then {daemon}; fi\n\
         if [ \"$1 $2\" = \"app-server proxy\" ]; then exec python3 -I '{relay}' '{sock}'; fi\n\
         exit 2\n",
        v = fake.version,
        relay = dir.0.join("relay.py").display(),
        sock = dir.socket().display(),
    );
    let bin = common::fake_bin::fake_bin(&dir.0.join("bin"), "codex", &script);
    let settings = dir.0.join(".codex").join("app-server-daemon");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(
        settings.join("settings.json"),
        r#"{"remoteControlEnabled": true}"#,
    )
    .unwrap();
    bin
}

fn record(dir: &Scratch, session: SessionId, host: Option<&str>) {
    session_file::write_wake(
        &session_file::session_wake_path(&dir.0, PID, session),
        &WakeFile {
            session_id: session,
            channels: vec![ChannelRecord::CodexAppServer {
                thread_id: THREAD.into(),
                via: CodexVia::Proxy {},
                host: host.map(str::to_string),
            }],
        },
    )
    .unwrap();
}

fn adapter(dir: &Scratch, bin: PathBuf, session: SessionId) -> CodexAdapter {
    let home = dir.0.to_str().unwrap().to_string();
    CodexAdapter::new(
        bin,
        dir.0.clone(),
        PID,
        session,
        &Env::from_pairs([("HOME", home)]),
    )
}

/// A JSON fixture under `tests/fixtures/codex/` (written from the app-server's generated
/// schema; the values are invented).
fn fixture(name: &str) -> Value {
    let path = Path::new("tests/fixtures/codex").join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The stub app-server: records every frame it gets, answers the methods Axle uses, and
/// sends the notifications a test pushes.
struct Stub {
    frames: Arc<Mutex<Vec<Value>>>,
    push: mpsc::UnboundedSender<Value>,
}

#[derive(Clone, Copy, Default)]
struct Behaviour {
    /// Answer `thread/resume` with "method not found".
    resume_unknown: bool,
    /// The running turn ends just as a steer arrives: `turn/completed`, then a refusal.
    steer_stale: bool,
    /// Answer `turn/start` with "method not found".
    start_unknown: bool,
    /// Answer `thread/resume` with an error the app-server knows the method for.
    resume_error: bool,
    /// Pad the `thread/resume` answer with this many bytes, as a long thread's would be
    /// (an older Codex that ignores `excludeTurns`).
    resume_pad: usize,
    /// The thread has a turn running when it is resumed.
    resume_running: bool,
    /// Answer `account/rateLimits/read` with `tests/fixtures/codex/rate_limits_read.json`
    /// (otherwise it is "method not found", as on an app-server without it).
    rate_limits: bool,
    /// Answer `model/list` (otherwise "method not found"), in two pages.
    models: bool,
    /// The model `thread/resume` reports (default `gpt-own`).
    resume_model: Option<&'static str>,
}

/// A `thread/resume` answer of a little over `pad` bytes, built in one buffer (no second
/// copy through a `Value`).
fn padded_resume(id: &Value, pad: usize) -> String {
    let head = format!(
        r#"{{"id":{id},"result":{{"thread":{{"id":"{THREAD}","turns":[{{"id":"t-0","status":"completed","pad":""#
    );
    let tail = r#""}]}}}"#;
    let mut text = String::with_capacity(head.len() + pad + tail.len());
    text.push_str(&head);
    text.extend(std::iter::repeat_n('x', pad));
    text.push_str(tail);
    text
}

impl Stub {
    fn start(socket: &Path, behaviour: Behaviour) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let (push, mut pushed) = mpsc::unbounded_channel::<Value>();
        let seen = frames.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut turn: Option<String> = None;
            let mut turns = 0;
            loop {
                tokio::select! {
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(text))) = msg else { return };
                        let v: Value = serde_json::from_str(&text).unwrap();
                        seen.lock().unwrap().push(v.clone());
                        let Some(id) = v.get("id").cloned() else { continue };
                        let method = v["method"].as_str().unwrap_or_default();
                        if method == "thread/resume" && behaviour.resume_pad > 0 {
                            let big = padded_resume(&id, behaviour.resume_pad);
                            if ws.send(Message::text(big)).await.is_err() {
                                return;
                            }
                            continue;
                        }
                        let answer = match method {
                            "model/list" if behaviour.models
                                && v["params"]["cursor"] == "page-2" => json!({"id": id, "result": {
                                "data": [{"id": "gpt-5.6-luna", "model": "gpt-5.6-luna",
                                          "displayName": "Luna", "isDefault": false,
                                          "hidden": false}],
                                "nextCursor": null,
                            }}),
                            "model/list" if behaviour.models => json!({"id": id, "result": {
                                "data": [
                                    {"id": "gpt-6.3-astra", "model": "gpt-6.3-astra",
                                     "displayName": "GPT-6.3 Astra", "isDefault": true,
                                     "hidden": false},
                                    {"id": "gpt-hidden", "model": "gpt-hidden",
                                     "displayName": "Hidden", "isDefault": false, "hidden": true},
                                    {"id": "gpt-6.2-sol", "model": "gpt-6.2-sol",
                                     "displayName": "GPT-6.2 Sol", "isDefault": false,
                                     "hidden": false},
                                ],
                                "nextCursor": "page-2",
                            }}),
                            "account/rateLimits/read" if behaviour.rate_limits => {
                                json!({"id": id, "result": fixture("rate_limits_read.json")})
                            }
                            "initialize" => json!({"id": id, "result": {"userAgent": "stub"}}),
                            "thread/resume" if behaviour.resume_unknown => json!({
                                "id": id, "error": {"code": -32601, "message": "method not found"}
                            }),
                            "thread/resume" if behaviour.resume_error => json!({
                                "id": id, "error": {"code": -32000, "message": "thread busy"}
                            }),
                            "thread/resume" => {
                                // Codex honours `excludeTurns` and answers the page asked for.
                                assert_eq!(v["params"]["excludeTurns"], true, "{v}");
                                assert_eq!(v["params"]["initialTurnsPage"]["limit"], 1, "{v}");
                                let data = if behaviour.resume_running {
                                    turn = Some("t-run".into());
                                    json!([{"id": "t-run", "status": "inProgress", "items": []}])
                                } else {
                                    json!([])
                                };
                                json!({"id": id, "result": {
                                    "thread": {"id": THREAD, "turns": []},
                                    "model": behaviour.resume_model.unwrap_or("gpt-own"),
                                    "initialTurnsPage": {"data": data, "nextCursor": null},
                                }})
                            }
                            "turn/start" if behaviour.start_unknown => json!({
                                "id": id, "error": {"code": -32601, "message": "method not found"}
                            }),
                            "turn/start" => {
                                turns += 1;
                                let t = format!("turn-{turns}");
                                turn = Some(t.clone());
                                json!({"id": id, "result": {"turn": {"id": t, "status": "inProgress"}}})
                            }
                            "turn/steer" if behaviour.steer_stale => {
                                if let Some(t) = turn.take() {
                                    let done = json!({"method": "turn/completed", "params": {
                                        "threadId": THREAD, "turn": {"id": t, "status": "completed"}}});
                                    if ws.send(Message::text(done.to_string())).await.is_err() {
                                        return;
                                    }
                                }
                                json!({"id": id, "error": {"code": -32600, "message": "expected turn mismatch"}})
                            }
                            "turn/steer" => {
                                let expected = v["params"]["expectedTurnId"].as_str();
                                if expected.is_some() && expected == turn.as_deref() {
                                    json!({"id": id, "result": {"turnId": expected}})
                                } else {
                                    json!({"id": id, "error": {"code": -32600, "message": "expected turn mismatch"}})
                                }
                            }
                            _ => json!({"id": id, "error": {"code": -32601, "message": "method not found"}}),
                        };
                        if ws.send(Message::text(answer.to_string())).await.is_err() {
                            return;
                        }
                    }
                    note = pushed.recv() => {
                        let Some(note) = note else { return };
                        if note["method"] == "turn/started" {
                            turn = note["params"]["turn"]["id"].as_str().map(str::to_string);
                        }
                        if ws.send(Message::text(note.to_string())).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Self { frames, push }
    }

    fn frames(&self) -> Vec<Value> {
        self.frames.lock().unwrap().clone()
    }

    fn methods(&self) -> Vec<String> {
        self.frames()
            .iter()
            .map(|f| f["method"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// The last frame for `method`.
    fn last(&self, method: &str) -> Option<Value> {
        self.frames()
            .into_iter()
            .rev()
            .find(|f| f["method"] == method)
    }

    fn turn(&self, method: &str, id: &str) {
        self.push
            .send(json!({"method": method, "params": {"threadId": THREAD, "turn": {"id": id, "status": "completed"}}}))
            .unwrap();
    }
}

async fn wait_turn(a: &CodexAdapter, want: TurnState) {
    for _ in 0..200 {
        if a.turn_state().await == Some(want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the adapter never saw the turn {want}");
}

/// A connected adapter and its stub.
async fn connected() -> (Scratch, Stub, CodexAdapter) {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(&dir.socket(), Behaviour::default());
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(a.check().await, "check: {:?}", a.reason());
    (dir, stub, a)
}

#[tokio::test]
async fn codex_handshake_sends_experimental_api_then_resumes() {
    let (_dir, stub, a) = connected().await;
    assert_eq!(a.channel(), WakeChannel::CodexAppServer);
    assert_eq!(
        stub.methods(),
        ["initialize", "initialized", "thread/resume"]
    );
    let frames = stub.frames();
    assert_eq!(frames[0]["params"]["capabilities"]["experimentalApi"], true);
    assert_eq!(frames[0]["params"]["clientInfo"]["name"], "axle");
    assert!(frames[0].get("jsonrpc").is_none(), "no jsonrpc field");
    assert!(
        frames[1].get("id").is_none(),
        "initialized is a notification"
    );
    assert_eq!(
        frames[2]["params"],
        json!({
            "threadId": THREAD,
            "excludeTurns": true,
            "initialTurnsPage": {"limit": 1, "sortDirection": "desc", "itemsView": "notLoaded"},
        })
    );
    assert_eq!(a.turn_state().await, Some(TurnState::Idle));
    // A second check reuses the connection.
    assert!(a.check().await);
    assert_eq!(stub.methods().len(), 3);
}

#[tokio::test]
async fn codex_idle_session_gets_turn_start() {
    let (_dir, stub, a) = connected().await;
    let d = Delivery::new("[axl wake] hello", None, false);
    assert_eq!(a.deliver(&d).await, PokeOutcome::Sent);
    let start = stub.last("turn/start").unwrap();
    assert_eq!(
        start["params"],
        json!({
            "threadId": THREAD,
            "input": [{"type": "text", "text": "[axl wake] hello"}],
            "clientUserMessageId": d.id,
        })
    );
    assert!(stub.last("turn/steer").is_none());
}

#[tokio::test]
async fn codex_steer_uses_expected_turn_when_allowed() {
    let (_dir, stub, a) = connected().await;
    stub.turn("turn/started", "t-9");
    wait_turn(&a, TurnState::Busy).await;
    let d = Delivery::new("from the human", None, true);
    assert_eq!(a.deliver(&d).await, PokeOutcome::Sent);
    let steer = stub.last("turn/steer").unwrap();
    assert_eq!(steer["params"]["expectedTurnId"], "t-9");
    assert_eq!(steer["params"]["threadId"], THREAD);
    assert_eq!(steer["params"]["clientUserMessageId"], d.id);
    assert!(stub.last("turn/start").is_none(), "a steer starts no turn");
}

#[tokio::test]
async fn codex_peer_mail_waits_for_turn_completed() {
    let (_dir, stub, a) = connected().await;
    let a = Arc::new(a);
    stub.turn("turn/started", "t-1");
    wait_turn(&a, TurnState::Busy).await;
    let d = Delivery::new("from a peer", None, false);
    let delivering = {
        let (a, d) = (a.clone(), d.clone());
        tokio::spawn(async move { a.deliver(&d).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!delivering.is_finished(), "held while the turn runs");
    assert!(stub.last("turn/steer").is_none() && stub.last("turn/start").is_none());
    stub.turn("turn/completed", "t-1");
    assert_eq!(delivering.await.unwrap(), PokeOutcome::Sent);
    assert!(stub.last("turn/steer").is_none(), "peer mail never steers");
    let start = stub.last("turn/start").unwrap();
    assert_eq!(start["params"]["clientUserMessageId"], d.id);
}

#[tokio::test]
async fn codex_turn_state_from_notifications() {
    let (_dir, stub, a) = connected().await;
    stub.turn("turn/started", "t-2");
    wait_turn(&a, TurnState::Busy).await;
    // A completion for another turn changes nothing.
    stub.turn("turn/completed", "t-other");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(a.turn_state().await, Some(TurnState::Busy));
    stub.turn("turn/completed", "t-2");
    wait_turn(&a, TurnState::Idle).await;
}

#[tokio::test]
async fn codex_stale_turn_falls_back_to_start_once() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(
        &dir.socket(),
        Behaviour {
            steer_stale: true,
            ..Behaviour::default()
        },
    );
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(a.check().await, "{:?}", a.reason());
    stub.turn("turn/started", "t-3");
    wait_turn(&a, TurnState::Busy).await;
    let d = Delivery::new("human", None, true);
    assert_eq!(a.deliver(&d).await, PokeOutcome::Sent);
    let methods = stub.methods();
    assert_eq!(methods.iter().filter(|m| *m == "turn/steer").count(), 1);
    assert_eq!(
        methods.iter().filter(|m| *m == "turn/start").count(),
        1,
        "started once after the refused steer"
    );
}

#[tokio::test]
async fn codex_unsupported_version_means_none() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.140.0",
            daemon: true,
        },
    );
    let listener = UnixListener::bind(dir.socket()).unwrap();
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(!a.check().await);
    assert!(
        a.reason().unwrap().contains("below the minimum 0.147.0"),
        "{:?}",
        a.reason()
    );
    assert_eq!(a.turn_state().await, None);
    assert!(matches!(a.poke("x").await, PokeOutcome::Failed(_)));
    let connected = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
    assert!(connected.is_err(), "nothing connects to the app-server");
}

#[tokio::test]
async fn codex_daemon_missing_means_none() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: false,
        },
    );
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(!a.check().await);
    assert!(a.reason().unwrap().contains("daemon"), "{:?}", a.reason());
}

#[tokio::test]
async fn codex_remote_control_off_means_none() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    std::fs::write(
        dir.0.join(".codex/app-server-daemon/settings.json"),
        r#"{"remoteControlEnabled": false}"#,
    )
    .unwrap();
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(!a.check().await);
    assert!(a.reason().unwrap().contains("remote control off"));
}

#[tokio::test]
async fn codex_method_not_found_closes_channel() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(
        &dir.socket(),
        Behaviour {
            resume_unknown: true,
            ..Behaviour::default()
        },
    );
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(!a.check().await);
    assert!(
        a.reason()
            .unwrap()
            .contains("does not support thread/resume")
    );
    let seen = stub.frames().len();
    // Off for the rest of the session: no second attempt.
    assert!(!a.check().await);
    assert_eq!(stub.frames().len(), seen);
}

#[tokio::test]
async fn codex_refuses_under_conductor_record() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let session = SessionId::new();
    record(&dir, session, Some("conductor"));
    let a = adapter(&dir, bin, session);
    assert!(!a.check().await);
    assert!(a.reason().unwrap().contains("Conductor owns this thread"));
}

#[tokio::test]
async fn codex_without_a_recorded_thread_means_none() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    // A record for another session (another bridge under the same daemon) is not ours.
    record(&dir, SessionId::new(), None);
    let a = adapter(&dir, bin, SessionId::new());
    assert!(!a.check().await);
    assert!(a.reason().unwrap().contains("no Codex thread recorded"));
}

#[tokio::test]
async fn codex_closed_resolves_when_the_app_server_goes() {
    let (dir, stub, a) = connected().await;
    drop(stub);
    // Dropping the push side ends the stub's loop, which closes the socket.
    let _ = std::fs::remove_file(dir.socket());
    tokio::time::timeout(Duration::from_secs(5), a.closed())
        .await
        .expect("closed() resolves");
    assert_eq!(a.turn_state().await, None);
}

#[tokio::test]
async fn codex_method_not_found_on_turn_start_turns_the_channel_off() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(
        &dir.socket(),
        Behaviour {
            start_unknown: true,
            ..Behaviour::default()
        },
    );
    let session = SessionId::new();
    record(&dir, session, None);
    let a = Arc::new(adapter(&dir, bin, session));
    assert!(a.check().await, "{:?}", a.reason());
    // The active round waits on `closed()`.
    let round = {
        let a = a.clone();
        tokio::spawn(async move { a.closed().await })
    };
    let first = a.deliver(&Delivery::new("one", None, false)).await;
    assert!(matches!(first, PokeOutcome::Failed(_)), "{first:?}");
    tokio::time::timeout(Duration::from_secs(5), round)
        .await
        .expect("the active wake round ends")
        .unwrap();
    assert!(a.reason().unwrap().contains("does not support turn/start"));
    assert_eq!(
        a.turn_state().await,
        None,
        "the heartbeat reports no channel"
    );
    // No second call: deliveries and checks stop at the adapter.
    let second = a.deliver(&Delivery::new("two", None, false)).await;
    assert!(matches!(second, PokeOutcome::Failed(_)));
    assert!(!a.check().await);
    let starts = stub.methods().iter().filter(|m| *m == "turn/start").count();
    assert_eq!(starts, 1);
}

#[tokio::test]
async fn codex_ambiguous_binding_means_none() {
    use axle::bridge::codex_binding::{AMBIGUOUS, mark_bridge};
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let (s1, s2) = (SessionId::new(), SessionId::new());
    mark_bridge(&dir.0, PID, s1).unwrap();
    mark_bridge(&dir.0, PID, s2).unwrap();
    // Two live bridges under one daemon and no binding for this session: never a guess.
    let a = adapter(&dir, bin, s1);
    assert!(!a.check().await);
    assert_eq!(a.reason().as_deref(), Some(AMBIGUOUS));
}

#[tokio::test]
async fn codex_checks_the_binding_before_every_turn() {
    use axle::bridge::codex_binding::mark_bridge;
    let (dir, stub, a) = connected().await;
    // Another live session under the same daemon now holds a record for this thread.
    let other = SessionId::new();
    mark_bridge(&dir.0, PID, other).unwrap();
    record(&dir, other, None);
    let out = a.deliver(&Delivery::new("x", None, true)).await;
    assert!(
        matches!(&out, PokeOutcome::Refused(why) if why.contains("ambiguous thread binding")),
        "{out:?}"
    );
    assert!(stub.last("turn/start").is_none() && stub.last("turn/steer").is_none());
    assert!(!a.check().await);
}

#[tokio::test]
async fn codex_closed_resolves_for_a_connection_that_dropped_before_polling() {
    let (_dir, stub, a) = connected().await;
    drop(stub);
    // The connection is gone before anyone waits on `closed()`.
    for _ in 0..200 {
        if a.turn_state().await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        a.turn_state().await,
        None,
        "no exact turn state for the heartbeat"
    );
    tokio::time::timeout(Duration::from_secs(2), a.closed())
        .await
        .expect("closed() resolves at once, so the round ends");
    // The next round finds no app-server: the heartbeat carries no channel.
    assert!(!a.check().await);
}

/// A turn running at resume time is read from `initialTurnsPage`.
#[tokio::test]
async fn codex_running_turn_is_read_from_the_initial_page() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(
        &dir.socket(),
        Behaviour {
            resume_running: true,
            ..Behaviour::default()
        },
    );
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(a.check().await, "check: {:?}", a.reason());
    assert_eq!(a.turn_state().await, Some(TurnState::Busy));
    let d = Delivery::new("from the human", None, true);
    assert_eq!(a.deliver(&d).await, PokeOutcome::Sent);
    assert_eq!(
        stub.last("turn/steer").unwrap()["params"]["expectedTurnId"],
        "t-run"
    );
}

#[tokio::test]
async fn autonomy_turn_off_while_codex_holds_wake_never_starts_without_cancel_frame() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(
        &dir.socket(),
        Behaviour {
            resume_running: true,
            ..Behaviour::default()
        },
    );
    let session = SessionId::new();
    record(&dir, session, None);
    let adapter = Arc::new(adapter(&dir, bin, session));
    assert!(adapter.check().await, "check: {:?}", adapter.reason());

    let valid = Arc::new(TestValidity(AtomicBool::new(true)));
    let delivery = Delivery::new("autonomous", None, false);
    let attempt = {
        let adapter = adapter.clone();
        let valid = valid.clone();
        tokio::spawn(async move { adapter.deliver_guarded(&delivery, valid.as_ref()).await })
    };
    tokio::time::sleep(Duration::from_millis(5100)).await;
    valid.0.store(false, Ordering::SeqCst);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(8), attempt)
            .await
            .expect("validation polling notices autonomy was turned off")
            .unwrap(),
        None
    );
    stub.turn("turn/completed", "t-run");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(stub.last("turn/start").is_none());
}

/// An older Codex that ignores `excludeTurns` sends the whole thread: a long one's answer is
/// larger than tungstenite's default limits (16 MiB a frame, 64 MiB a message). The resume
/// still succeeds and a wake goes through.
#[tokio::test]
async fn codex_resumes_a_thread_larger_than_64_mib() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(
        &dir.socket(),
        Behaviour {
            resume_pad: (64 << 20) + (1 << 20),
            ..Behaviour::default()
        },
    );
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(a.check().await, "check: {:?}", a.reason());
    assert_eq!(a.turn_state().await, Some(TurnState::Idle));
    let d = Delivery::new("[axl wake] after a long thread", None, false);
    assert_eq!(a.deliver(&d).await, PokeOutcome::Sent);
    let start = stub.last("turn/start").unwrap();
    assert_eq!(start["params"]["clientUserMessageId"], d.id);
}

/// A failed resume is not retried at every heartbeat: the next check waits out the backoff
/// without touching the app-server, and the reason says when the next attempt runs.
#[tokio::test]
async fn codex_failed_resume_backs_off() {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(
        &dir.socket(),
        Behaviour {
            resume_error: true,
            ..Behaviour::default()
        },
    );
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session);
    assert!(!a.check().await);
    let why = a.reason().unwrap();
    assert!(
        why.contains("Codex thread/resume failed: thread busy")
            && why.contains("next attempt in 30 s"),
        "{why}"
    );
    let seen = stub.frames().len();
    let started = std::time::Instant::now();
    assert!(!a.check().await);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a check in the backoff makes no attempt"
    );
    assert_eq!(stub.frames().len(), seen);
    assert_eq!(a.reason().unwrap(), why, "the reason stays put for the log");
}

// ---------------------------------------------------------------- rate limits

/// A connected adapter whose stub `behaviour` applies, polling limits every `poll`.
async fn connected_with(behaviour: Behaviour, poll: Duration) -> (Scratch, Stub, CodexAdapter) {
    let dir = Scratch::new();
    let bin = fake_codex(
        &dir,
        Fake {
            version: "0.172.0",
            daemon: true,
        },
    );
    let stub = Stub::start(&dir.socket(), behaviour);
    let session = SessionId::new();
    record(&dir, session, None);
    let a = adapter(&dir, bin, session).with_limit_poll(poll);
    assert!(a.check().await, "check: {:?}", a.reason());
    (dir, stub, a)
}

fn reads(stub: &Stub) -> usize {
    stub.methods()
        .iter()
        .filter(|m| *m == "account/rateLimits/read")
        .count()
}

#[tokio::test]
async fn codex_polls_rate_limits() {
    let behaviour = Behaviour {
        rate_limits: true,
        ..Behaviour::default()
    };
    let (_dir, stub, a) = connected_with(behaviour, Duration::from_secs(300)).await;
    let reading = a.limits().await.expect("a reading after the first poll");
    assert_eq!(reading.harness, "codex");
    assert_eq!(reading.source, "codex_app_server");
    assert_eq!(reading.plan.as_deref(), Some("prolite"));
    // The account id is hashed here; only the prefix leaves the machine.
    assert_eq!(
        reading.account_ref,
        axle::usage::limits::account_ref(Some("acct-0000-synthetic"))
    );
    assert!(!serde_json::to_string(&reading).unwrap().contains("acct-"));
    assert_eq!(reading.windows.len(), 1);
    assert_eq!(reading.windows[0].minutes, 10080);
    assert_eq!(reading.windows[0].used_percent, 34.0);
    assert_eq!(reads(&stub), 1);
    // Within the poll interval: no new request, and nothing new to report.
    assert!(a.limits().await.is_none());
    assert_eq!(reads(&stub), 1);
}

#[tokio::test]
async fn codex_reading_uses_session_account_marker() {
    // Codex starts the bridge without `AXL_ACCOUNT`; the SessionStart hook's
    // `<pid>.account` marker names the account instead.
    let behaviour = Behaviour {
        rate_limits: true,
        ..Behaviour::default()
    };
    let (dir, _stub, a) = connected_with(behaviour, Duration::from_secs(300)).await;
    let accounts = dir.0.join(".axl/accounts/codex");
    std::fs::create_dir_all(accounts.join("work")).unwrap();
    let marker = dir.0.join(format!(".axl/sessions/{PID}.account"));
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, "work\n").unwrap();

    let reading = a.limits().await.expect("a reading after the first poll");
    assert_eq!(
        reading.account_ref,
        axle::usage::limits::account_ref(Some("axl-account:codex:work"))
    );
    assert!(
        accounts.join(".work.limits.json").exists(),
        "the work account's reading is written"
    );
}

#[tokio::test]
async fn codex_merges_sparse_update() {
    let behaviour = Behaviour {
        rate_limits: true,
        ..Behaviour::default()
    };
    let (_dir, stub, a) = connected_with(behaviour, Duration::from_secs(300)).await;
    assert!(a.limits().await.is_some());
    stub.push.send(fixture("rate_limits_updated.json")).unwrap();
    let mut merged = None;
    for _ in 0..100 {
        if let Some(r) = a.limits().await {
            merged = Some(r);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let merged = merged.expect("the update is reported");
    let windows: Vec<_> = merged
        .windows
        .iter()
        .map(|w| (w.minutes, w.used_percent))
        .collect();
    // The weekly window keeps its length and reset from the read; only its percent moved.
    assert_eq!(windows, vec![(10080, 41.0), (300, 12.5)]);
    assert!(merged.windows[0].resets_at.is_some());
    assert_eq!(reads(&stub), 1, "an update is not a new read");
}

#[tokio::test]
async fn codex_unsupported_stops_polling() {
    // The stub answers `account/rateLimits/read` with "method not found".
    let (_dir, stub, a) = connected_with(Behaviour::default(), Duration::ZERO).await;
    assert!(a.limits().await.is_none());
    assert_eq!(reads(&stub), 1);
    assert!(a.limits().await.is_none());
    assert_eq!(reads(&stub), 1, "polling stopped for the session");
    // The wake channel is not touched.
    assert!(a.check().await);
    assert_eq!(a.reason(), None);
}

#[tokio::test]
async fn codex_reports_its_models_once_per_connection() {
    let behaviour = Behaviour {
        models: true,
        ..Behaviour::default()
    };
    let (_dir, stub, a) = connected_with(behaviour, Duration::from_secs(300)).await;
    let models = a.models().await.expect("the app-server's models");
    let got: Vec<_> = models
        .iter()
        .map(|m| (m.id.as_str(), m.is_default))
        .collect();
    // Both pages, without the hidden model.
    assert_eq!(
        got,
        [
            ("gpt-6.3-astra", true),
            ("gpt-6.2-sol", false),
            ("gpt-5.6-luna", false)
        ]
    );
    assert_eq!(models[0].display_name, "GPT-6.3 Astra");
    assert!(a.models().await.is_none(), "asked once per connection");
    let asked = stub.methods().iter().filter(|m| *m == "model/list").count();
    assert_eq!(asked, 2, "one request per page");
}

#[tokio::test]
async fn codex_without_model_list_fails_open() {
    // The stub answers `model/list` with "method not found".
    let (_dir, stub, a) = connected_with(Behaviour::default(), Duration::from_secs(300)).await;
    assert!(a.models().await.is_none());
    assert!(stub.methods().iter().any(|m| m == "model/list"));
    // The wake channel is untouched and still delivers.
    assert!(a.check().await);
    assert_eq!(a.reason(), None);
    assert_eq!(
        a.deliver(&Delivery::new("hi", None, false)).await,
        PokeOutcome::Sent
    );
}

#[tokio::test]
async fn codex_planning_wake_starts_the_turn_on_its_model() {
    let (_dir, stub, a) = connected().await;
    // An ordinary wake: no model, the thread keeps its own.
    assert_eq!(
        a.deliver(&Delivery::new("mail", None, false)).await,
        PokeOutcome::Sent
    );
    assert!(
        stub.last("turn/start").unwrap()["params"]
            .get("model")
            .is_none()
    );
    stub.turn("turn/completed", "turn-1");
    wait_turn(&a, TurnState::Idle).await;
    // A planning wake: on the planning model.
    let mut plan = Delivery::new("plan it", None, false);
    plan.model = Some("gpt-6.3-astra".into());
    assert_eq!(a.deliver(&plan).await, PokeOutcome::Sent);
    assert_eq!(
        stub.last("turn/start").unwrap()["params"]["model"],
        "gpt-6.3-astra"
    );
    stub.turn("turn/completed", "turn-2");
    wait_turn(&a, TurnState::Idle).await;
    // The next other wake switches the thread back to its own model, once.
    assert_eq!(
        a.deliver(&Delivery::new("build", None, false)).await,
        PokeOutcome::Sent
    );
    assert_eq!(
        stub.last("turn/start").unwrap()["params"]["model"],
        "gpt-own"
    );
    stub.turn("turn/completed", "turn-3");
    wait_turn(&a, TurnState::Idle).await;
    assert_eq!(
        a.deliver(&Delivery::new("more", None, false)).await,
        PokeOutcome::Sent
    );
    assert!(
        stub.last("turn/start").unwrap()["params"]
            .get("model")
            .is_none()
    );
}

/// A bridge that restarts between a planning wake and the next other wake still switches the
/// thread back: the own model is kept in a file, and the restarted adapter does not take the
/// planning model `thread/resume` now reports for the thread's own.
#[tokio::test]
async fn codex_switches_back_after_a_bridge_restart() {
    let dir = Scratch::new();
    let fake = || Fake {
        version: "0.172.0",
        daemon: true,
    };
    let bin = fake_codex(&dir, fake());
    let session = SessionId::new();
    record(&dir, session, None);
    let stub = Stub::start(&dir.socket(), Behaviour::default());
    let a = adapter(&dir, bin.clone(), session);
    assert!(a.check().await, "check: {:?}", a.reason());
    let mut plan = Delivery::new("plan it", None, false);
    plan.model = Some("gpt-6.3-astra".into());
    assert_eq!(a.deliver(&plan).await, PokeOutcome::Sent);
    assert_eq!(
        stub.last("turn/start").unwrap()["params"]["model"],
        "gpt-6.3-astra"
    );
    // The bridge restarts: a new adapter, and the app-server now reports the planning model.
    drop(a);
    drop(stub);
    std::fs::remove_file(dir.socket()).unwrap();
    let behaviour = Behaviour {
        resume_model: Some("gpt-6.3-astra"),
        ..Behaviour::default()
    };
    let stub = Stub::start(&dir.socket(), behaviour);
    let a = adapter(&dir, bin, session);
    assert!(a.check().await, "check: {:?}", a.reason());
    assert_eq!(
        a.deliver(&Delivery::new("build", None, false)).await,
        PokeOutcome::Sent
    );
    assert_eq!(
        stub.last("turn/start").unwrap()["params"]["model"],
        "gpt-own"
    );
    stub.turn("turn/completed", "turn-1");
    wait_turn(&a, TurnState::Idle).await;
    // Switched back: the file is gone and later wakes name no model.
    assert_eq!(
        a.deliver(&Delivery::new("more", None, false)).await,
        PokeOutcome::Sent
    );
    assert!(
        stub.last("turn/start").unwrap()["params"]
            .get("model")
            .is_none()
    );
}
