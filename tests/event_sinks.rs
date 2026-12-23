//! Outbound event webhooks (`service::event_sinks`): delivery order, retry and switch-off,
//! signing, and what never leaves, against a fake sink on loopback (the egress guard, which
//! refuses loopback, is swapped for a connector that only rewrites the URL, as in
//! `engine_registry_remote`). The last test keeps the real guard.

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axle::clock::{Clock, TestClock};
use axle::delivery::seal::{self, SecretKey};
use axle::domain::{
    Address, MessageId, ProjectId, RequestState, TaskEventKind, TaskId, TaskStatus, short_id,
};
use axle::events::Event;
use axle::service::event_sinks::{EventSinkService, MAX_FAILURES};
use axle::service::registry::remote::Remote;
use axle::store::{ConfigSnapshotWrite, ExtensionApprovalWrite, ExtensionRegistryWrite, Store};
use serde_json::{Value, json};
use time::Duration;
use time::macros::datetime;
use uuid::Uuid;

const T0: time::OffsetDateTime = datetime!(2026-12-23 1:00 UTC);
const SECRET: &[u8] = b"axd_test_sink_secret";

fn index(source: &str, host: &str) -> String {
    format!(
        r#"version = 1
[[extension]]
name = "acme.hook"
version = "1"
kind = "event-sink"
source = "{source}"
permissions = ["net:{host}"]
events = ["task.changed", "request.created"]
"#
    )
}

/// One received request: headers (lower-case names) and body.
type Seen = Arc<Mutex<Vec<(HashMap<String, String>, String)>>>;

/// A fake sink answering the next status of its queue (then 200).
async fn sink() -> (String, Seen, Arc<Mutex<Vec<u16>>>) {
    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    let seen: Seen = Arc::default();
    let statuses: Arc<Mutex<Vec<u16>>> = Arc::default();
    let (log, queue) = (seen.clone(), statuses.clone());
    let app = axum::Router::new().fallback(move |headers: HeaderMap, body: Bytes| {
        let (log, queue) = (log.clone(), queue.clone());
        async move {
            let h = headers
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
                .collect();
            log.lock()
                .unwrap()
                .push((h, String::from_utf8_lossy(&body).into()));
            let mut q = queue.lock().unwrap();
            let code = if q.is_empty() { 200 } else { q.remove(0) };
            StatusCode::from_u16(code).unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    (base, seen, statuses)
}

fn key() -> SecretKey {
    use base64::Engine;
    SecretKey::from_base64(&base64::engine::general_purpose::STANDARD.encode([7u8; 32])).unwrap()
}

struct Harness {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    svc: EventSinkService,
    seen: Seen,
    statuses: Arc<Mutex<Vec<u16>>>,
    project: ProjectId,
    registry: Uuid,
    checksum: String,
    _db: common::TempDb,
}

impl Harness {
    async fn new() -> Self {
        let (base, seen, statuses) = sink().await;
        let base = base.clone();
        let connector: axle::service::mcp_proxy::Connector =
            Arc::new(move |source: String, _permissions| {
                let url = source.replace("https://hooks.acme.dev", &base);
                Box::pin(async move { Ok((reqwest::Client::new(), url)) })
            });
        Self::build(
            index("https://hooks.acme.dev/axle", "hooks.acme.dev"),
            Some(connector),
            seen,
            statuses,
        )
        .await
    }

    async fn build(
        index: String,
        connector: Option<axle::service::mcp_proxy::Connector>,
        seen: Seen,
        statuses: Arc<Mutex<Vec<u16>>>,
    ) -> Self {
        let (store, db) = common::sqlite_store().await;
        let clock = Arc::new(TestClock::new(T0));
        let remote = Arc::new(match connector {
            Some(c) => Remote::with_connector(store.clone(), clock.clone(), Some(key()), c),
            None => Remote::new(store.clone(), clock.clone(), Some(key())),
        });
        let project = store
            .upsert_project("github.com/acme/web", "web", T0)
            .await
            .unwrap()
            .id;
        let entries = axle::service::registry::parse_index(index.as_bytes()).unwrap();
        let registry = store
            .put_extension_registry(&ExtensionRegistryWrite {
                id: Uuid::new_v4(),
                forge: "github".into(),
                host: "github.com".into(),
                repo: "acme/sinks".into(),
                commit_sha: Some("c1".into()),
                rev: None,
                state: "active".into(),
                now: T0,
            })
            .await
            .unwrap();
        store
            .put_config_snapshot(&ConfigSnapshotWrite {
                id: Uuid::new_v4(),
                project_id: None,
                source_id: Some(registry.id),
                commit_sha: "c1".into(),
                path: "axle-registry.toml".into(),
                blob_sha: None,
                parsed_json: Some(json!({ "entries": entries })),
                errors: json!([]),
                state: "valid".into(),
                created_at: T0,
            })
            .await
            .unwrap();
        store
            .set_registry_secret(registry.id, &seal::seal(&key(), SECRET), T0)
            .await
            .unwrap();
        let h = Self {
            svc: EventSinkService::new(store.clone(), clock.clone(), remote, "scope-1".into()),
            store,
            clock,
            seen,
            statuses,
            project,
            registry: registry.id,
            checksum: entries[0].checksum.clone(),
            _db: db,
        };
        h.approve("enabled", &h.checksum.clone()).await;
        h
    }

    async fn approve(&self, state: &str, checksum: &str) {
        self.store
            .put_extension_approval(&ExtensionApprovalWrite {
                project_id: self.project.as_uuid(),
                registry_id: self.registry,
                name: "acme.hook".into(),
                version: "1".into(),
                checksum: checksum.into(),
                permissions: json!(["net:hooks.acme.dev"]),
                mode: "live".into(),
                state: state.into(),
                now: self.clock.now(),
                clears_pin: true,
            })
            .await
            .unwrap();
    }

    async fn emit(&self, event: Event) -> i64 {
        self.emit_at(event, self.clock.now()).await
    }

    async fn emit_at(&self, event: Event, at: time::OffsetDateTime) -> i64 {
        let project = event.project_id();
        self.store
            .insert_outbox(
                event.name(),
                project,
                &serde_json::to_value(&event).unwrap(),
                at,
            )
            .await
            .unwrap()
    }

    fn task(&self, task: TaskId) -> Event {
        Event::TaskChanged {
            id: task,
            project_id: self.project,
            status: TaskStatus::Review,
            kind: TaskEventKind::Review,
            audience: None,
        }
    }

    async fn tick(&self) -> usize {
        self.svc.tick().await.unwrap()
    }

    fn bodies(&self) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b)| serde_json::from_str(b).unwrap())
            .collect()
    }

    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn fail_next(&self, n: usize) {
        self.statuses.lock().unwrap().extend(vec![500; n]);
    }

    async fn sink_row(&self) -> axle::store::EventSink {
        self.store.event_sinks().await.unwrap().remove(0)
    }

    async fn approval_state(&self) -> String {
        self.store
            .extension_approvals(self.project.as_uuid())
            .await
            .unwrap()
            .remove(0)
            .state
    }
}

#[tokio::test]
async fn delivers_in_order() {
    let h = Harness::new().await;
    assert_eq!(h.tick().await, 0);
    let tasks = [TaskId::new(), TaskId::new(), TaskId::new()];
    for t in tasks {
        h.emit(h.task(t)).await;
    }
    assert_eq!(h.tick().await, 3);
    let sent: Vec<String> = h
        .bodies()
        .iter()
        .map(|b| b["data"]["task"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(sent, tasks.map(short_id));
    let b = &h.bodies()[0];
    assert_eq!(b["schema"], "axle.event/1");
    assert_eq!(b["type"], "task.changed");
    assert_eq!(b["project"], "github.com/acme/web");
    assert_eq!(b["occurred_at"], "2026-12-23T01:00:00Z");
    // Nothing is sent twice.
    assert_eq!(h.tick().await, 0);
    assert_eq!(h.calls(), 3);
}

#[tokio::test]
async fn a_new_sink_gets_no_history_but_nothing_since_its_approval_is_missed() {
    let h = Harness::new().await;
    // Before the approval (at T0): never sent.
    h.emit_at(h.task(TaskId::new()), T0 - Duration::minutes(1))
        .await;
    // After it, before any worker ran: sent on the first pass.
    h.clock.advance(Duration::minutes(5));
    let task = TaskId::new();
    h.emit(h.task(task)).await;
    assert_eq!(h.tick().await, 1);
    assert_eq!(h.bodies()[0]["data"]["task"], short_id(task));
}

#[tokio::test]
async fn an_event_from_before_the_approval_inserted_late_is_never_sent() {
    let h = Harness::new().await;
    h.tick().await;
    // After the cursor by seq, but written before the approval (clock skew, a late insert).
    let late = h
        .emit_at(h.task(TaskId::new()), T0 - Duration::seconds(1))
        .await;
    let task = TaskId::new();
    h.emit(h.task(task)).await;
    assert_eq!(h.tick().await, 1);
    assert_eq!(h.bodies()[0]["data"]["task"], short_id(task));
    assert!(h.sink_row().await.cursor_seq > late);
}

#[tokio::test]
async fn a_failed_event_blocks_the_ones_after_it_and_is_retried_first() {
    let h = Harness::new().await;
    h.tick().await;
    let (a, b) = (TaskId::new(), TaskId::new());
    h.emit(h.task(a)).await;
    h.emit(h.task(b)).await;
    h.fail_next(1);
    assert_eq!(h.tick().await, 0);
    assert_eq!(h.calls(), 1, "the pass stops at the failed event");
    let row = h.sink_row().await;
    assert_eq!(
        (row.failures, row.last_error.as_deref()),
        (1, Some("status"))
    );
    h.clock.advance(Duration::minutes(1));
    assert_eq!(h.tick().await, 2);
    let sent: Vec<Value> = h
        .bodies()
        .iter()
        .map(|b| b["data"]["task"].clone())
        .collect();
    assert_eq!(
        sent,
        [json!(short_id(a)), json!(short_id(a)), json!(short_id(b))]
    );
    assert_eq!(h.sink_row().await.failures, 0);
}

#[tokio::test]
async fn backoff_doubles_and_nothing_is_sent_before_it_is_due() {
    let h = Harness::new().await;
    h.tick().await;
    h.emit(h.task(TaskId::new())).await;
    h.fail_next(2);
    h.tick().await; // fails: next in 1 minute
    h.clock.advance(Duration::seconds(59));
    h.tick().await;
    assert_eq!(h.calls(), 1);
    h.clock.advance(Duration::seconds(1));
    h.tick().await; // fails again: next in 2 minutes
    assert_eq!(h.calls(), 2);
    h.clock.advance(Duration::seconds(119));
    h.tick().await;
    assert_eq!(h.calls(), 2);
    h.clock.advance(Duration::seconds(1));
    assert_eq!(h.tick().await, 1);
}

#[tokio::test]
async fn ten_failures_stop_the_sink_and_approve_again_resumes_from_the_cursor() {
    let h = Harness::new().await;
    h.tick().await;
    let task = TaskId::new();
    h.emit(h.task(task)).await;
    h.fail_next(MAX_FAILURES as usize);
    for _ in 0..MAX_FAILURES {
        h.tick().await;
        h.clock.advance(Duration::hours(1));
    }
    assert_eq!(h.calls(), MAX_FAILURES as usize);
    assert_eq!(h.approval_state().await, "stopped");
    let audit = h.store.extension_audit(50).await.unwrap();
    let stopped: Vec<_> = audit
        .iter()
        .filter(|a| a.action == "extension.stopped")
        .collect();
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].outcome.as_deref(), Some("sink_failed"));
    // State changes only: one row for the start of the streak, none per attempt.
    assert_eq!(
        audit
            .iter()
            .filter(|a| a.action == "extension.sink_failing")
            .count(),
        1
    );
    // Switched off: nothing more is sent.
    h.emit(h.task(TaskId::new())).await;
    h.clock.advance(Duration::hours(1));
    h.tick().await;
    assert_eq!(h.calls(), MAX_FAILURES as usize);

    // "Approve again" continues from the cursor: the failed event first, then the next,
    // though written before this approval (the cutoff is the first approval's).
    h.approve("enabled", &h.checksum.clone()).await;
    assert_eq!(h.tick().await, 2);
    let bodies = h.bodies();
    assert_eq!(
        bodies[MAX_FAILURES as usize]["data"]["task"],
        short_id(task)
    );
    assert_eq!(h.sink_row().await.failures, 0);
}

#[tokio::test]
async fn only_listed_event_types_are_sent() {
    let h = Harness::new().await;
    h.tick().await;
    let task = TaskId::new();
    h.emit(Event::RequestDecided {
        request: task,
        project_id: h.project,
        approved: true,
    })
    .await;
    h.emit(Event::MessageCreated {
        id: MessageId::new(),
        to: Address::Human,
        project_id: Some(h.project),
    })
    .await;
    h.emit(Event::QueueRanked { ranked: task }).await;
    h.emit(Event::RequestCreated {
        request: task,
        project_id: h.project,
        state: RequestState::Queued,
    })
    .await;
    let last = h.emit(h.task(task)).await;
    assert_eq!(h.tick().await, 2);
    let types: Vec<Value> = h.bodies().iter().map(|b| b["type"].clone()).collect();
    assert_eq!(types, [json!("request.created"), json!("task.changed")]);
    assert_eq!(h.sink_row().await.cursor_seq, last);
}

#[tokio::test]
async fn another_projects_events_are_not_sent() {
    let h = Harness::new().await;
    h.tick().await;
    let other = h
        .store
        .upsert_project("github.com/acme/other", "other", T0)
        .await
        .unwrap()
        .id;
    h.emit(Event::TaskChanged {
        id: TaskId::new(),
        project_id: other,
        status: TaskStatus::Done,
        kind: TaskEventKind::Done,
        audience: None,
    })
    .await;
    assert_eq!(h.tick().await, 0);
    assert_eq!(h.calls(), 0);
}

#[tokio::test]
async fn events_older_than_a_day_are_skipped() {
    let h = Harness::new().await;
    h.tick().await;
    h.clock.advance(Duration::hours(30));
    let old = h
        .emit_at(h.task(TaskId::new()), T0 + Duration::hours(5))
        .await;
    h.emit(h.task(TaskId::new())).await;
    assert_eq!(h.tick().await, 1);
    assert!(h.sink_row().await.cursor_seq > old);
}

#[tokio::test]
async fn disabled_unlisted_or_changed_checksum_sends_nothing() {
    let h = Harness::new().await;
    h.tick().await;
    h.emit(h.task(TaskId::new())).await;
    // Switched off by the owner.
    h.approve("disabled", &h.checksum.clone()).await;
    assert_eq!(h.tick().await, 0);
    // Approved at another checksum than the registry lists.
    h.approve("enabled", "sha256:other").await;
    assert_eq!(h.tick().await, 0);
    // The registry disabled.
    h.approve("enabled", &h.checksum.clone()).await;
    h.store
        .update_extension_registry(h.registry, None, Some("disabled"), T0)
        .await
        .unwrap();
    assert_eq!(h.tick().await, 0);
    assert_eq!(h.calls(), 0);
}

#[tokio::test]
async fn no_secret_sends_nothing_and_keeps_the_cursor() {
    let (_, seen, statuses) = sink().await;
    let h = Harness::build(
        index("https://hooks.acme.dev/axle", "hooks.acme.dev"),
        Some(Arc::new(|_: String, _| {
            Box::pin(async { panic!("never called") })
        })),
        seen,
        statuses,
    )
    .await;
    h.tick().await;
    let start = h.sink_row().await.cursor_seq;
    // A secret that cannot be opened under the server key is the same as none.
    h.store
        .set_registry_secret(h.registry, b"not sealed", T0)
        .await
        .unwrap();
    h.emit(h.task(TaskId::new())).await;
    assert_eq!(h.tick().await, 0);
    let row = h.sink_row().await;
    assert_eq!((row.cursor_seq, row.failures), (start, 0));
}

#[tokio::test]
async fn rate_limit_is_not_a_failure() {
    let h = Harness::new().await;
    h.tick().await;
    for _ in 0..65 {
        h.emit(h.task(TaskId::new())).await;
    }
    assert_eq!(h.tick().await, 60);
    let row = h.sink_row().await;
    assert_eq!((row.failures, row.last_error), (0, None));
    h.clock.advance(Duration::minutes(1));
    assert_eq!(h.tick().await, 5);
}

#[tokio::test]
async fn signature_verifies_and_the_delivery_id_is_stable_with_no_axle_header() {
    let h = Harness::new().await;
    h.tick().await;
    let seq = h.emit(h.task(TaskId::new())).await;
    h.fail_next(1);
    h.tick().await;
    h.clock.advance(Duration::minutes(1));
    h.tick().await;
    let calls = h.seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    let id = axle::events_public::event_id("scope-1", seq);
    for (headers, body) in &calls {
        let at: i64 = headers["x-axle-timestamp"].parse().unwrap();
        assert!(seal::verify(
            SECRET,
            at,
            body.as_bytes(),
            &headers["x-axle-signature"]
        ));
        // The same id on every attempt, in the header and the body.
        assert_eq!(headers["x-axle-delivery"], id);
        let b: Value = serde_json::from_str(body).unwrap();
        assert_eq!(b["id"], id);
        assert!(!headers.contains_key("authorization"));
        assert!(
            !headers.keys().any(|k| k.starts_with("x-axl-")),
            "{headers:?}"
        );
    }
}

#[tokio::test]
async fn a_sink_on_a_private_address_is_never_called() {
    let h = Harness::build(
        index("https://localhost/axle", "localhost"),
        None,
        Arc::default(),
        Arc::default(),
    )
    .await;
    h.tick().await;
    h.emit(h.task(TaskId::new())).await;
    assert_eq!(h.tick().await, 0);
    let row = h.sink_row().await;
    assert_eq!(
        (row.failures, row.last_error.as_deref()),
        (1, Some("egress"))
    );
}

#[tokio::test]
async fn a_switch_off_during_a_pass_stops_it_before_the_next_call() {
    // A sink whose first answer switches the approval off, as the owner would mid-pass.
    let (base, seen, statuses) = sink().await;
    type Pending = Option<(Arc<dyn Store>, ExtensionApprovalWrite)>;
    let store_slot: Arc<Mutex<Pending>> = Arc::default();
    let slot = store_slot.clone();
    let connector: axle::service::mcp_proxy::Connector =
        Arc::new(move |source: String, _permissions| {
            let url = source.replace("https://hooks.acme.dev", &base);
            let slot = slot.clone();
            Box::pin(async move {
                let taken = slot.lock().unwrap().take();
                if let Some((store, off)) = taken {
                    // The first call goes out; the switch lands before the second.
                    tokio::spawn(async move { store.put_extension_approval(&off).await });
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Ok((reqwest::Client::new(), url))
            })
        });
    let h = Harness::build(
        index("https://hooks.acme.dev/axle", "hooks.acme.dev"),
        Some(connector),
        seen,
        statuses,
    )
    .await;
    h.tick().await;
    for _ in 0..3 {
        h.emit(h.task(TaskId::new())).await;
    }
    *store_slot.lock().unwrap() = Some((
        h.store.clone(),
        ExtensionApprovalWrite {
            project_id: h.project.as_uuid(),
            registry_id: h.registry,
            name: "acme.hook".into(),
            version: "1".into(),
            checksum: h.checksum.clone(),
            permissions: json!(["net:hooks.acme.dev"]),
            mode: "live".into(),
            state: "disabled".into(),
            now: T0,
            clears_pin: false,
        },
    ));
    assert_eq!(h.tick().await, 1);
    assert_eq!(h.calls(), 1);
}

#[tokio::test]
async fn a_stalled_connection_ends_inside_the_lease_as_a_failure() {
    // The first call takes most of the lease (on the test clock); the second never connects,
    // as a stalled DNS lookup would. The pass gives up when the lease's margin begins.
    let (base, seen, statuses) = sink().await;
    let clock_slot: Arc<Mutex<Option<Arc<TestClock>>>> = Arc::default();
    let slot = clock_slot.clone();
    let connector: axle::service::mcp_proxy::Connector =
        Arc::new(move |source: String, _permissions| {
            let url = source.replace("https://hooks.acme.dev", &base);
            let clock = slot.lock().unwrap().take();
            Box::pin(async move {
                match clock {
                    Some(clock) => clock.advance(Duration::seconds(89)),
                    None => std::future::pending::<()>().await,
                }
                Ok((reqwest::Client::new(), url))
            })
        });
    let h = Harness::build(
        index("https://hooks.acme.dev/axle", "hooks.acme.dev"),
        Some(connector),
        seen,
        statuses,
    )
    .await;
    h.tick().await;
    let first = h.emit(h.task(TaskId::new())).await;
    h.emit(h.task(TaskId::new())).await;
    *clock_slot.lock().unwrap() = Some(h.clock.clone());
    let started = std::time::Instant::now();
    assert_eq!(h.tick().await, 1);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    let row = h.sink_row().await;
    assert_eq!(
        (row.cursor_seq, row.failures, row.last_error.as_deref()),
        (first, 1, Some("timeout"))
    );
}
