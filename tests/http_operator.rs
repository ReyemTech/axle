//! `/v1/operator/*` and operator tokens over HTTP
//! (`docs/superpowers/specs/2026-12-23-public-operator-api-design.md`): which token kind
//! reaches which routes, phone pairing through `/v1/enroll`, the operator device login with
//! the role its approval chose, and revoking an operator token. Then the operator routes
//! (`docs/operator-api.md`): each group as the human through a device, the role matrix,
//! the device's `token_id` on what it writes, and `GET /v1/openapi.json`.

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{EnrollmentPurpose, OperatorRole};
use axle::http::{AppState, router};
use axle::store::sqlite::SqliteStore;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use time::Duration;
use time::macros::datetime;
use tower::ServiceExt;

struct App {
    state: AppState,
    clock: Arc<TestClock>,
    router: Router,
    pool: sqlx::SqlitePool,
}

async fn app() -> App {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    let store = Arc::new(SqliteStore::from_pool(pool.clone()).await.unwrap());
    let clock = Arc::new(TestClock::new(datetime!(2026-12-23 12:00 UTC)));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock.clone(), config);
    App {
        router: router(state.clone()),
        clock,
        state,
        pool,
    }
}

impl App {
    async fn call(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let res = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Pairs a phone as the tokens page does: an operator code redeemed through
    /// `POST /v1/enroll`. The token's plaintext.
    async fn paired(&self, device: &str) -> String {
        let issued = self
            .state
            .enroll
            .issue_code_for("my phone", EnrollmentPurpose::Operator)
            .await
            .unwrap();
        let (status, body) = self
            .call(
                "POST",
                "/v1/enroll",
                None,
                Some(json!({"code": issued.code, "host": device, "purpose": "operator"})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["token"].as_str().unwrap().to_string()
    }
}

#[tokio::test]
async fn token_kinds_reach_their_own_routes() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let (_, agent) = app.state.auth.create("laptop").await.unwrap();

    // The operator device token: its own routes, nothing an agent calls, never MCP.
    let (status, me) = app
        .call("GET", "/v1/operator/me", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["role"], "device");
    assert_eq!(me["label"], "my phone (pixel)");
    assert_eq!(me["scope"]["name"], "default");
    for (method, path) in [
        ("GET", "/v1/tasks"),
        ("GET", "/v1/whoami"),
        ("POST", "/mcp"),
    ] {
        let (status, body) = app.call(method, path, Some(&device), Some(json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        if path != "/mcp" {
            assert_eq!(body["error"], "wrong_token_kind", "{path}");
        }
    }

    // The agent token: refused on the operator routes, its usual answer elsewhere.
    let (status, body) = app.call("GET", "/v1/operator/me", Some(&agent), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "wrong_token_kind");
    let (status, body) = app.call("GET", "/v1/whoami", Some(&agent), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["label"], "laptop");
    // Without a session `/v1/tasks` asks for one: past the kind check, as ever.
    let (status, body) = app.call("GET", "/v1/tasks", Some(&agent), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A device token is not a machine: it is not listed among the machine tokens.
    let machines: Vec<String> = app
        .state
        .auth
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.label)
        .collect();
    assert_eq!(machines, vec!["laptop".to_string()]);

    // It may revoke itself, and is refused from the next request on.
    let (status, body) = app
        .call("POST", "/v1/token/revoke", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = app
        .call("GET", "/v1/operator/me", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_pairing_code_is_redeemed_only_as_an_operator_and_only_once() {
    let app = app().await;
    let issued = app
        .state
        .enroll
        .issue_code_for("tablet", EnrollmentPurpose::Operator)
        .await
        .unwrap();
    // Valid for 5 minutes, not the 15 of a machine code.
    assert_eq!(issued.expires_at - app.clock.now(), Duration::minutes(5));
    for purpose in [None, Some("node")] {
        let (status, body) = app
            .call(
                "POST",
                "/v1/enroll",
                None,
                Some(json!({"code": issued.code, "host": "ipad", "purpose": purpose})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{purpose:?}: {body}");
        assert_eq!(body["error"], "invalid or expired code");
    }
    let enroll = json!({"code": issued.code, "host": "ipad", "purpose": "operator"});
    let (status, body) = app
        .call("POST", "/v1/enroll", None, Some(enroll.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = app.call("POST", "/v1/enroll", None, Some(enroll)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A machine code is not an operator code either.
    let machine = app.state.enroll.issue_code("box").await.unwrap();
    let (status, _) = app
        .call(
            "POST",
            "/v1/enroll",
            None,
            Some(json!({"code": machine.code, "host": "box", "purpose": "operator"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_operator_login_mints_the_role_its_approval_chose() {
    let app = app().await;
    let (status, start) = app
        .call(
            "POST",
            "/v1/login/start",
            None,
            Some(json!({"host": "desk-client", "purpose": "operator"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{start}");
    let device_code = start["device_code"].as_str().unwrap().to_string();
    let found = app
        .state
        .enroll
        .lookup_user_code(start["user_code"].as_str().unwrap())
        .await
        .unwrap()
        .expect("pending");
    assert_eq!(found.purpose, EnrollmentPurpose::Operator);
    assert!(
        app.state
            .enroll
            .decide_as(found.id, true, Some(OperatorRole::Owner))
            .await
            .unwrap()
    );
    app.clock.advance(Duration::seconds(8));
    // A poll of another purpose never collects it.
    let (status, body) = app
        .call(
            "POST",
            "/v1/login/poll",
            None,
            Some(json!({"device_code": device_code})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "authorization_pending");
    app.clock.advance(Duration::seconds(8));
    let (status, body) = app
        .call(
            "POST",
            "/v1/login/poll",
            None,
            Some(json!({"device_code": device_code, "purpose": "operator"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["token"].as_str().unwrap();
    let (status, me) = app.call("GET", "/v1/operator/me", Some(token), None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["role"], "owner");
}

// ---------------------------------------------------------------- the operator routes

use axle::domain::{Eligibility, Importance, SessionId, TaskId, TaskStatus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewRequest, NewTask};

const INFRA: &str = "github.com/acme/platform-infra";
const WEB: &str = "github.com/acme/web-app";

impl App {
    /// An operator token of `role`, through the device login its approval chose.
    async fn operator(&self, host: &str, role: OperatorRole) -> String {
        let (_, start) = self
            .call(
                "POST",
                "/v1/login/start",
                None,
                Some(json!({"host": host, "purpose": "operator"})),
            )
            .await;
        let found = self
            .state
            .enroll
            .lookup_user_code(start["user_code"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(
            self.state
                .enroll
                .decide_as(found.id, true, Some(role))
                .await
                .unwrap()
        );
        self.clock.advance(Duration::seconds(8));
        let (status, body) = self
            .call(
                "POST",
                "/v1/login/poll",
                None,
                Some(json!({"device_code": start["device_code"], "purpose": "operator"})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["token"].as_str().unwrap().to_string()
    }

    /// An agent session in `project`.
    async fn agent(&self, project: &str, host: &str) -> Resolved {
        let (token, _) = self.state.auth.create(host).await.unwrap();
        IdentityService::resolve(
            &*self.state.store,
            &*self.state.clock,
            IdentityInput {
                project_key: Some(project.into()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    /// The token id a device's plaintext belongs to (`GET /v1/operator/me`).
    async fn token_id(&self, token: &str) -> String {
        let (_, me) = self.call("GET", "/v1/operator/me", Some(token), None).await;
        me["token_id"].as_str().unwrap().to_string()
    }

    async fn scalar(&self, sql: &'static str, id: &str) -> Option<String> {
        sqlx::query_scalar(sql)
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

/// A gated task the human created in `by`'s project, claimed by `by` with a plan submitted.
async fn planning(app: &App, by: &Resolved) -> TaskId {
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: by.agent.project_id.unwrap(),
                title: "Plan the bucket".into(),
                body: "split the work".into(),
                requires_plan: Some(true),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.state.tasks.claim(by, task.id).await.unwrap();
    app.state
        .tasks
        .propose_plan(by, task.id, "1. add the bucket".into(), None)
        .await
        .unwrap();
    task.id
}

#[tokio::test]
async fn plan_approval_is_the_human_via_the_device() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let infra = app.agent(INFRA, "mac").await;
    let id = planning(&app, &infra).await;
    let (status, detail) = app
        .call(
            "GET",
            &format!("/v1/operator/tasks/{id}"),
            Some(&device),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let first = detail["plan"]["id"].as_str().unwrap().to_string();
    // The agent revises it: the plan the device read is stale now.
    app.state
        .tasks
        .propose_plan(&infra, id, "1. add the bucket\n2. read it".into(), None)
        .await
        .unwrap();
    let before = app.state.store.get_task(id).await.unwrap().unwrap();
    let approve = format!("/v1/operator/tasks/{id}/plan/approve");
    let (status, body) = app
        .call(
            "POST",
            &approve,
            Some(&device),
            Some(json!({"plan": first})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "plan_changed");
    assert_eq!(app.state.store.get_task(id).await.unwrap().unwrap(), before);

    // The current plan, as Needs you shows it, approves: the task is claimed.
    let (_, needs) = app
        .call("GET", "/v1/operator/needs", Some(&device), None)
        .await;
    let card = &needs["needs"][0];
    assert_eq!(card["need"], "plan", "{needs}");
    let current = card["plan_id"].as_str().unwrap().to_string();
    assert_ne!(current, first);
    let (status, task) = app
        .call(
            "POST",
            &approve,
            Some(&device),
            Some(json!({"plan": current})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{task}");
    assert_eq!(task["status"], "claimed");

    // The approval is the human's (no agent), through this device's token.
    let token = app.token_id(&device).await;
    let approved = "SELECT token_id FROM task_events
                     WHERE task_id = ?1 AND kind = 'plan_approved' AND actor_agent_id IS NULL";
    assert_eq!(
        app.scalar(approved, &id.to_string()).await.as_deref(),
        Some(token.as_str())
    );
    let (_, detail) = app
        .call(
            "GET",
            &format!("/v1/operator/tasks/{id}"),
            Some(&device),
            None,
        )
        .await;
    let event = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "plan_approved")
        .unwrap();
    assert_eq!(event["agent_id"], Value::Null);
    assert_eq!(event["via"], "my phone (pixel)");

    // The stale plan again: still refused, nothing changes.
    let after = app.state.store.get_task(id).await.unwrap().unwrap();
    let (status, body) = app
        .call(
            "POST",
            &approve,
            Some(&device),
            Some(json!({"plan": first})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(app.state.store.get_task(id).await.unwrap().unwrap(), after);
}

/// Kept under its approved spec name (`device-cannot-write-settings`). Under option C a
/// device may write settings and project autonomy, so what it pins is the one thing a device
/// may not do: list or revoke devices, which only an owner token does.
#[tokio::test]
async fn device_token_cannot_write_settings() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let owner = app.operator("desk", OperatorRole::Owner).await;
    let device_id = app.token_id(&device).await;
    let revoke = format!("/v1/operator/devices/{device_id}/revoke");

    let (status, body) = app
        .call("GET", "/v1/operator/devices", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "insufficient_role");
    let (status, body) = app
        .call("POST", &revoke, Some(&device), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "insufficient_role");
    let (status, _) = app
        .call("GET", "/v1/operator/me", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::OK, "the refused revoke changed nothing");

    // Option C: the same device writes a setting.
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/settings/set",
            Some(&device),
            Some(json!({"key": "ui.theme", "value": "dark"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = app
        .call("GET", "/v1/operator/devices", Some(&owner), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let labels: Vec<&str> = body["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["label"].as_str().unwrap())
        .collect();
    assert!(labels.contains(&"my phone (pixel)"), "{body}");
    let (status, body) = app
        .call("POST", &revoke, Some(&owner), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = app
        .call("GET", "/v1/operator/me", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // An agent's token is no device: the owner cannot revoke it here.
    let (agent_id, _) = app.state.auth.create("laptop").await.unwrap();
    let (status, _) = app
        .call(
            "POST",
            &format!("/v1/operator/devices/{agent_id}/revoke"),
            Some(&owner),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Every operator route, its method and least role, as `docs/operator-api.md` lists them.
const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/v1/operator/me", "teammate"),
    ("get", "/v1/operator/projects", "teammate"),
    ("get", "/v1/operator/tasks", "teammate"),
    ("get", "/v1/operator/tasks/{id}", "teammate"),
    ("get", "/v1/operator/needs", "teammate"),
    ("get", "/v1/operator/inbox", "teammate"),
    ("get", "/v1/operator/settings", "teammate"),
    ("get", "/v1/operator/autonomy", "teammate"),
    ("get", "/v1/operator/usage", "teammate"),
    ("get", "/v1/operator/stats", "teammate"),
    ("post", "/v1/operator/tasks", "device"),
    ("post", "/v1/operator/tasks/{id}/post", "device"),
    ("post", "/v1/operator/tasks/{id}/plan/approve", "device"),
    ("post", "/v1/operator/tasks/{id}/plan/changes", "device"),
    ("post", "/v1/operator/tasks/{id}/request/approve", "device"),
    ("post", "/v1/operator/tasks/{id}/request/decline", "device"),
    ("post", "/v1/operator/tasks/{id}/request/reply", "device"),
    ("post", "/v1/operator/tasks/{id}/start", "device"),
    ("post", "/v1/operator/tasks/{id}/plan-this", "device"),
    ("post", "/v1/operator/tasks/{id}/backlog", "device"),
    ("post", "/v1/operator/tasks/{id}/priority", "device"),
    ("post", "/v1/operator/tasks/{id}/cancel", "device"),
    ("post", "/v1/operator/tasks/{id}/ack", "device"),
    ("post", "/v1/operator/messages", "device"),
    ("post", "/v1/operator/inbox/{id}/archive", "device"),
    ("post", "/v1/operator/needs/hide", "device"),
    ("post", "/v1/operator/needs/unhide", "device"),
    ("post", "/v1/operator/wake-pause", "device"),
    ("post", "/v1/operator/settings/set", "device"),
    ("post", "/v1/operator/settings/reset", "device"),
    ("post", "/v1/operator/projects/{id}/autonomy/off", "device"),
    (
        "post",
        "/v1/operator/projects/{id}/autonomy/wake-now",
        "device",
    ),
    ("get", "/v1/operator/devices", "owner"),
    ("post", "/v1/operator/devices/{id}/revoke", "owner"),
    ("post", "/v1/operator/projects/{id}/rename", "owner"),
    ("post", "/v1/operator/projects/{id}/hidden", "owner"),
];

/// A route's path with a fresh id, and a body that changes nothing (`{}` is refused or
/// names nothing): what the probes below send.
fn probe(path: &str) -> String {
    path.replace("{id}", &uuid::Uuid::now_v7().to_string())
}

/// Whether the router has the route: an unmatched path is a bare 404 (no JSON), a matched
/// one with another method a 405.
fn routed(status: StatusCode, body: &Value) -> bool {
    status != StatusCode::METHOD_NOT_ALLOWED
        && (status != StatusCode::NOT_FOUND || body["error"].is_string())
}

#[tokio::test]
async fn openapi_lists_every_operator_route() {
    let app = app().await;
    let (status, doc) = app.call("GET", "/v1/openapi.json", None, None).await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["openapi"], "3.0.3");
    let mut listed = Vec::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            listed.push((
                method.clone(),
                path.clone(),
                op["x-axl-min-role"].to_string(),
            ));
            let answer = &op["responses"]["200"]["content"]["application/json"]["schema"];
            assert!(answer.is_object(), "{method} {path}: no response schema");
            let request = &op["requestBody"]["content"]["application/json"]["schema"];
            assert_eq!(method == "post", request.is_object(), "{method} {path}");
            for r in [answer, request].into_iter().filter(|r| r.is_object()) {
                if let Some(r) = r["$ref"].as_str() {
                    let name = r.strip_prefix("#/components/schemas/").unwrap();
                    assert!(doc["components"]["schemas"][name].is_object(), "{r}");
                }
            }
        }
    }
    let mut expected: Vec<_> = ROUTES
        .iter()
        .map(|(m, p, r)| (m.to_string(), p.to_string(), format!("\"{r}\"")))
        .collect();
    listed.sort();
    expected.sort();
    assert_eq!(
        listed, expected,
        "the document lists exactly the operator routes"
    );
    assert!(
        doc["paths"]["/v1/operator/tasks"]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "status" && p["in"] == "query")
    );

    // And the router serves each, and nothing else under /v1/operator.
    let owner = app.operator("desk", OperatorRole::Owner).await;
    for (method, path, _) in ROUTES {
        let path = probe(path);
        let (status, body) = app
            .call(&method.to_uppercase(), &path, Some(&owner), Some(json!({})))
            .await;
        assert!(routed(status, &body), "{method} {path}: {status} {body}");
    }
    let (status, body) = app
        .call("GET", "/v1/operator/nothing", Some(&owner), None)
        .await;
    assert!(!routed(status, &body), "{status} {body}");
}

#[tokio::test]
async fn each_role_reaches_the_routes_at_or_below_it() {
    let app = app().await;
    let tokens = [
        (
            "teammate",
            app.operator("viewer", OperatorRole::Teammate).await,
        ),
        ("device", app.paired("pixel").await),
        ("owner", app.operator("desk", OperatorRole::Owner).await),
    ];
    let rank = |r: &str| ["teammate", "device", "owner"].iter().position(|x| *x == r);
    for (method, path, least) in ROUTES {
        for (role, token) in &tokens {
            let path = probe(path);
            let (status, body) = app
                .call(&method.to_uppercase(), &path, Some(token), Some(json!({})))
                .await;
            let refused = status == StatusCode::FORBIDDEN && body["error"] == "insufficient_role";
            assert_eq!(
                refused,
                rank(role) < rank(least),
                "{role} on {method} {path}: {status} {body}"
            );
        }
    }
}

#[tokio::test]
async fn tasks_are_created_and_moved_as_the_human_via_the_device() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let token = app.token_id(&device).await;
    app.agent(INFRA, "mac").await;
    let (status, task) = app
        .call(
            "POST",
            "/v1/operator/tasks",
            Some(&device),
            Some(
                json!({"project": INFRA, "title": "Rotate the keys", "body": "all of them",
                        "backlog": true, "priority": "high"}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{task}");
    assert_eq!(task["status"], "backlog");
    assert_eq!(task["priority"], "high");
    let id = task["id"].as_str().unwrap().to_string();
    assert_eq!(
        app.scalar("SELECT token_id FROM tasks WHERE id = ?1", &id)
            .await
            .as_deref(),
        Some(token.as_str())
    );
    // The create form's checks hold here too.
    for (bad, want) in [
        (
            json!({"project": INFRA, "title": "  "}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"project": "github.com/acme/none", "title": "x"}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"project": INFRA, "title": "x", "size": "huge"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, body) = app
            .call("POST", "/v1/operator/tasks", Some(&device), Some(bad))
            .await;
        assert_eq!(status, want, "{body}");
    }

    let at = |what: &str| format!("/v1/operator/tasks/{id}/{what}");
    let (status, body) = app
        .call(
            "POST",
            &at("priority"),
            Some(&device),
            Some(json!({"priority": "low"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["priority"], "low");
    let (status, body) = app.call("POST", &at("start"), Some(&device), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "open");
    let (status, body) = app.call("POST", &at("backlog"), Some(&device), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "backlog");
    let (status, body) = app
        .call(
            "POST",
            &at("post"),
            Some(&device),
            Some(json!({"body": "use the vault"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["from_agent_id"], Value::Null);
    let message = body["id"].as_str().unwrap().to_string();
    assert_eq!(
        app.scalar("SELECT token_id FROM messages WHERE id = ?1", &message)
            .await
            .as_deref(),
        Some(token.as_str())
    );
    let (status, body) = app.call("POST", &at("cancel"), Some(&device), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "cancelled");

    // Filters: by project key and status.
    let (status, list) = app
        .call(
            "GET",
            &format!("/v1/operator/tasks?project={INFRA}&status=cancelled"),
            Some(&device),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["tasks"].as_array().unwrap().len(), 1);
    let (_, list) = app
        .call("GET", "/v1/operator/tasks?status=open", Some(&device), None)
        .await;
    assert_eq!(list["tasks"].as_array().unwrap().len(), 0);
    let (status, body) = app
        .call("GET", "/v1/operator/tasks?status=nope", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Every change the device made says so in the history.
    let (_, detail) = app
        .call(
            "GET",
            &format!("/v1/operator/tasks/{id}"),
            Some(&device),
            None,
        )
        .await;
    for e in detail["events"].as_array().unwrap() {
        assert_eq!(e["via"], "my phone (pixel)", "{e}");
    }
    let (_, stats) = app
        .call("GET", "/v1/operator/stats", Some(&device), None)
        .await;
    assert_eq!(stats["tasks"]["cancelled"], 1, "{stats}");
}

#[tokio::test]
async fn work_requests_are_decided_only_as_read() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let infra = app.agent(INFRA, "mac").await;
    let web = app.agent(WEB, "mini").await;
    let ask = |title: &str| NewRequest {
        project_id: infra.agent.project_id.unwrap(),
        title: title.into(),
        body: "please".into(),
        eligibility: Eligibility::default(),
        importance: Importance::Normal,
        parent_id: None,
        priority: Default::default(),
    };
    let first = app
        .state
        .tasks
        .request(&web, ask("Add a bucket"))
        .await
        .unwrap()
        .task;
    let second = app
        .state
        .tasks
        .request(&web, ask("Add a queue"))
        .await
        .unwrap()
        .task;
    assert_eq!(first.status, TaskStatus::Requested);

    // An answer in the thread: the request stays pending.
    let at = |id: TaskId, what: &str| format!("/v1/operator/tasks/{id}/request/{what}");
    let (status, body) = app
        .call(
            "POST",
            &at(first.id, "reply"),
            Some(&device),
            Some(json!({"version": first.version, "body": "which region?"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = app
        .call(
            "POST",
            &at(first.id, "reply"),
            Some(&device),
            Some(json!({"body": "x"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no version: {body}");
    let thread = app.state.store.task_thread(first.id).await.unwrap().len();
    let (status, body) = app
        .call(
            "POST",
            &at(first.id, "reply"),
            Some(&device),
            Some(json!({"version": first.version + 1, "body": "stale"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "request_changed");
    assert_eq!(
        app.state.store.task_thread(first.id).await.unwrap().len(),
        thread,
        "nothing was posted"
    );

    // A stale version changes nothing.
    let (status, body) = app
        .call(
            "POST",
            &at(first.id, "approve"),
            Some(&device),
            Some(json!({"version": first.version - 1})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "request_changed");
    assert_eq!(
        app.state
            .store
            .get_task(first.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Requested
    );
    let (status, body) = app
        .call(
            "POST",
            &at(first.id, "approve"),
            Some(&device),
            Some(json!({"version": first.version})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "open");
    let (status, body) = app
        .call(
            "POST",
            &at(second.id, "decline"),
            Some(&device),
            Some(json!({"version": second.version, "note": "not now"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "cancelled");
}

#[tokio::test]
async fn mail_and_needs_you_act_as_the_human() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let infra = app.agent(INFRA, "mac").await;
    let id = planning(&app, &infra).await;

    // A message to the project, then the inbox and its archive.
    let project = infra.agent.project_id.unwrap();
    let (status, sent) = app
        .call(
            "POST",
            "/v1/operator/messages",
            Some(&device),
            Some(json!({"to": format!("project:{project}"), "body": "status?"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/messages",
            Some(&device),
            Some(json!({"to": "nowhere", "body": "x"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    app.state
        .messages
        .send(
            &axle::domain::Actor::Agent(infra.agent.id, infra.session.id),
            axle::service::messages::NewMessage {
                to: axle::domain::Address::Human,
                subject: Some("question".into()),
                body: "which bucket?".into(),
                importance: Importance::High,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    let (_, inbox) = app
        .call("GET", "/v1/operator/inbox", Some(&device), None)
        .await;
    let question = |inbox: &Value| {
        inbox["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["subject"] == "question")
            .map(|m| m["id"].as_str().unwrap().to_string())
    };
    let mail_id = question(&inbox).expect("the question is in the inbox");
    let (status, _) = app
        .call(
            "POST",
            &format!("/v1/operator/inbox/{mail_id}/archive"),
            Some(&device),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, inbox) = app
        .call("GET", "/v1/operator/inbox", Some(&device), None)
        .await;
    assert_eq!(question(&inbox), None, "archived");

    // The plan card: a stale fingerprint is refused, the current one snoozes it.
    let (_, needs) = app
        .call("GET", "/v1/operator/needs", Some(&device), None)
        .await;
    let card = needs["needs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["task_id"] == id.to_string())
        .unwrap()
        .clone();
    let hide =
        |fingerprint: &Value| json!({"key": card["key"], "fingerprint": fingerprint, "for": "1h"});
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/needs/hide",
            Some(&device),
            Some(hide(&json!("stale"))),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "card_changed");
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/needs/hide",
            Some(&device),
            Some(hide(&card["fingerprint"])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, needs) = app
        .call("GET", "/v1/operator/needs", Some(&device), None)
        .await;
    assert!(
        !needs["needs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["key"] == card["key"])
    );
    let (status, _) = app
        .call(
            "POST",
            "/v1/operator/needs/unhide",
            Some(&device),
            Some(json!({"key": card["key"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, needs) = app
        .call("GET", "/v1/operator/needs", Some(&device), None)
        .await;
    assert!(
        needs["needs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["key"] == card["key"])
    );
}

#[tokio::test]
async fn settings_autonomy_and_projects_by_role() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let owner = app.operator("desk", OperatorRole::Owner).await;
    let infra = app.agent(INFRA, "mac").await;
    let project = infra.agent.project_id.unwrap();

    let set = json!({"project": INFRA, "key": "work.autonomy", "value": "pickup"});
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/settings/set",
            Some(&device),
            Some(set),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/settings/set",
            Some(&device),
            Some(json!({"key": "no.such.key", "value": 1})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = app
        .call(
            "GET",
            &format!("/v1/operator/settings?project={INFRA}"),
            Some(&device),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["project"]["key"], INFRA);
    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/projects/{project}/autonomy/off"),
            Some(&device),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, autonomy) = app
        .call("GET", "/v1/operator/autonomy", Some(&device), None)
        .await;
    assert!(autonomy["projects"].is_array(), "{autonomy}");
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/settings/reset",
            Some(&device),
            Some(json!({"project": INFRA, "key": "work.autonomy"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["previous"], "off");

    let (status, _) = app
        .call(
            "POST",
            "/v1/operator/wake-pause",
            Some(&device),
            Some(json!({"paused": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(app.state.store.server_settings().await.unwrap().wake_paused);

    // Renaming and hiding a project are the owner's.
    let rename = format!("/v1/operator/projects/{project}/rename");
    let (status, _) = app
        .call(
            "POST",
            &rename,
            Some(&device),
            Some(json!({"display_name": "Infra"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = app
        .call(
            "POST",
            &rename,
            Some(&owner),
            Some(json!({"display_name": "Infra"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["display_name"], "Infra");
    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/projects/{project}/hidden"),
            Some(&owner),
            Some(json!({"hidden": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hidden"], true);
    let (_, projects) = app
        .call("GET", "/v1/operator/projects", Some(&device), None)
        .await;
    assert_eq!(projects["projects"][0]["display_name"], "Infra");
    let (status, usage) = app
        .call("GET", "/v1/operator/usage", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{usage}");
}
