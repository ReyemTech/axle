//! OpenCode's wake channel against a stub OpenCode API: idle chats start a turn, busy ones
//! are steered only by wakes the owner allows, the version gate fails closed, and a session
//! with no mapped chat is never woken.

use crate::common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axle::bridge::adapters::opencode::{
    Chats, MAX_FAILED_POLLS, OpencodeSession, gate_for, gate_status,
};
use axle::bridge::opencode_api::{ApiError, OpencodeRequest, opencode_api_runner};
use axle::bridge::wake::{Delivery, Gate, PokeOutcome, Version, WakeAdapter, WakeValidity};
use axle::domain::{SessionId, TurnState, WakeChannel};
use reqwest::Method;
use serde_json::{Value, json};

struct TestValidity(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl WakeValidity for TestValidity {
    async fn is_valid(&self) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        true
    }

    async fn cancelled(&self) {
        std::future::pending().await
    }

    fn autonomy(&self) -> bool {
        true
    }
}

struct CancellableValidity {
    valid: AtomicBool,
    cancelled: tokio::sync::Notify,
}

impl CancellableValidity {
    fn new() -> Self {
        Self {
            valid: AtomicBool::new(true),
            cancelled: tokio::sync::Notify::new(),
        }
    }

    fn revoke(&self) {
        self.valid.store(false, Ordering::SeqCst);
        self.cancelled.notify_waiters();
    }
}

#[async_trait::async_trait]
impl WakeValidity for CancellableValidity {
    async fn is_valid(&self) -> bool {
        self.valid.load(Ordering::SeqCst)
    }

    async fn cancelled(&self) {
        loop {
            let cancelled = self.cancelled.notified();
            if !self.valid.load(Ordering::SeqCst) {
                return;
            }
            cancelled.await;
        }
    }

    fn autonomy(&self) -> bool {
        true
    }
}

struct ImmediateCancellationValidity;

#[async_trait::async_trait]
impl WakeValidity for ImmediateCancellationValidity {
    async fn is_valid(&self) -> bool {
        true
    }

    async fn cancelled(&self) {
        // Model a cancel event already queued when the submission select starts.
    }

    fn autonomy(&self) -> bool {
        true
    }
}

const CHAT: &str = "ses_axl0123456789abcdef";

/// One recorded call: method, path, JSON body.
type Call = (String, String, Option<Value>);

/// A stub OpenCode API: `/api/session/active` lists `busy`; every call is recorded.
#[derive(Clone, Default)]
struct Stub {
    busy: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<Vec<Call>>>,
    /// Every call fails, as when the OpenCode service is gone.
    down: Arc<Mutex<bool>>,
    hold_prompt: Arc<AtomicBool>,
    prompt_started: Arc<tokio::sync::Notify>,
    release_prompt: Arc<tokio::sync::Notify>,
}

impl Stub {
    fn request(&self) -> OpencodeRequest {
        let stub = self.clone();
        Arc::new(move |method: Method, path: &str, body: Option<String>| {
            let stub = stub.clone();
            let path = path.to_string();
            Box::pin(async move {
                stub.calls.lock().unwrap().push((
                    method.to_string(),
                    path.clone(),
                    body.as_deref().map(|b| serde_json::from_str(b).unwrap()),
                ));
                if *stub.down.lock().unwrap() {
                    return Err(ApiError::Exit {
                        code: Some(1),
                        stderr: "no OpenCode server".into(),
                    });
                }
                match (method, path.as_str()) {
                    (Method::GET, "/api/session/active") => {
                        let data: serde_json::Map<String, Value> = stub
                            .busy
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|id| (id.clone(), json!({ "status": "busy" })))
                            .collect();
                        Ok(json!({ "data": data }).to_string())
                    }
                    (Method::POST, p) if p.ends_with("/prompt") => {
                        if stub.hold_prompt.load(Ordering::SeqCst) {
                            stub.prompt_started.notify_one();
                            stub.release_prompt.notified().await;
                        }
                        Ok(json!({ "data": { "id": "msg_1" } }).to_string())
                    }
                    (Method::DELETE, p) if p.contains("/inbox/") => Ok(String::new()),
                    _ => Err(ApiError::Exit {
                        code: Some(1),
                        stderr: "404".into(),
                    }),
                }
            })
        })
    }

    fn prompts(&self) -> Vec<(String, Value)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m == "POST")
            .map(|(_, p, b)| (p.clone(), b.clone().unwrap()))
            .collect()
    }
}

fn supported() -> Arc<Gate> {
    Arc::new(Gate::Supported {
        version: Version(2, 0, 0),
    })
}

/// A session mapped to `CHAT`, with the stub and the shared chat map.
fn mapped(stub: &Stub, gate: Arc<Gate>) -> (OpencodeSession, Chats, SessionId) {
    let session = SessionId::new();
    let chats: Chats = Arc::new(Mutex::new(HashMap::from([(session, CHAT.to_string())])));
    let adapter = OpencodeSession::new(session, chats.clone(), stub.request(), gate);
    (adapter, chats, session)
}

#[tokio::test]
async fn opencode_start_queues() {
    let stub = Stub::default();
    let (adapter, _, _) = mapped(&stub, supported());
    assert!(adapter.check().await);
    assert_eq!(adapter.channel(), WakeChannel::OpencodeApi);
    assert_eq!(adapter.turn_state().await, Some(TurnState::Idle));
    assert_eq!(
        adapter
            .deliver(&Delivery::new("[axl] hello", None, false))
            .await,
        PokeOutcome::Sent
    );
    assert_eq!(
        stub.prompts(),
        [(
            format!("/api/session/{CHAT}/prompt"),
            json!({ "text": "[axl] hello", "delivery": "queue" })
        )]
    );
}

#[tokio::test]
async fn opencode_steer_when_active() {
    let stub = Stub::default();
    stub.busy.lock().unwrap().push(CHAT.into());
    let (adapter, _, _) = mapped(&stub, supported());
    assert_eq!(
        adapter
            .deliver(&Delivery::new("[axl from human] stop", None, true))
            .await,
        PokeOutcome::Sent
    );
    assert_eq!(
        stub.prompts(),
        [(
            format!("/api/session/{CHAT}/prompt"),
            json!({ "text": "[axl from human] stop", "delivery": "steer" })
        )]
    );
}

#[tokio::test]
async fn opencode_peer_queued_while_busy() {
    let stub = Stub::default();
    stub.busy.lock().unwrap().push(CHAT.into());
    let (adapter, _, _) = mapped(&stub, supported());
    // A peer wake never steers: it is queued behind the running turn, never dropped.
    assert_eq!(
        adapter
            .deliver(&Delivery::new("[axl from peer] fyi", None, false))
            .await,
        PokeOutcome::Sent
    );
    // `poke` without a trigger never steers either.
    assert_eq!(adapter.poke("x").await, PokeOutcome::Sent);
    let deliveries: Vec<_> = stub
        .prompts()
        .iter()
        .map(|(_, b)| b["delivery"].clone())
        .collect();
    assert_eq!(deliveries, [json!("queue"), json!("queue")]);
}

#[tokio::test]
async fn opencode_poll_reports_turn_and_health() {
    let stub = Stub::default();
    let (adapter, _, _) = mapped(&stub, supported());
    assert_eq!(adapter.poll().await, Some(TurnState::Idle));
    stub.busy.lock().unwrap().push(CHAT.into());
    assert_eq!(adapter.poll().await, Some(TurnState::Busy));
    assert!(adapter.healthy());
    *stub.down.lock().unwrap() = true;
    for _ in 0..MAX_FAILED_POLLS {
        assert_eq!(adapter.poll().await, None);
    }
    assert!(!adapter.healthy(), "polls alone turn the channel off");
    *stub.down.lock().unwrap() = false;
    assert_eq!(adapter.poll().await, Some(TurnState::Busy));
    assert!(adapter.healthy());
}

#[tokio::test]
async fn opencode_probe_lists_active_as_busy() {
    let stub = Stub::default();
    stub.busy.lock().unwrap().push("ses_someone_else".into());
    let (adapter, _, _) = mapped(&stub, supported());
    assert_eq!(adapter.turn_state().await, Some(TurnState::Idle));
    stub.busy.lock().unwrap().push(CHAT.into());
    assert_eq!(adapter.turn_state().await, Some(TurnState::Busy));
}

#[tokio::test]
async fn opencode_gate_below_2_0_none() {
    let gate = gate_for(Ok("1.14.2\n".into()));
    assert_eq!(
        gate,
        Gate::Unsupported {
            found: Some(Version(1, 14, 2)),
            minimum: Version(2, 0, 0)
        }
    );
    assert!(
        gate_status(&gate)
            .starts_with("none: version 1.14.2 is below the minimum 2.0.0; chats stay pull only")
    );
    let unreadable = gate_for(Ok("dev build".into()));
    assert!(!unreadable.supported());
    let failed = gate_for(Err(ApiError::Spawn("not found".into())));
    assert!(matches!(failed, Gate::ProbeFailed(_)));
    assert_eq!(
        gate_status(&gate_for(Ok("2.0.0".into()))),
        "opencode-api (OpenCode 2.0.0, minimum 2.0.0)"
    );

    let stub = Stub::default();
    let (adapter, _, _) = mapped(&stub, Arc::new(gate));
    assert!(
        !adapter.check().await,
        "an unsupported version reports wake: none"
    );
    let outcome = adapter.deliver(&Delivery::new("x", None, true)).await;
    assert!(matches!(outcome, PokeOutcome::Refused(r) if r.contains("below the minimum 2.0.0")));
    assert!(
        stub.calls.lock().unwrap().is_empty(),
        "nothing is sent below the minimum"
    );
}

#[tokio::test]
async fn opencode_unmapped_chat_refused() {
    let stub = Stub::default();
    let (_, chats, _) = mapped(&stub, supported());
    // Another Axle session behind the same bridge, with no chat of its own.
    let other = OpencodeSession::new(SessionId::new(), chats.clone(), stub.request(), supported());
    assert!(!other.check().await);
    let outcome = other.deliver(&Delivery::new("x", None, true)).await;
    assert!(matches!(outcome, PokeOutcome::Refused(_)), "{outcome:?}");
    // A mapped id that is not a plausible OpenCode session id is never put in a path.
    let (adapter, chats, session) = mapped(&stub, supported());
    chats.lock().unwrap().insert(session, "ses/../../x".into());
    assert!(matches!(
        adapter.deliver(&Delivery::new("x", None, true)).await,
        PokeOutcome::Refused(_)
    ));
    assert!(stub.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn autonomy_wake_stays_local_while_opencode_chat_is_busy() {
    let stub = Stub::default();
    let (adapter, _, _) = mapped(&stub, supported());
    stub.busy.lock().unwrap().push(CHAT.into());

    let validity = Arc::new(TestValidity(Arc::new(AtomicUsize::new(0))));
    let validation_count = validity.0.clone();
    let attempt = tokio::spawn(async move {
        adapter
            .deliver_guarded(&Delivery::new("autonomous", None, false), validity.as_ref())
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        stub.prompts().is_empty(),
        "busy chat receives no queued prompt"
    );

    stub.busy.lock().unwrap().clear();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(7), attempt)
            .await
            .expect("wake posts after the chat becomes idle")
            .unwrap(),
        Some(PokeOutcome::Sent)
    );
    let prompts = stub.prompts();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].1["delivery"], "queue");
    assert!(validation_count.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn autonomy_wake_cancels_opencode_prompt_queued_during_submission() {
    let stub = Stub::default();
    stub.hold_prompt.store(true, Ordering::SeqCst);
    let (adapter, _, _) = mapped(&stub, supported());
    let validity = Arc::new(CancellableValidity::new());
    let delivery = Delivery::new("autonomous", None, false);
    let inbox_id = format!("msg_axl_{}", delivery.id.replace('-', "_"));
    let attempt = tokio::spawn({
        let validity = validity.clone();
        async move { adapter.deliver_guarded(&delivery, validity.as_ref()).await }
    });

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        stub.prompt_started.notified(),
    )
    .await
    .expect("the idle probe reaches the prompt submission");
    // The session can become busy between GET /active and POST /prompt.
    stub.busy.lock().unwrap().push(CHAT.into());
    validity.revoke();
    stub.release_prompt.notify_one();

    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), attempt)
            .await
            .expect("the canceled submission settles")
            .unwrap(),
        None
    );
    let calls = stub.calls.lock().unwrap();
    assert!(
        calls.iter().any(|(method, path, body)| {
            method == "POST"
                && path == &format!("/api/session/{CHAT}/prompt")
                && body.as_ref().is_some_and(|body| body["id"] == inbox_id)
        }),
        "the prompt uses the stable cancellable inbox id: {calls:?}"
    );
    assert!(
        calls.iter().any(|(method, path, _)| {
            method == "DELETE" && path == &format!("/api/session/{CHAT}/inbox/{inbox_id}")
        }),
        "revoking autonomy cancels the prompt queued by OpenCode: {calls:?}"
    );
}

#[tokio::test]
async fn autonomy_wake_cancelled_before_submission_never_posts_prompt() {
    let stub = Stub::default();
    let (adapter, _, _) = mapped(&stub, supported());
    let validity = ImmediateCancellationValidity;
    let delivery = Delivery::new("autonomous", None, false);

    assert_eq!(adapter.deliver_guarded(&delivery, &validity).await, None);
    assert!(
        stub.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(method, _, _)| method != "POST"),
        "a cancellation already ready before submission must not enqueue a prompt"
    );
}

#[tokio::test]
async fn late_opencode_cancellation_deletes_the_submitted_prompt_id() {
    let stub = Stub::default();
    let (adapter, _, _) = mapped(&stub, supported());
    let validity = TestValidity(Arc::new(AtomicUsize::new(0)));
    let wake_id = "wake-123";
    let delivery = Delivery::with_id(wake_id, "autonomous", None, false);

    assert_eq!(
        adapter.deliver_guarded(&delivery, &validity).await,
        Some(PokeOutcome::Sent)
    );
    adapter.cancel_delivery(wake_id).await.unwrap();

    let expected = "/api/session/ses_axl0123456789abcdef/inbox/msg_axl_wake_123";
    let calls = stub.calls.lock().unwrap();
    assert!(calls.iter().any(|(method, path, body)| {
        method == "POST"
            && path.ends_with("/prompt")
            && body
                .as_ref()
                .is_some_and(|body| body["id"] == "msg_axl_wake_123")
    }));
    assert!(
        calls
            .iter()
            .any(|(method, path, _)| method == "DELETE" && path == expected)
    );
}

#[tokio::test]
async fn opencode_cancel_delivery_deletes_the_correlated_inbox_item() {
    let stub = Stub::default();
    let (adapter, _, _) = mapped(&stub, supported());
    let wake_id = "axl-wake-123";

    adapter.cancel_delivery(wake_id).await.unwrap();

    assert!(stub.calls.lock().unwrap().iter().any(|(method, path, _)| {
        method == "DELETE" && path == &format!("/api/session/{CHAT}/inbox/msg_axl_axl_wake_123")
    }));
}

#[tokio::test]
async fn opencode_three_failed_polls_close() {
    let stub = Stub::default();
    let (adapter, _, _) = mapped(&stub, supported());
    *stub.down.lock().unwrap() = true;
    for _ in 1..MAX_FAILED_POLLS {
        assert!(
            adapter.check().await,
            "fewer than three failures keep it on"
        );
    }
    assert!(!adapter.check().await, "the third failed poll turns it off");
    assert!(matches!(
        adapter.deliver(&Delivery::new("x", None, true)).await,
        PokeOutcome::Failed(_)
    ));
    *stub.down.lock().unwrap() = false;
    assert!(adapter.check().await, "a working poll turns it back on");
}

/// The real runner, against a stub `opencode` script that answers like the CLI.
#[tokio::test]
async fn opencode_api_runner_shells_out_to_the_cli() {
    let dir = std::env::temp_dir().join(format!("axl-opencode-stub-{}", std::process::id()));
    let bin = common::fake_bin::fake_bin(
        &dir,
        "opencode",
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/args\"\nprintf '{\"data\":{}}'\n",
    );
    let request = opencode_api_runner(bin.clone(), Some("http://127.0.0.1:4096".into()));
    let reply = request(
        Method::POST,
        "/api/session/ses_a/prompt",
        Some("{\"text\":\"hi\"}".into()),
    )
    .await
    .unwrap();
    assert_eq!(reply, "{\"data\":{}}");
    let args = std::fs::read_to_string(dir.join("args")).unwrap();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        [
            "api",
            "--server",
            "http://127.0.0.1:4096",
            "--data",
            "{\"text\":\"hi\"}",
            "POST",
            "/api/session/ses_a/prompt"
        ]
    );
    common::fake_bin::fake_bin(&dir, "opencode", "#!/bin/sh\necho boom >&2\nexit 3\n");
    let err = request(Method::GET, "/api/session/active", None)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ApiError::Exit {
            code: Some(3),
            stderr: "boom".into()
        }
    );
    let _ = std::fs::remove_dir_all(&dir);
}
