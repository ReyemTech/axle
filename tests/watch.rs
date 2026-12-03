//! `axl watch` (harness adapters design, "Receiver lease"): the real binary against an
//! in-process server on a loopback port, with a temp `HOME`. A `sleep` child stands in for
//! the harness: the session file is `<its pid>.json`, and killing it is the harness exiting.

use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::{SessionId, WakeChannel, WakeTrigger};
use axle::events::Event;
use axle::http::{AppState, router};
use axle::store::sqlite::SqliteStore;
use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use time::macros::datetime;
use tokio::sync::broadcast::error::RecvError;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("axle-watch-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A child killed (and reaped) when dropped.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Server {
    state: AppState,
    url: String,
    token: String,
}

async fn server() -> Server {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    let store = Arc::new(SqliteStore::from_pool(pool).await.unwrap());
    let clock = Arc::new(TestClock::new(datetime!(2026-12-03 9:00 UTC)));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock, config);
    let token = state.auth.create("test").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
    Server { state, url, token }
}

impl Server {
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let res = reqwest::Client::new()
            .post(format!("{}{path}", self.url))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }

    async fn delete(&self, path: &str, body: Value) -> (u16, Value) {
        let res = reqwest::Client::new()
            .delete(format!("{}{path}", self.url))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }

    async fn register(&self) -> SessionId {
        let session = SessionId::new();
        let (status, body) = self
            .post(
                "/v1/register",
                json!({
                    "session_id": session,
                    "host": "mac",
                    "harness": "gemini",
                    "project_key": "github.com/acme/web",
                }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        session
    }

    /// The receiver holding `session`'s lease, waiting up to 10 s for one to appear (or
    /// for it to differ from `not`).
    async fn holder(&self, session: SessionId, not: Option<&str>) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(lease) = self.state.store.receiver_lease(session).await.unwrap()
                && Some(lease.receiver.as_str()) != not
            {
                return lease.receiver;
            }
            assert!(Instant::now() < deadline, "no watcher claimed the lease");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wake(&self, session: SessionId, id: &str, text: &str) {
        self.state
            .bus
            .emit(Event::WakeRequested {
                session,
                task: None,
                trigger: WakeTrigger::HumanPost,
                text: text.into(),
                steer_ok: false,
                id: Some(id.into()),
            })
            .await;
    }

    async fn channel(&self, session: SessionId) -> WakeChannel {
        self.state
            .store
            .get_session(session)
            .await
            .unwrap()
            .unwrap()
            .wake_channel
    }
}

/// A fake harness process and its session file.
fn harness(home: &Path, session: SessionId, url: &str) -> Reaped {
    let child = Command::new("sleep")
        .arg("600")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let path = home
        .join(".axl")
        .join("sessions")
        .join(format!("{}.json", child.id()));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        json!({
            "session_id": session,
            "project_key": "github.com/acme/web",
            "server_url": url,
            "harness": "gemini",
        })
        .to_string(),
    )
    .unwrap();
    Reaped(child)
}

fn watch(home: &Path, token: &str, session: SessionId, flags: &[&str]) -> Reaped {
    Reaped(
        Command::new(env!("CARGO_BIN_EXE_axl"))
            .arg("watch")
            .args(flags)
            .args(["--session", &session.to_string()])
            .env_clear()
            .env("HOME", home)
            .env("AXL_TOKEN", token)
            .env("AXL_WATCH_RENEW_MS", "200")
            .env("AXL_WATCH_POLL_MS", "100")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

#[derive(Debug)]
struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Waits up to `limit` for the watcher to exit; panics if it is still running.
async fn finish(child: &mut Reaped, limit: Duration) -> Out {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            let mut stdout = String::new();
            let mut stderr = String::new();
            use std::io::Read;
            child
                .0
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut stdout)
                .unwrap();
            child
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            return Out {
                code: status.code().unwrap_or(-1),
                stdout,
                stderr,
            };
        }
        assert!(Instant::now() < deadline, "the watcher did not exit");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn running(child: &mut Reaped) -> bool {
    child.0.try_wait().unwrap().is_none()
}

#[tokio::test]
async fn watch_once_prints_and_exits() {
    let home = TempDir::new();
    let srv = server().await;
    let session = srv.register().await;
    let _harness = harness(&home.0, session, &srv.url);
    assert_eq!(srv.channel(session).await, WakeChannel::None);

    let mut watcher = watch(&home.0, &srv.token, session, &["--once"]);
    srv.holder(session, None).await;
    // The lease makes the session wakeable: the bridge cannot see the watcher.
    assert_eq!(srv.channel(session).await, WakeChannel::Monitor);

    // Another session's wake is not this watcher's.
    srv.wake(SessionId::new(), "wake-other", "not for you")
        .await;
    srv.wake(session, "wake-1", "[axle] a human wrote to this session")
        .await;
    let out = finish(&mut watcher, Duration::from_secs(10)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.stdout, "[axle] a human wrote to this session\n");
    assert_eq!(out.stderr, "");
    // It gave the lease up on the way out: nothing receives for the session now.
    assert_eq!(srv.state.store.receiver_lease(session).await.unwrap(), None);
    assert_eq!(srv.channel(session).await, WakeChannel::None);
}

#[tokio::test]
async fn watch_once_releases_so_the_next_once_is_accepted() {
    let home = TempDir::new();
    let srv = server().await;
    let session = srv.register().await;
    let _harness = harness(&home.0, session, &srv.url);

    let mut first = watch(&home.0, &srv.token, session, &["--once"]);
    let first_id = srv.holder(session, None).await;
    srv.wake(session, "wake-1", "one").await;
    let out = finish(&mut first, Duration::from_secs(10)).await;
    assert_eq!((out.code, out.stdout.as_str()), (0, "one\n"), "{out:?}");

    // The agent re-arms at once, well inside the old 30 s lease: accepted.
    let mut second = watch(&home.0, &srv.token, session, &["--once"]);
    let second_id = srv.holder(session, Some(&first_id)).await;
    assert_ne!(second_id, first_id);
    assert!(running(&mut second));
    assert_eq!(srv.channel(session).await, WakeChannel::Monitor);
    srv.wake(session, "wake-2", "two").await;
    let out = finish(&mut second, Duration::from_secs(10)).await;
    assert_eq!((out.code, out.stdout.as_str()), (0, "two\n"), "{out:?}");
}

#[tokio::test]
async fn stale_release_never_clears_a_newer_holder() {
    let srv = server().await;
    let session = srv.register().await;
    let claim = |id: &str, replace: bool| json!({"session_id": session, "receiver_id": id, "replace": replace});
    assert_eq!(srv.post("/v1/receiver", claim("old", false)).await.0, 200);
    assert_eq!(srv.post("/v1/receiver", claim("new", true)).await.0, 200);
    let (status, body) = srv
        .delete(
            "/v1/receiver",
            json!({"session_id": session, "receiver_id": "old"}),
        )
        .await;
    assert_eq!((status, &body), (200, &json!({"released": false})));
    assert_eq!(srv.holder(session, None).await, "new");
    assert_eq!(srv.channel(session).await, WakeChannel::Monitor);
    let (status, body) = srv
        .delete(
            "/v1/receiver",
            json!({"session_id": session, "receiver_id": "new"}),
        )
        .await;
    assert_eq!((status, &body), (200, &json!({"released": true})));
    assert_eq!(srv.state.store.receiver_lease(session).await.unwrap(), None);
    assert_eq!(srv.channel(session).await, WakeChannel::None);
    // Another token's session is not this caller's to release.
    let other = srv.state.auth.create("other").await.unwrap().1;
    let res = reqwest::Client::new()
        .delete(format!("{}/v1/receiver", srv.url))
        .bearer_auth(other)
        .json(&json!({"session_id": session, "receiver_id": "new"}))
        .send()
        .await
        .unwrap();
    assert!(!res.status().is_success());
}

#[tokio::test]
async fn watch_second_watcher_refused() {
    let home = TempDir::new();
    let srv = server().await;
    let session = srv.register().await;
    let _harness = harness(&home.0, session, &srv.url);

    let mut first = watch(&home.0, &srv.token, session, &[]);
    let holder = srv.holder(session, None).await;

    let mut second = watch(&home.0, &srv.token, session, &["--once"]);
    let out = finish(&mut second, Duration::from_secs(10)).await;
    assert_eq!(out.code, 1, "{out:?}");
    assert!(
        out.stderr.contains("another axl watch already serves"),
        "{out:?}"
    );
    assert_eq!(out.stdout, "");

    // The first keeps the lease and still serves.
    assert!(running(&mut first));
    assert_eq!(srv.holder(session, None).await, holder);
    srv.wake(session, "wake-1", "first").await;
    srv.wake(session, "wake-2", "second").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(running(&mut first), "a persistent watcher keeps running");
    drop(first);
}

#[tokio::test]
async fn watch_exits_when_parent_gone() {
    let home = TempDir::new();
    let srv = server().await;
    let session = srv.register().await;
    let mut harness = harness(&home.0, session, &srv.url);

    let mut watcher = watch(&home.0, &srv.token, session, &[]);
    srv.holder(session, None).await;
    assert!(running(&mut watcher));

    harness.0.kill().unwrap();
    harness.0.wait().unwrap();
    let out = finish(&mut watcher, Duration::from_secs(5)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, "");
    assert_eq!(srv.state.store.receiver_lease(session).await.unwrap(), None);
}

#[tokio::test]
async fn watch_loses_takeover_silently() {
    let home = TempDir::new();
    let srv = server().await;
    let session = srv.register().await;
    let _harness = harness(&home.0, session, &srv.url);

    let mut old = watch(&home.0, &srv.token, session, &[]);
    let old_id = srv.holder(session, None).await;

    // A re-armed asyncRewake waiter takes the lease over.
    let mut new = watch(&home.0, &srv.token, session, &["--rewake"]);
    srv.holder(session, Some(&old_id)).await;

    // The old watcher sees it on its next renewal and leaves without a word.
    let out = finish(&mut old, Duration::from_secs(5)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, "");

    // It left the newer watcher's claim alone.
    assert_ne!(srv.holder(session, None).await, old_id);

    // The new one serves the next wake: on stderr, exit 2.
    srv.wake(session, "wake-1", "wake up").await;
    let out = finish(&mut new, Duration::from_secs(10)).await;
    assert_eq!(out.code, 2, "{out:?}");
    assert_eq!(out.stderr, "wake up\n");
    assert_eq!(out.stdout, "");
}

#[tokio::test]
async fn heartbeat_keeps_monitor_while_the_lease_is_live() {
    let srv = server().await;
    let session = srv.register().await;
    let (status, body) = srv
        .post(
            "/v1/receiver",
            json!({"session_id": session, "receiver_id": "watch-1"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(srv.channel(session).await, WakeChannel::Monitor);
    // The bridge finds no adapter for a monitor harness: its `none` does not undo the lease.
    let (status, body) = srv
        .post(
            "/v1/heartbeat",
            json!({"session_id": session, "wake_channel": "none"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(srv.channel(session).await, WakeChannel::Monitor);
}

#[tokio::test]
async fn watch_without_a_session_fails() {
    let home = TempDir::new();
    let out = Command::new(env!("CARGO_BIN_EXE_axl"))
        .args(["watch", "--once"])
        .env_clear()
        .env("HOME", &home.0)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--session"));
    // In a hook (`--rewake`), it fails open.
    let out = Command::new(env!("CARGO_BIN_EXE_axl"))
        .args([
            "watch",
            "--rewake",
            "--session",
            &SessionId::new().to_string(),
        ])
        .env_clear()
        .env("HOME", &home.0)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, b"");
}

// ---- stream gaps: a fake server whose event stream and inbox the test controls ----

#[derive(Clone, Default)]
struct Counters {
    connects: Arc<AtomicUsize>,
    inbox_reads: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
}

struct Fake {
    url: String,
    inbox: Arc<Mutex<Vec<Value>>>,
    /// `Some(raw SSE)` is written to every open stream; `None` ends them all.
    events: tokio::sync::broadcast::Sender<Option<String>>,
    counters: Counters,
}

async fn fake_server() -> Fake {
    let inbox = Arc::new(Mutex::new(Vec::new()));
    let (events, _) = tokio::sync::broadcast::channel::<Option<String>>(16);
    let counters = Counters::default();
    let app = {
        let (inbox, events, c1, c2, c3) = (
            inbox.clone(),
            events.clone(),
            counters.clone(),
            counters.clone(),
            counters.clone(),
        );
        axum::Router::new()
            .route(
                "/v1/receiver",
                axum::routing::post(|| async { axum::Json(json!({"held": true, "ttl_s": 30})) })
                    .delete(move || {
                        let c = c1.clone();
                        async move {
                            c.released.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({"released": true}))
                        }
                    }),
            )
            .route(
                "/v1/inbox/summary",
                axum::routing::get(move || {
                    let (inbox, c) = (inbox.clone(), c2.clone());
                    async move {
                        c.inbox_reads.fetch_add(1, Ordering::SeqCst);
                        axum::Json(Value::Array(inbox.lock().unwrap().clone()))
                    }
                }),
            )
            .route(
                "/v1/events",
                axum::routing::get(move || {
                    let rx = events.subscribe();
                    c3.connects.fetch_add(1, Ordering::SeqCst);
                    async move {
                        let first = futures_util::stream::once(async {
                            Ok::<_, std::convert::Infallible>(": open\n\n".to_string())
                        });
                        let rest = futures_util::stream::unfold(rx, |mut rx| async move {
                            loop {
                                match rx.recv().await {
                                    Ok(Some(raw)) => return Some((Ok(raw), rx)),
                                    Ok(None) | Err(RecvError::Closed) => return None,
                                    Err(RecvError::Lagged(_)) => {}
                                }
                            }
                        });
                        axum::body::Body::from_stream(first.chain(rest))
                    }
                }),
            )
            .fallback(|| async { axum::http::StatusCode::NO_CONTENT })
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    Fake {
        url,
        inbox,
        events,
        counters,
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn watch_prints_mail_missed_while_the_stream_was_down() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let harness = harness(&home.0, session, &fake.url);
    let c = fake.counters.clone();

    let mut watcher = watch(&home.0, "tok", session, &["--once"]);
    // Subscribed, and the first reconcile found nothing.
    until("the first reconcile", || {
        c.inbox_reads.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert!(running(&mut watcher));

    // The stream drops; mail arrives (and its wake event is lost) before it reconnects.
    fake.inbox.lock().unwrap().push(json!({"id": "m1"}));
    let _ = fake.events.send(None);

    let out = finish(&mut watcher, Duration::from_secs(10)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(
        out.stdout,
        "[axle] 1 unread Axle message is waiting for this session. Read them with fetch_inbox.\n"
    );
    assert!(c.connects.load(Ordering::SeqCst) >= 2, "it reconnected");
    assert_eq!(
        c.released.load(Ordering::SeqCst),
        1,
        "a clean exit releases"
    );
    // The next watcher is not woken for the same mail again.
    let rewoken = home
        .0
        .join(".axl/sessions")
        .join(format!("{}.rewoken", harness.0.id()));
    assert_eq!(std::fs::read_to_string(rewoken).unwrap(), "m1");
}

#[tokio::test]
async fn watch_reconciles_on_lagged() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let harness = harness(&home.0, session, &fake.url);
    // Mail the hooks already showed never wakes.
    let seen = home
        .0
        .join(".axl/sessions")
        .join(format!("{}.seen", harness.0.id()));
    std::fs::write(&seen, "m0").unwrap();
    fake.inbox.lock().unwrap().push(json!({"id": "m0"}));
    let c = fake.counters.clone();

    let mut watcher = watch(&home.0, "tok", session, &["--once"]);
    until("the first reconcile", || {
        c.inbox_reads.load(Ordering::SeqCst) >= 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(running(&mut watcher), "already-seen mail woke the session");

    fake.inbox.lock().unwrap().push(json!({"id": "m1"}));
    fake.inbox.lock().unwrap().push(json!({"id": "m2"}));
    let _ = fake
        .events
        .send(Some("event: Lagged\ndata: 7\n\n".to_string()));

    let out = finish(&mut watcher, Duration::from_secs(10)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert!(
        out.stdout.contains("2 unread Axle messages are waiting"),
        "{out:?}"
    );
    assert_eq!(
        c.connects.load(Ordering::SeqCst),
        1,
        "no reconnect: the lag alone"
    );
}

/// One `WakeRequested` SSE event for `session`, as the server writes it.
fn wake_event(session: SessionId, id: &str, text: &str) -> String {
    let data = json!({
        "session": session, "task": null, "trigger": "human_post",
        "text": text, "steer_ok": false, "id": id,
    });
    format!("event: WakeRequested\ndata: {data}\n\n")
}

#[tokio::test]
async fn stream_wake_mail_is_not_announced_again_after_a_reconnect() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let mut harness = harness(&home.0, session, &fake.url);
    let c = fake.counters.clone();
    let reads = |n: usize| {
        let c = c.clone();
        move || c.inbox_reads.load(Ordering::SeqCst) >= n
    };
    let connects = |n: usize| {
        let c = c.clone();
        move || c.connects.load(Ordering::SeqCst) >= n
    };

    let mut watcher = watch(&home.0, "tok", session, &[]);
    until("the first reconcile", reads(1)).await;

    // Mail arrives and its wake comes down the stream: printed once.
    fake.inbox.lock().unwrap().push(json!({"id": "m1"}));
    let _ = fake
        .events
        .send(Some(wake_event(session, "w1", "[axle] mail")));
    until("the wake's inbox read", reads(2)).await;

    // The stream drops while m1 is still unread: the reconcile does not announce it again.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = fake.events.send(None);
    until("a reconnect", connects(2)).await;
    until("the reconnect's reconcile", reads(3)).await;

    // Genuinely new mail still wakes.
    fake.inbox.lock().unwrap().push(json!({"id": "m2"}));
    let _ = fake.events.send(None);
    until("a second reconnect", connects(3)).await;
    until("the second reconcile", reads(4)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    harness.0.kill().unwrap();
    harness.0.wait().unwrap();
    let out = finish(&mut watcher, Duration::from_secs(5)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(
        out.stdout,
        "[axle] mail\n[axle] 1 unread Axle message is waiting for this session. Read them with \
         fetch_inbox.\n",
        "{out:?}"
    );
}

#[tokio::test]
async fn next_once_watcher_ignores_mail_already_announced() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let _harness = harness(&home.0, session, &fake.url);
    let c = fake.counters.clone();

    let mut first = watch(&home.0, "tok", session, &["--once"]);
    until("the first reconcile", || {
        c.inbox_reads.load(Ordering::SeqCst) >= 1
    })
    .await;
    fake.inbox.lock().unwrap().push(json!({"id": "m1"}));
    let _ = fake
        .events
        .send(Some(wake_event(session, "w1", "[axle] mail")));
    let out = finish(&mut first, Duration::from_secs(10)).await;
    assert_eq!(
        (out.code, out.stdout.as_str()),
        (0, "[axle] mail\n"),
        "{out:?}"
    );

    // Re-armed while m1 is still unread: it waits instead of exiting for it.
    let before = c.inbox_reads.load(Ordering::SeqCst);
    let mut second = watch(&home.0, "tok", session, &["--once"]);
    until("the second watcher's reconcile", || {
        c.inbox_reads.load(Ordering::SeqCst) > before
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(running(&mut second), "it woke for mail already announced");

    // New mail wakes it.
    fake.inbox.lock().unwrap().push(json!({"id": "m2"}));
    let _ = fake
        .events
        .send(Some("event: Lagged\ndata: 1\n\n".to_string()));
    let out = finish(&mut second, Duration::from_secs(10)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert!(
        out.stdout.contains("1 unread Axle message is waiting"),
        "{out:?}"
    );
}
