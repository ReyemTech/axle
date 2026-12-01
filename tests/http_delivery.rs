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
