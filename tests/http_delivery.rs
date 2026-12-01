//! `POST /v1/delivery/report` (agent token) and the signed webhook
//! `POST /hooks/delivery/{hook_id}`, end to end through the router.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::seal;
use axle::domain::{
    DeliveryStage, Project, SessionId, SignalOutcome, SignalSource, Task, TaskStatus,
};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask};
use axle::store::Store;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::macros::datetime;
use tower::ServiceExt;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const KEY: &str = "gitlab.example.com/acme/web";
const SECRET_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

struct App {
    state: AppState,
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    router: Router,
    token: String,
    owner: Resolved,
    project: Project,
    _db: common::TempDb,
}

async fn app_with(secret_key: Option<&str>) -> App {
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let secret_key = secret_key.map(str::to_string);
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_PUBLIC_URL" => Some("https://axle.example.com".into()),
        "AXL_SECRET_KEY" => secret_key.clone(),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let (tok_id, token) = state.auth.create("ci").await.unwrap();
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
    state
        .delivery
        .set_stages(&project, DeliveryStage::ALL.to_vec())
        .await
        .unwrap();
    App {
        router: router(state.clone()),
        state,
        store,
        clock,
        token,
        owner,
        project,
        _db: db,
    }
}

async fn app() -> App {
    app_with(Some(SECRET_KEY)).await
}

impl App {
    /// A task with a link-only PR, completed into `delivering` (In PR).
    async fn delivering(&self, n: u32) -> Task {
        let t = self
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.state.tasks.claim(&self.owner, t.id).await.unwrap();
        self.state
            .delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://{KEY}/-/merge_requests/{n}"),
            )
            .await
            .unwrap();
        self.state
            .tasks
            .complete(
                &self.owner,
                t.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        self.get(&t).await
    }

    async fn get(&self, t: &Task) -> Task {
        self.store.get_task(t.id).await.unwrap().unwrap()
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, Vec<u8>) {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, body)
    }

    async fn report(&self, token: Option<&str>, body: &Value) -> (StatusCode, Value) {
        let mut req =
            Request::post("/v1/delivery/report").header(header::CONTENT_TYPE, "application/json");
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let (status, bytes) = self
            .send(req.body(Body::from(body.to_string())).unwrap())
            .await;
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v)
    }
}

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

#[tokio::test]
async fn report_with_agent_token() {
    let a = app().await;
    let t = a.delivering(1).await;
    let (status, v) = a
        .report(
            Some(&a.token),
            &json!({
                "kind": "released",
                "version": "v1.4.2",
                "tasks": [axle::domain::short_id(t.id)],
                "project": KEY,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["message"], "released v1.4.2: 1 tasks moved to Released");
    assert_eq!(v["outcome"], "applied");
    assert_eq!(v["matched"], 1);
    assert_eq!(
        a.get(&t).await.delivery_stage,
        Some(DeliveryStage::Released)
    );
    let log = a.store.recent_signals(a.project.id, 1).await.unwrap();
    assert_eq!(log[0].source, SignalSource::Cli);
}

#[tokio::test]
async fn report_needs_token() {
    let a = app().await;
    let body = json!({ "kind": "released", "version": "v1", "project": KEY });
    let (status, _) = a.report(None, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = a.report(Some("axl_not_a_token"), &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn report_bad_field_400() {
    let a = app().await;
    let (status, v) = a
        .report(
            Some(&a.token),
            &json!({ "kind": "released", "version": "v1 4", "project": KEY }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().starts_with("version "), "{v}");
    let (status, v) = a
        .report(
            Some(&a.token),
            &json!({ "kind": "deployed", "version": "v1", "project": KEY }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"], "environment is required for a deploy");
    let (status, v) = a
        .report(
            Some(&a.token),
            &json!({ "kind": "released", "version": "v1" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"], "project is required");
    let (status, v) = a
        .report(
            Some(&a.token),
            &json!({ "kind": "released", "version": "v1", "project": KEY, "extra": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("extra"), "{v}");
}

#[tokio::test]
async fn report_unknown_project_400() {
    let a = app().await;
    let (status, v) = a
        .report(
            Some(&a.token),
            &json!({ "kind": "released", "version": "v1", "project": "github.com/no/such" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"], "unknown project github.com/no/such");
}

#[tokio::test]
async fn report_delivery_id_is_kept() {
    let a = app().await;
    let t = a.delivering(1).await;
    let body = json!({
        "kind": "released",
        "version": "v2",
        "tasks": [t.id.to_string()],
        "project": KEY,
    });
    let req = || {
        Request::post("/v1/delivery/report")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {}", a.token))
            .header("x-axl-delivery", "run-7")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let (status, _) = a.send(req()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, bytes) = a.send(req()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(json_of(&bytes)["outcome"], "duplicate");
    let _ = (
        SignalOutcome::Duplicate,
        TaskStatus::Done,
        seal::fingerprint("x"),
        &a.clock,
    );
}

/// A webhook for the app's project: `(hook path, secret)`.
async fn hook(a: &App) -> (String, String) {
    let (url, secret) = a.state.delivery.create_hook(&a.project).await.unwrap();
    let path = url
        .strip_prefix("https://axle.example.com")
        .unwrap()
        .to_string();
    (path, secret)
}

fn signed(path: &str, secret: &str, ts: i64, body: &[u8], delivery: Option<&str>) -> Request<Body> {
    let mut req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-axl-timestamp", ts.to_string())
        .header("x-axl-signature", seal::sign(secret.as_bytes(), ts, body));
    if let Some(d) = delivery {
        req = req.header("x-axl-delivery", d);
    }
    req.body(Body::from(body.to_vec())).unwrap()
}

fn now(a: &App) -> i64 {
    use axle::clock::Clock;
    a.clock.now().unix_timestamp()
}

fn release_body(t: &Task) -> Vec<u8> {
    json!({ "kind": "released", "version": "v1.4.2", "tasks": [t.id.to_string()] })
        .to_string()
        .into_bytes()
}

#[tokio::test]
async fn signed_release_accepted() {
    let a = app().await;
    let t = a.delivering(1).await;
    let (path, secret) = hook(&a).await;
    let (status, bytes) = a
        .send(signed(&path, &secret, now(&a), &release_body(&t), None))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let v = json_of(&bytes);
    assert_eq!(v["message"], "released v1.4.2: 1 tasks moved to Released");
    assert_eq!(v["matched"], 1);
    assert_eq!(
        a.get(&t).await.delivery_stage,
        Some(DeliveryStage::Released)
    );
    let log = a.store.recent_signals(a.project.id, 1).await.unwrap();
    assert_eq!(log[0].source, SignalSource::Webhook);
    // A deploy through the same hook.
    let deploy = json!({ "kind": "deployed", "version": "v1.4.2", "environment": "production" });
    let (status, bytes) = a
        .send(signed(
            &path,
            &secret,
            now(&a),
            deploy.to_string().as_bytes(),
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        json_of(&bytes)["message"],
        "deployed production v1.4.2: 1 tasks moved to Deployed"
    );
    // The webhook names its project by URL; a `project` field is refused.
    let with_project = json!({ "kind": "released", "version": "v2", "project": KEY });
    let (status, bytes) = a
        .send(signed(
            &path,
            &secret,
            now(&a),
            with_project.to_string().as_bytes(),
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        json_of(&bytes)["error"]
            .as_str()
            .unwrap()
            .contains("project")
    );
}

#[tokio::test]
async fn signature_over_raw_body() {
    let a = app().await;
    let t = a.delivering(1).await;
    let (path, secret) = hook(&a).await;
    // Pretty-printed with a trailing newline: verified over the bytes as sent.
    let body = format!(
        "{{\n  \"kind\" : \"released\",\n  \"version\": \"v1\",\n  \"tasks\": [\"{}\"]\n}}\n",
        t.id
    );
    let (status, _) = a
        .send(signed(&path, &secret, now(&a), body.as_bytes(), None))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn bad_signature_401_no_detail() {
    let a = app().await;
    let t = a.delivering(1).await;
    let (path, _secret) = hook(&a).await;
    let body = release_body(&t);
    let (status, bytes) = a
        .send(signed(&path, "axd_wrong", now(&a), &body, None))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(bytes.is_empty());
    // Missing or garbled headers are the same 401.
    let bare = Request::post(&path).body(Body::from(body.clone())).unwrap();
    let (status, bytes) = a.send(bare).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(bytes.is_empty());
    let garbled = Request::post(&path)
        .header("x-axl-timestamp", "soon")
        .header("x-axl-signature", "sha256=00")
        .body(Body::from(body))
        .unwrap();
    assert_eq!(a.send(garbled).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(a.get(&t).await.delivery_stage, Some(DeliveryStage::InPr));
}

#[tokio::test]
async fn stale_and_future_timestamp_401() {
    let a = app().await;
    let t = a.delivering(1).await;
    let (path, secret) = hook(&a).await;
    let body = json!({ "kind": "released", "version": "v1", "tasks": [t.id.to_string()] })
        .to_string()
        .into_bytes();
    for off in [-301, 301] {
        let (status, bytes) = a
            .send(signed(&path, &secret, now(&a) + off, &body, None))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{off}");
        assert!(bytes.is_empty());
    }
    for off in [-300, 300] {
        let (status, _) = a
            .send(signed(&path, &secret, now(&a) + off, &body, None))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{off}");
    }
}

#[tokio::test]
async fn replay_is_409() {
    let a = app().await;
    let t = a.delivering(1).await;
    let (path, secret) = hook(&a).await;
    let body = release_body(&t);
    let first = a
        .send(signed(&path, &secret, now(&a), &body, Some("job-41")))
        .await;
    assert_eq!(first.0, StatusCode::ACCEPTED);
    let (status, _) = a
        .send(signed(&path, &secret, now(&a), &body, Some("job-41")))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let log = a.store.recent_signals(a.project.id, 5).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|s| s.outcome == SignalOutcome::Applied)
            .count(),
        1
    );
}

#[tokio::test]
async fn oversize_413() {
    let a = app().await;
    let (path, secret) = hook(&a).await;
    let body = format!(
        "{{\"kind\":\"released\",\"version\":\"v1\",\"url\":\"https://x.y/{}\"}}",
        "a".repeat(16 * 1024)
    );
    let (status, _) = a
        .send(signed(&path, &secret, now(&a), body.as_bytes(), None))
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn rate_limit_429() {
    let a = app().await;
    let (path, secret) = hook(&a).await;
    let body = br#"{"kind":"released","version":"v1"}"#;
    for i in 0..60 {
        let (status, _) = a.send(signed(&path, &secret, now(&a), body, None)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "request {i}");
    }
    let (status, _) = a.send(signed(&path, &secret, now(&a), body, None)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn disabled_without_secret_key_404() {
    // A hook created while the key was set stops answering once the server runs without it.
    let keyed = app().await;
    let (path, secret) = hook(&keyed).await;
    let bare = app_with(None).await;
    let hook_id = path.rsplit('/').next().unwrap();
    let row = keyed.store.hook_by_id(hook_id).await.unwrap().unwrap();
    bare.store
        .put_hook(&axle::store::DeliveryHook {
            project_id: bare.project.id,
            ..row
        })
        .await
        .unwrap();
    let body = br#"{"kind":"released","version":"v1"}"#;
    let (status, bytes) = bare
        .send(signed(&path, &secret, now(&bare), body, None))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(bytes.is_empty());
}

#[tokio::test]
async fn unknown_hook_404() {
    let a = app().await;
    let body = br#"{"kind":"released","version":"v1"}"#;
    for path in [
        "/hooks/delivery/0123456789abcdef0123456789abcdef",
        "/hooks/delivery/not-a-hook",
    ] {
        let (status, bytes) = a.send(signed(path, "axd_x", now(&a), body, None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(bytes.is_empty());
    }
}
