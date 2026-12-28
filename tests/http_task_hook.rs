//! The signed task hook `POST /hooks/task/{hook_id}` and `work.triggers`, end to end through
//! the router.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::delivery::seal;
use axle::domain::{Project, SessionId, Task, TaskStatus};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::settings::SettingScope;
use axle::store::{Store, TaskFilter};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::macros::datetime;
use tower::ServiceExt;

const T0: time::OffsetDateTime = datetime!(2026-12-28 10:00 UTC);
const KEY: &str = "github.com/acme/web";
const SECRET_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

struct App {
    state: AppState,
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    router: Router,
    project: Project,
    path: String,
    secret: String,
    _db: common::TempDb,
}

/// An app whose project has a hook and the rule `bugs`: `action` opened, keyed on
/// `/issue/id`, picking `/issue/title`.
async fn app() -> App {
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_PUBLIC_URL" => Some("https://axle.example.com".into()),
        "AXL_SECRET_KEY" => Some(SECRET_KEY.into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let (tok_id, _) = state.auth.create("ci").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some(KEY.into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: tok_id,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    let (url, secret) = state.delivery.create_hook(&project).await.unwrap();
    let path = url
        .strip_prefix("https://axle.example.com")
        .unwrap()
        .replace("/hooks/delivery/", "/hooks/task/");
    let a = App {
        router: router(state.clone()),
        state,
        store,
        clock,
        project,
        path,
        secret,
        _db: db,
    };
    a.rules(json!({"bugs": {
        "on": "webhook",
        "title": "Bug report",
        "body": "Triage the reported bug.",
        "key": "/issue/id",
        "where": {"/action": "opened"},
        "pick": ["/issue/title"],
    }}))
    .await;
    a
}

impl App {
    async fn rules(&self, rules: Value) {
        axle::service::settings::set(
            &*self.store,
            self.clock.now(),
            SettingScope::Project(self.project.id),
            "work.triggers",
            &rules,
        )
        .await
        .unwrap();
    }

    fn now(&self) -> i64 {
        self.clock.now().unix_timestamp()
    }

    async fn post_raw(
        &self,
        ts: i64,
        secret: &str,
        delivery: &str,
        body: &[u8],
    ) -> (StatusCode, Value) {
        let req = Request::post(&self.path)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-axl-timestamp", ts.to_string())
            .header("x-axl-signature", seal::sign(secret.as_bytes(), ts, body))
            .header("x-axl-delivery", delivery)
            .body(Body::from(body.to_vec()))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, delivery: &str, event: &Value) -> (StatusCode, Value) {
        let body = event.to_string();
        self.post_raw(self.now(), &self.secret.clone(), delivery, body.as_bytes())
            .await
    }

    async fn tasks(&self) -> Vec<Task> {
        self.store
            .list_tasks(&TaskFilter {
                project: Some(self.project.id),
                ..TaskFilter::default()
            })
            .await
            .unwrap()
    }

    async fn thread_len(&self, t: &Task) -> usize {
        self.state.messages.thread(t.id).await.unwrap().len()
    }
}

fn opened(id: u64, title: &str) -> Value {
    json!({"action": "opened", "issue": {"id": id, "title": title}})
}

#[tokio::test]
async fn signed_event_creates_one_framed_plan_first_task() {
    let a = app().await;
    let (status, v) = a.post("d1", &opened(42, "Login <script> is broken")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["outcome"], "created");
    let tasks = a.tasks().await;
    assert_eq!(tasks.len(), 1);
    let t = &tasks[0];
    assert_eq!(v["task"], axle::domain::short_id(t.id));
    assert!(t.requires_plan);
    assert_eq!(t.title, "Bug report: 42");
    assert!(
        t.body.starts_with("Triage the reported bug.\n\n"),
        "{}",
        t.body
    );
    let inside = t
        .body
        .split_once("--- begin untrusted event data ---\n")
        .unwrap()
        .1;
    assert!(
        inside.starts_with(
            "> /issue/title: Login &lt;script&gt; is broken\n--- end untrusted event data ---"
        ),
        "{}",
        t.body
    );
    let refs = a.store.list_external_refs_for_task(t.id).await.unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].source, "trigger");
    assert!(refs[0].host.starts_with(&format!("{}/bugs/", a.project.id)));
    assert_eq!(refs[0].external_id, "0");
    let source = axle::service::task_sources::import_source(t, &refs);
    assert_eq!(source.as_deref(), Some("trigger"));
}

#[tokio::test]
async fn same_key_folds_into_the_open_task() {
    let a = app().await;
    let (status, _) = a.post("d1", &opened(42, "first")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let t = a.tasks().await.remove(0);
    let before = a.thread_len(&t).await;
    let (status, v) = a.post("d2", &opened(42, "second <b>")).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["outcome"], "folded");
    assert_eq!(a.tasks().await.len(), 1);
    let thread = a.state.messages.thread(t.id).await.unwrap();
    assert_eq!(thread.len(), before + 1);
    let post = thread.last().unwrap();
    assert!(
        post.body
            .contains("--- begin untrusted event data ---\n> /issue/title: second &lt;b&gt;\n"),
        "{}",
        post.body
    );
    // A different key is a task of its own.
    let (status, v) = a.post("d3", &opened(43, "other")).await;
    assert_eq!(
        (status, v["outcome"].as_str()),
        (StatusCode::ACCEPTED, Some("created"))
    );
    assert_eq!(a.tasks().await.len(), 2);
}

#[tokio::test]
async fn bad_signature_stale_timestamp_and_replay_create_nothing() {
    let a = app().await;
    let body = opened(42, "x").to_string();
    let (status, v) = a
        .post_raw(a.now(), "wrong-secret", "d1", body.as_bytes())
        .await;
    assert_eq!((status, v), (StatusCode::UNAUTHORIZED, Value::Null));
    let (status, v) = a
        .post_raw(a.now() - 301, &a.secret, "d2", body.as_bytes())
        .await;
    assert_eq!((status, v), (StatusCode::UNAUTHORIZED, Value::Null));
    assert!(a.tasks().await.is_empty());
    let (status, _) = a.post("d3", &opened(42, "x")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let t = a.tasks().await.remove(0);
    let thread = a.thread_len(&t).await;
    // The same delivery id again, even for another key, is a replay.
    let (status, _) = a.post("d3", &opened(42, "x")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = a.post("d3", &opened(99, "y")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(a.tasks().await.len(), 1);
    assert_eq!(a.thread_len(&t).await, thread);
    // No delivery id at all is refused like a bad signature.
    let req = Request::post(&a.path)
        .header("x-axl-timestamp", a.now().to_string())
        .header(
            "x-axl-signature",
            seal::sign(a.secret.as_bytes(), a.now(), body.as_bytes()),
        )
        .body(Body::from(body.clone()))
        .unwrap();
    let res = a.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    // An unknown hook is 404.
    let req = Request::post("/hooks/task/0123456789abcdef0123456789abcdef")
        .body(Body::from(body))
        .unwrap();
    let res = a.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_event_no_rule_matches_is_ignored() {
    let a = app().await;
    let (status, v) = a
        .post("d1", &json!({"action": "closed", "issue": {"id": 1}}))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(v, json!({"outcome": "ignored"}));
    // A missing key is no match either.
    let (status, v) = a.post("d2", &json!({"action": "opened"})).await;
    assert_eq!(
        (status, v["outcome"].as_str()),
        (StatusCode::ACCEPTED, Some("ignored"))
    );
    assert!(a.tasks().await.is_empty());
}

#[tokio::test]
async fn a_closed_task_makes_the_next_event_open_a_new_one() {
    let a = app().await;
    a.post("d1", &opened(42, "first")).await;
    let first = a.tasks().await.remove(0);
    a.state
        .tasks
        .cancel(axle::service::tasks::Caller::Human, first.id)
        .await
        .unwrap();
    let (status, v) = a.post("d2", &opened(42, "again")).await;
    assert_eq!(
        (status, v["outcome"].as_str()),
        (StatusCode::ACCEPTED, Some("created")),
        "{v}"
    );
    let tasks = a.tasks().await;
    assert_eq!(tasks.len(), 2);
    let second = tasks.iter().find(|t| t.id != first.id).unwrap();
    assert_eq!(second.status, TaskStatus::Open);
    let refs = a
        .store
        .list_external_refs_for_task(second.id)
        .await
        .unwrap();
    // The new ref names the task it follows.
    assert_eq!(refs[0].external_id, first.id.to_string());
}

#[tokio::test]
async fn the_hourly_cap_creates_nothing_past_ten() {
    let a = app().await;
    for i in 0..10 {
        let (status, _) = a.post(&format!("d{i}"), &opened(i, "x")).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let (status, v) = a.post("d10", &opened(10, "x")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(a.tasks().await.len(), 10);
    // Folding into an open task is still allowed.
    let (status, _) = a.post("d11", &opened(3, "x")).await;
    assert_eq!(status, StatusCode::OK);
    // An hour later there is room again, and the capped delivery can be retried.
    a.clock.advance(time::Duration::minutes(61));
    let (status, v) = a.post("d10", &opened(10, "x")).await;
    assert_eq!(
        (status, v["outcome"].as_str()),
        (StatusCode::ACCEPTED, Some("created")),
        "{v}"
    );
}

#[tokio::test]
async fn a_body_over_64_kb_is_413() {
    let a = app().await;
    let big = opened(1, &"x".repeat(64 * 1024)).to_string();
    let (status, _) = a.post_raw(a.now(), &a.secret, "d1", big.as_bytes()).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    // Bigger than the delivery hook's 16 KB is fine here.
    let (status, _) = a.post("d2", &opened(1, &"x".repeat(20 * 1024))).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(a.tasks().await.len(), 1);
}

#[tokio::test]
async fn concurrent_events_at_nine_create_only_the_tenth() {
    let a = app().await;
    for i in 0..9 {
        let (status, _) = a.post(&format!("d{i}"), &opened(i, "x")).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let events: Vec<(String, Value)> = (100..105)
        .map(|i| (format!("c{i}"), opened(i, "x")))
        .collect();
    let results = futures_util::future::join_all(events.iter().map(|(id, e)| a.post(id, e))).await;
    let created = results
        .iter()
        .filter(|(s, _)| *s == StatusCode::ACCEPTED)
        .count();
    assert_eq!(created, 1, "{results:?}");
    assert!(
        results
            .iter()
            .all(|(s, _)| matches!(*s, StatusCode::ACCEPTED | StatusCode::TOO_MANY_REQUESTS))
    );
    assert_eq!(a.tasks().await.len(), 10);
}
