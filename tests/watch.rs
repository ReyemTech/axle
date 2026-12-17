//! `axl watch` (harness adapters design, "Receiver lease"): the real binary against an
//! in-process server on a loopback port, with a temp `HOME`. A `sleep` child stands in for
//! the harness: the session file is `<its pid>.json`, and killing it is the harness exiting.

use std::future::IntoFuture;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::{
    Actor, Address, Importance, MessageId, ServerSettings, SessionId, WakeChannel, WakeTrigger,
};
use axle::events::Event;
use axle::http::{AppState, router};
use axle::service::messages::NewMessage;
use axle::settings::SettingScope;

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
    clock: Arc<TestClock>,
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
    let state = AppState::new(store, clock.clone(), config);
    let token = state.auth.create("test").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
    Server {
        state,
        clock,
        url,
        token,
    }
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
        self.register_in("github.com/acme/web").await
    }

    async fn register_in(&self, project: &str) -> SessionId {
        let session = SessionId::new();
        let (status, body) = self
            .post(
                "/v1/register",
                json!({
                    "session_id": session,
                    "host": "mac",
                    "harness": "gemini",
                    "project_key": project,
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
                model: None,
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

fn watch_command(home: &Path, token: &str, session: SessionId, flags: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_axl"));
    cmd.arg("watch")
        .args(flags)
        .args(["--session", &session.to_string()])
        .env_clear()
        .env("HOME", home)
        .env("AXL_TOKEN", token)
        .env("AXL_WATCH_RENEW_MS", "200")
        .env("AXL_WATCH_POLL_MS", "100")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn watch(home: &Path, token: &str, session: SessionId, flags: &[&str]) -> Reaped {
    Reaped(watch_command(home, token, session, flags).spawn().unwrap())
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

// `tmux kill-server` hangs the pane's processes up: the watcher must give its lease (and
// the `monitor` channel) up as on Ctrl-C, not leave the session looking wakeable.
#[tokio::test]
async fn watch_releases_on_sighup() {
    let home = TempDir::new();
    let srv = server().await;
    let session = srv.register().await;
    let _harness = harness(&home.0, session, &srv.url);

    let mut cmd = watch_command(&home.0, &srv.token, session, &[]);
    // The lease is visible before the claim response reaches the child and Tokio installs
    // its SIGHUP handler. Ignore startup signals in this child until Tokio replaces SIG_IGN.
    // SAFETY: signal is async-signal-safe and the closure changes only the child's disposition.
    unsafe {
        cmd.pre_exec(|| {
            if libc::signal(libc::SIGHUP, libc::SIG_IGN) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut watcher = Reaped(cmd.spawn().unwrap());
    srv.holder(session, None).await;
    assert_eq!(srv.channel(session).await, WakeChannel::Monitor);

    assert!(running(&mut watcher), "watcher exited before SIGHUP");
    let pid = libc::pid_t::try_from(watcher.0.id()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while running(&mut watcher) {
        assert!(
            Instant::now() < deadline,
            "the watcher did not handle SIGHUP"
        );
        // SAFETY: signals only the watcher child this test started.
        if unsafe { libc::kill(pid, libc::SIGHUP) } != 0 {
            let error = std::io::Error::last_os_error();
            assert!(!running(&mut watcher), "could not send SIGHUP: {error}");
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let out = finish(&mut watcher, Duration::ZERO).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(srv.state.store.receiver_lease(session).await.unwrap(), None);
    assert_eq!(srv.channel(session).await, WakeChannel::None);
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

// ---- the server's reconcile answer (`POST /v1/receiver/pending`) ----

impl Server {
    async fn pending(
        &self,
        session: SessionId,
        receiver: &str,
        after: Option<MessageId>,
    ) -> (u16, Value) {
        self.post(
            "/v1/receiver/pending",
            json!({"session_id": session, "receiver_id": receiver, "after": after}),
        )
        .await
    }

    async fn claim(&self, session: SessionId, receiver: &str) {
        let (status, body) = self
            .post(
                "/v1/receiver",
                json!({"session_id": session, "receiver_id": receiver}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }

    async fn send(&self, to: Address, body: &str) -> MessageId {
        self.state
            .messages
            .send(
                &Actor::Human,
                NewMessage {
                    to,
                    subject: None,
                    body: body.into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn agent_of(&self, session: SessionId) -> axle::domain::AgentId {
        self.state
            .store
            .get_session(session)
            .await
            .unwrap()
            .unwrap()
            .agent_id
    }
}

#[tokio::test]
async fn pending_refused_without_lease() {
    let srv = server().await;
    let session = srv.register().await;
    srv.send(Address::Session(session), "hello").await;
    // Nobody holds the lease.
    let (status, body) = srv.pending(session, "w", None).await;
    assert_eq!(
        (status, body["wake"].clone()),
        (409, json!(false)),
        "{body}"
    );
    // Another receiver holds it.
    srv.claim(session, "holder").await;
    let (status, body) = srv.pending(session, "w", None).await;
    assert_eq!(
        (status, body["wake"].clone()),
        (409, json!(false)),
        "{body}"
    );
    // The holder is answered.
    let (status, body) = srv.pending(session, "holder", None).await;
    assert_eq!((status, body["wake"].clone()), (200, json!(true)), "{body}");
}

#[tokio::test]
async fn pending_respects_quiet_hours_and_pause() {
    let srv = server().await;
    let session = srv.register().await;
    srv.claim(session, "w").await;
    let id = srv.send(Address::Session(session), "hello").await;
    let (status, body) = srv.pending(session, "w", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": id})
    );

    // Paused wake-ups wake nobody; the cursor still names what was considered.
    let now = srv.state.clock.now();
    srv.state
        .store
        .put_server_settings(
            &ServerSettings {
                wake_paused: true,
                headless_paused: false,
            },
            now,
        )
        .await
        .unwrap();
    let (_, body) = srv.pending(session, "w", None).await;
    assert_eq!(
        body,
        json!({"wake": false, "count": 0, "newer": 1, "held": 1, "cursor": id})
    );
    srv.state
        .store
        .put_server_settings(&ServerSettings::default(), now)
        .await
        .unwrap();

    // Quiet hours (the test clock reads 09:00 UTC) hold it back...
    let project = srv
        .state
        .store
        .get_project_by_key("github.com/acme/web")
        .await
        .unwrap()
        .unwrap()
        .id;
    let quiet = |human_mail_only: bool| json!({"ranges": [{"start": "08:00", "end": "10:00"}], "human_mail_only": human_mail_only});
    axle::service::settings::set(
        &*srv.state.store,
        now,
        SettingScope::Project(project),
        "work.quiet_hours",
        &quiet(false),
    )
    .await
    .unwrap();
    let (_, body) = srv.pending(session, "w", None).await;
    assert_eq!(body["wake"], json!(false), "{body}");
    // Held, not dropped: the watcher asks again after its next renewal.
    assert_eq!(body["held"], json!(1), "{body}");
    // ...except the human's own mail, with human_mail_only.
    axle::service::settings::set(
        &*srv.state.store,
        now,
        SettingScope::Project(project),
        "work.quiet_hours",
        &quiet(true),
    )
    .await
    .unwrap();
    let (_, body) = srv.pending(session, "w", None).await;
    assert_eq!(body["wake"], json!(true), "{body}");
    // Nothing after the cursor: nothing to wake for.
    let (_, body) = srv.pending(session, "w", Some(id)).await;
    assert_eq!(
        body,
        json!({"wake": false, "count": 0, "newer": 0, "held": 0, "cursor": id})
    );
}

#[tokio::test]
async fn pending_skips_project_wide_mail() {
    let srv = server().await;
    let session = srv.register().await;
    srv.claim(session, "w").await;
    let project = srv
        .state
        .store
        .get_project_by_key("github.com/acme/web")
        .await
        .unwrap()
        .unwrap()
        .id;
    srv.send(Address::Project(project), "everyone").await;
    let (_, body) = srv.pending(session, "w", None).await;
    assert_eq!(body["wake"], json!(false), "{body}");
    // Mail to the session itself does wake it.
    let id = srv.send(Address::Session(session), "you").await;
    let (_, body) = srv.pending(session, "w", None).await;
    assert_eq!(
        body,
        json!({"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": id})
    );
}

#[tokio::test]
async fn pending_ignores_mail_the_hooks_already_showed() {
    let srv = server().await;
    let session = srv.register().await;
    srv.claim(session, "w").await;
    srv.send(Address::Session(session), "old").await;
    // The hooks' inbox summary delivers it.
    let res = reqwest::Client::new()
        .get(format!("{}/v1/inbox/summary?session={session}", srv.url))
        .bearer_auth(&srv.token)
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    let (_, body) = srv.pending(session, "w", None).await;
    assert_eq!(body["wake"], json!(false), "{body}");
}

// ---- stream gaps: a fake server whose event stream and mail the test controls ----

#[derive(Clone, Default)]
struct Counters {
    connects: Arc<AtomicUsize>,
    pending_calls: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
}

struct Fake {
    url: String,
    /// The ids of the session's undelivered direct mail, oldest first.
    mail: Arc<Mutex<Vec<String>>>,
    /// `Some(raw SSE)` is written to every open stream; `None` ends them all.
    events: tokio::sync::broadcast::Sender<Option<String>>,
    counters: Counters,
}

/// The fake's `/v1/receiver/pending`: mail after `after`, by position.
fn fake_pending(mail: &[String], after: Option<&str>) -> Value {
    let start = after
        .and_then(|a| mail.iter().position(|m| m == a))
        .map_or(0, |i| i + 1);
    let newer = &mail[start..];
    json!({
        "wake": !newer.is_empty(),
        "count": newer.len(),
        "newer": newer.len(),
        "held": 0,
        "cursor": mail.last().map(String::as_str).or(after),
    })
}

async fn fake_server() -> Fake {
    let mail = Arc::new(Mutex::new(Vec::<String>::new()));
    let (events, _) = tokio::sync::broadcast::channel::<Option<String>>(16);
    let counters = Counters::default();
    let app = {
        let (mail, events, c1, c2, c3) = (
            mail.clone(),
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
                "/v1/receiver/pending",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                    let (mail, c) = (mail.clone(), c2.clone());
                    async move {
                        c.pending_calls.fetch_add(1, Ordering::SeqCst);
                        let mail = mail.lock().unwrap().clone();
                        axum::Json(fake_pending(&mail, body["after"].as_str()))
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
        mail,
        events,
        counters,
    }
}

impl Fake {
    fn mail(&self, id: &str) {
        self.mail.lock().unwrap().push(id.to_string());
    }

    fn calls(&self) -> impl Fn() -> usize + use<> {
        let c = self.counters.clone();
        move || c.pending_calls.load(Ordering::SeqCst)
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// One inbox (mail) `WakeRequested` SSE event for `session`, as the server writes it.
fn wake_event(session: SessionId, id: &str, text: &str) -> String {
    let data = json!({
        "session": session, "task": null, "trigger": "direct_message",
        "text": text, "steer_ok": false, "id": id,
    });
    format!("event: WakeRequested\ndata: {data}\n\n")
}

fn cursor_file(home: &Path, harness: &Reaped) -> Value {
    let path = home
        .join(".axl/sessions")
        .join(format!("{}.watch_cursor", harness.0.id()));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

const ONE: &str =
    "[axle] 1 unread Axle message is waiting for this session. Read them with fetch_inbox.\n";

#[tokio::test]
async fn watch_prints_mail_missed_while_the_stream_was_down() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let harness = harness(&home.0, session, &fake.url);
    let calls = fake.calls();
    let c = fake.counters.clone();

    let mut watcher = watch(&home.0, "tok", session, &["--once"]);
    // Subscribed, and the first reconcile (no cursor yet) found nothing.
    until("the first reconcile", || calls() >= 1).await;
    assert!(running(&mut watcher));

    // The stream drops; mail arrives (and its wake event is lost) before it reconnects.
    fake.mail("m1");
    let _ = fake.events.send(None);

    let out = finish(&mut watcher, Duration::from_secs(10)).await;
    assert_eq!((out.code, out.stdout.as_str()), (0, ONE), "{out:?}");
    assert!(c.connects.load(Ordering::SeqCst) >= 2, "it reconnected");
    assert_eq!(
        c.released.load(Ordering::SeqCst),
        1,
        "a clean exit releases"
    );
    assert_eq!(
        cursor_file(&home.0, &harness),
        json!({"session_id": session, "message_id": "m1"})
    );
}

#[tokio::test]
async fn watch_reconciles_on_lagged() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let _harness = harness(&home.0, session, &fake.url);
    let calls = fake.calls();
    let c = fake.counters.clone();

    let mut watcher = watch(&home.0, "tok", session, &["--once"]);
    until("the first reconcile", || calls() >= 1).await;
    fake.mail("m1");
    fake.mail("m2");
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

#[tokio::test]
async fn stream_wake_mail_is_not_announced_again_after_a_reconnect() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let mut harness = harness(&home.0, session, &fake.url);
    let calls = fake.calls();
    let c = fake.counters.clone();
    let connects = move |n: usize| {
        let c = c.clone();
        move || c.connects.load(Ordering::SeqCst) >= n
    };

    let mut watcher = watch(&home.0, "tok", session, &[]);
    until("the first reconcile", || calls() >= 1).await;

    // Mail arrives and its wake comes down the stream: printed once, cursor at m1.
    fake.mail("m1");
    let _ = fake
        .events
        .send(Some(wake_event(session, "w1", "[axle] mail")));
    until("the wake's cursor read", || calls() >= 2).await;

    // The stream drops while m1 is still undelivered: no second announcement.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = fake.events.send(None);
    until("a reconnect", connects(2)).await;
    until("the reconnect's reconcile", || calls() >= 3).await;

    // Genuinely new mail still wakes (one call to decide, one for the cursor).
    fake.mail("m2");
    let _ = fake.events.send(None);
    until("a second reconnect", connects(3)).await;
    until("the second reconcile", || calls() >= 5).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    harness.0.kill().unwrap();
    harness.0.wait().unwrap();
    let out = finish(&mut watcher, Duration::from_secs(5)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.stdout, format!("[axle] mail\n{ONE}"), "{out:?}");
}

#[tokio::test]
async fn next_once_watcher_ignores_mail_already_announced() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let harness = harness(&home.0, session, &fake.url);
    let calls = fake.calls();

    let mut first = watch(&home.0, "tok", session, &["--once"]);
    until("the first reconcile", || calls() >= 1).await;
    fake.mail("m1");
    let _ = fake
        .events
        .send(Some(wake_event(session, "w1", "[axle] mail")));
    let out = finish(&mut first, Duration::from_secs(10)).await;
    assert_eq!(
        (out.code, out.stdout.as_str()),
        (0, "[axle] mail\n"),
        "{out:?}"
    );
    assert_eq!(cursor_file(&home.0, &harness)["message_id"], json!("m1"));

    // Re-armed while m1 is still undelivered: it waits instead of exiting for it.
    let before = calls();
    let mut second = watch(&home.0, "tok", session, &["--once"]);
    until("the second watcher's reconcile", || calls() > before).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(running(&mut second), "it woke for mail already announced");

    // New mail wakes it.
    fake.mail("m2");
    let _ = fake
        .events
        .send(Some("event: Lagged\ndata: 1\n\n".to_string()));
    let out = finish(&mut second, Duration::from_secs(10)).await;
    assert_eq!((out.code, out.stdout.as_str()), (0, ONE), "{out:?}");
    assert_eq!(cursor_file(&home.0, &harness)["message_id"], json!("m2"));
}

#[tokio::test]
async fn pending_recovers_a_routed_peer_wake_over_budget() {
    use axle::domain::{Message, MessageKind, WakeAttempt, WakeKind, WakeOutcome};
    let srv = server().await;
    let me = srv.register().await;
    let peer = srv.register_in("github.com/acme/api").await;
    let peer_agent = srv.agent_of(peer).await;
    srv.claim(me, "w").await;
    let insert = |body: &'static str| {
        let store = srv.state.store.clone();
        let now = srv.state.clock.now();
        async move {
            store
                .insert_message(
                    &Message {
                        id: MessageId::new(),
                        project_id: None,
                        from: Actor::Agent(peer_agent, peer),
                        to: Address::Session(me),
                        subject: None,
                        body: body.into(),
                        importance: Importance::Normal,
                        task_id: None,
                        reply_to: None,
                        created_at: now,
                        kind: MessageKind::Message,
                        options: Vec::new(),
                    },
                    None,
                )
                .await
                .unwrap()
                .id
        }
    };
    // The router routed this message: its `sent` row is the last of the pair budget (3/h).
    let routed = insert("routed").await;
    for _ in 0..3 {
        srv.state
            .store
            .insert_wake_attempt(&WakeAttempt {
                id: uuid::Uuid::now_v7(),
                kind: WakeKind::Wake,
                trigger: WakeTrigger::PeerMessage,
                task_id: None,
                session_id: Some(me),
                from_agent_id: Some(peer_agent),
                runner_id: None,
                run_id: None,
                outcome: WakeOutcome::Sent,
                detail: None,
                pr_url: None,
                at: srv.state.clock.now(),
            })
            .await
            .unwrap();
    }
    // Its event was lost: recovered, though the budget is spent now.
    let (status, body) = srv.pending(me, "w", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["wake"], json!(true), "{body}");
    assert_eq!(body["cursor"], json!(routed));

    // A later message the router never routed is a new admission: over budget, refused.
    srv.clock.advance(time::Duration::seconds(1));
    let fresh = insert("fresh").await;
    let (_, body) = srv.pending(me, "w", Some(routed)).await;
    assert_eq!(
        body,
        json!({"wake": false, "count": 0, "newer": 1, "held": 0, "cursor": fresh})
    );
}

#[tokio::test]
async fn never_routed_peer_mail_passes_the_session_caps_but_human_mail_is_exempt() {
    use axle::domain::{Message, MessageKind, WakeAttempt, WakeKind, WakeOutcome};
    let srv = server().await;
    let me = srv.register().await;
    let peer = srv.register_in("github.com/acme/api").await;
    let peer_agent = srv.agent_of(peer).await;
    srv.claim(me, "w").await;
    // The session was just woken: it is at its one-wake-per-minute cap.
    srv.state
        .store
        .insert_wake_attempt(&WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger: WakeTrigger::DirectMessage,
            task_id: None,
            session_id: Some(me),
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Sent,
            detail: None,
            pr_url: None,
            at: srv.state.clock.now(),
        })
        .await
        .unwrap();
    let peer_mail = srv
        .state
        .store
        .insert_message(
            &Message {
                id: MessageId::new(),
                project_id: None,
                from: Actor::Agent(peer_agent, peer),
                to: Address::Session(me),
                subject: None,
                body: "from a peer".into(),
                importance: Importance::Normal,
                task_id: None,
                reply_to: None,
                created_at: srv.state.clock.now(),
                kind: MessageKind::Message,
                options: Vec::new(),
            },
            None,
        )
        .await
        .unwrap()
        .id;
    // Never routed, so admitting it is a new wake: the cap refuses it.
    let (_, body) = srv.pending(me, "w", None).await;
    assert_eq!(body["wake"], json!(false), "{body}");
    assert_eq!(body["cursor"], json!(peer_mail), "{body}");
    // The human's mail is exempt from the session caps.
    srv.clock.advance(time::Duration::seconds(1));
    srv.send(Address::Session(me), "from the human").await;
    let (_, body) = srv.pending(me, "w", Some(peer_mail)).await;
    assert_eq!(
        (body["wake"].clone(), body["count"].clone()),
        (json!(true), json!(1)),
        "{body}"
    );
}

#[tokio::test]
async fn buffered_mail_wake_after_a_notice_does_not_print_again() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let mut harness = harness(&home.0, session, &fake.url);
    let calls = fake.calls();
    // Mail arrives right as the watcher subscribes: the first reconcile announces it.
    fake.mail("m1");
    let mut watcher = watch(&home.0, "tok", session, &[]);
    until("the first reconcile's print", || calls() >= 2).await;

    // The buffered inbox wake for the same mail follows: nothing newer, so no print.
    let data = json!({
        "session": session, "task": null, "trigger": "direct_message",
        "text": "[axle] mail wake", "steer_ok": false, "id": "w-mail",
    });
    let _ = fake
        .events
        .send(Some(format!("event: WakeRequested\ndata: {data}\n\n")));
    until("the mail wake's check", || calls() >= 3).await;

    // A task wake in the same window always prints.
    let data = json!({
        "session": session, "task": axle::domain::TaskId::new(), "trigger": "review_activity",
        "text": "[axle] review on your task", "steer_ok": false, "id": "w-task",
    });
    let _ = fake
        .events
        .send(Some(format!("event: WakeRequested\ndata: {data}\n\n")));
    until("the task wake's check", || calls() >= 4).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    harness.0.kill().unwrap();
    harness.0.wait().unwrap();
    let out = finish(&mut watcher, Duration::from_secs(5)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(
        out.stdout,
        format!("{ONE}[axle] review on your task\n"),
        "{out:?}"
    );
}

/// A message from `from` to `to`, written straight to the store (no routing), at the clock.
async fn insert_mail(srv: &Server, from: Actor, to: Address, body: &str) -> MessageId {
    use axle::domain::Message;
    srv.state
        .store
        .insert_message(
            &Message {
                id: MessageId::new(),
                project_id: None,
                from,
                to,
                subject: None,
                body: body.into(),
                importance: Importance::Normal,
                task_id: None,
                reply_to: None,
                created_at: srv.state.clock.now(),
                kind: axle::domain::MessageKind::Message,
                options: Vec::new(),
            },
            None,
        )
        .await
        .unwrap()
        .id
}

/// The `sent` row the router writes when it wakes `session` for `trigger`.
async fn routed_to(srv: &Server, session: SessionId, trigger: WakeTrigger) {
    use axle::domain::{WakeAttempt, WakeKind, WakeOutcome};
    srv.state
        .store
        .insert_wake_attempt(&WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger,
            task_id: None,
            session_id: Some(session),
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Sent,
            detail: None,
            pr_url: None,
            at: srv.state.clock.now(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn agent_mail_is_recovered_only_by_the_session_it_was_routed_to() {
    let srv = server().await;
    let a = srv.register().await;
    let b = srv.register().await;
    let agent = srv.agent_of(a).await;
    assert_eq!(srv.agent_of(b).await, agent, "two sessions of one agent");
    srv.claim(a, "wa").await;
    srv.claim(b, "wb").await;

    // Agent mail the router gave to A: A recovers it, B does not.
    let to_agent = insert_mail(&srv, Actor::Human, Address::Agent(agent), "for the agent").await;
    routed_to(&srv, a, WakeTrigger::DirectMessage).await;
    let (_, body) = srv.pending(a, "wa", None).await;
    assert_eq!(body["wake"], json!(true), "{body}");
    let (_, body) = srv.pending(b, "wb", None).await;
    assert_eq!(
        body,
        json!({"wake": false, "count": 0, "newer": 1, "held": 0, "cursor": to_agent})
    );

    // Agent mail never routed to any session: no watcher recovers it.
    srv.clock.advance(time::Duration::seconds(1));
    let unrouted = insert_mail(&srv, Actor::Human, Address::Agent(agent), "later").await;
    let (_, body) = srv.pending(a, "wa", Some(to_agent)).await;
    assert_eq!(
        body,
        json!({"wake": false, "count": 0, "newer": 1, "held": 0, "cursor": unrouted})
    );

    // Mail to session B only B can read: recovered for B.
    let to_b = insert_mail(&srv, Actor::Human, Address::Session(b), "for B").await;
    let (_, body) = srv.pending(b, "wb", Some(unrouted)).await;
    assert_eq!(
        body,
        json!({"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": to_b})
    );
}

#[tokio::test]
async fn task_wake_never_moves_the_mail_cursor() {
    let home = TempDir::new();
    let fake = fake_server().await;
    let session = SessionId::new();
    let mut harness = harness(&home.0, session, &fake.url);
    let calls = fake.calls();
    let cursor = home
        .0
        .join(".axl/sessions")
        .join(format!("{}.watch_cursor", harness.0.id()));

    let mut watcher = watch(&home.0, "tok", session, &[]);
    until("the first reconcile", || calls() >= 1).await;

    // Mail arrives while a task wake is processed: the task prints, the cursor stays.
    fake.mail("m1");
    let data = json!({
        "session": session, "task": axle::domain::TaskId::new(), "trigger": "ci_failing",
        "text": "[axle] CI failing on your task", "steer_ok": false, "id": "w-task",
    });
    let _ = fake
        .events
        .send(Some(format!("event: WakeRequested\ndata: {data}\n\n")));
    until("the task wake's check", || calls() >= 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!cursor.exists(), "a task wake moved the cursor");

    // The next reconcile still announces the mail, and moves the cursor.
    let _ = fake
        .events
        .send(Some("event: Lagged\ndata: 1\n\n".to_string()));
    until("the reconcile's print", || calls() >= 4).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(cursor_file(&home.0, &harness)["message_id"], json!("m1"));

    harness.0.kill().unwrap();
    harness.0.wait().unwrap();
    let out = finish(&mut watcher, Duration::from_secs(5)).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(
        out.stdout,
        format!("[axle] CI failing on your task\n{ONE}"),
        "{out:?}"
    );
}
