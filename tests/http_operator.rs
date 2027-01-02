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
use time::Duration;
use time::macros::datetime;
use tower::ServiceExt;

struct App {
    state: AppState,
    clock: Arc<TestClock>,
    router: Router,
    /// The in-memory SQLite app's pool; `None` on Postgres.
    pool: Option<sqlx::SqlitePool>,
}

async fn app() -> App {
    app_with(|_| {}).await
}

async fn app_with(tune: impl FnOnce(&mut ServerConfig)) -> App {
    let pool = crate::common::sqlite_pool().await;
    let store = Arc::new(SqliteStore::from_pool(pool.clone()).await.unwrap());
    serve(store, Some(pool), "sqlite::memory:", tune)
}

/// An app (one replica) on `store`.
fn serve(
    store: Arc<dyn axle::store::Store>,
    pool: Option<sqlx::SqlitePool>,
    url: &str,
    tune: impl FnOnce(&mut ServerConfig),
) -> App {
    let clock = Arc::new(TestClock::new(datetime!(2026-12-23 12:00 UTC)));
    let mut config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some(url.into()),
        _ => None,
    })
    .unwrap();
    tune(&mut config);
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
        // A stream never ends on its own: its status is the answer here.
        if res
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.as_bytes())
            == Some(b"text/event-stream")
        {
            return (status, Value::Null);
        }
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

use axle::domain::{AgentId, Eligibility, Importance, SessionId, TaskId, TaskStatus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{BlockInput, Caller, NewRequest, NewTask};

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
            .fetch_one(self.pool.as_ref().expect("a SQLite app"))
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
        .propose_plan_on(
            &infra,
            id,
            "1. add the bucket\n2. read it".into(),
            None,
            None,
            vec![axle::service::specs::Spec {
                name: "bucket-exists".into(),
                given: "no bucket".into(),
                when: "the plan runs".into(),
                then: "the bucket exists".into(),
                run: "true".into(),
            }],
        )
        .await
        .unwrap();
    // The detail carries the latest plan's specs, to approve with it.
    let (_, detail) = app
        .call(
            "GET",
            &format!("/v1/operator/tasks/{id}"),
            Some(&device),
            None,
        )
        .await;
    assert_eq!(detail["plan_specs"][0]["name"], "bucket-exists", "{detail}");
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

#[tokio::test]
async fn operator_task_dispatch() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let agent = app.agent(INFRA, "mac").await;
    app.state
        .store
        .report_turn_at(
            agent.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            Some(app.clock.now()),
            app.clock.now(),
        )
        .await
        .unwrap();
    app.clock.advance(Duration::seconds(10));
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: agent.agent.project_id.unwrap(),
                title: "Dispatch this backlog task".into(),
                requires_plan: Some(false),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let teammate = app.operator("reader", OperatorRole::Teammate).await;
    let dispatch_path = format!("/v1/operator/tasks/{}/dispatch", task.id);
    let (status, body) = app
        .call(
            "POST",
            &dispatch_path,
            Some(&teammate),
            Some(json!({
                "request_id": uuid::Uuid::now_v7().to_string(),
                "target": { "type": "agent", "agent": agent.agent.id.to_string() }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let unavailable = json!({
        "request_id": uuid::Uuid::now_v7().to_string(),
        "target": { "type": "agent", "agent": AgentId::new().to_string() }
    });
    let (status, body) = app
        .call("POST", &dispatch_path, Some(&device), Some(unavailable))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "target_ineligible");
    assert_eq!(
        app.state
            .store
            .get_task(task.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Backlog
    );

    let (_, targets) = app
        .call(
            "GET",
            &format!("/v1/operator/tasks/{}/dispatch-targets", task.id),
            Some(&device),
            None,
        )
        .await;
    assert_eq!(targets["agents"][0]["agent"], agent.agent.id.to_string());
    let request_id = uuid::Uuid::now_v7().to_string();
    let body = json!({
        "request_id": request_id,
        "target": { "type": "agent", "agent": agent.agent.id.to_string() }
    });
    let (status, first) = app
        .call("POST", &dispatch_path, Some(&device), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["outcome"], "wake_queued");
    assert_eq!(first["target"]["agent"], agent.agent.id.to_string());
    let pending = app
        .state
        .store
        .pending_wakes(Some(agent.session.id))
        .await
        .unwrap();
    let queued = pending
        .iter()
        .find(|wake| wake.task == Some(task.id))
        .expect("the selected agent has a durable task wake");
    assert_eq!(queued.trigger, axle::domain::WakeTrigger::NewTask);
    assert_eq!(
        app.state.wake.fire_pending(agent.session.id).await.unwrap(),
        Some(agent.session.id),
        "the explicit dispatch wake must be deliverable while the task is unowned"
    );
    assert!(
        app.state
            .store
            .pending_wakes(Some(agent.session.id))
            .await
            .unwrap()
            .iter()
            .all(|wake| wake.task != Some(task.id)),
        "a delivered dispatch wake is removed from the pending queue"
    );
    assert_eq!(
        app.state
            .store
            .get_task(task.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Open
    );

    let (status, retry) = app
        .call("POST", &dispatch_path, Some(&device), Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(
        retry, first,
        "an identical retry returns the original acknowledgment"
    );
    let changed = json!({
        "request_id": request_id,
        "target": { "type": "fleet", "harness": "codex", "node": null }
    });
    let (status, body) = app
        .call("POST", &dispatch_path, Some(&device), Some(changed))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "request_id_reused");
}

#[tokio::test]
async fn operator_dispatch_rejects_a_task_already_claimed() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let agent = app.agent(INFRA, "mac").await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: agent.agent.project_id.unwrap(),
                title: "Already claimed".into(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.state.tasks.claim(&agent, task.id).await.unwrap();
    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/tasks/{}/dispatch", task.id),
            Some(&device),
            Some(json!({
                "request_id": uuid::Uuid::now_v7().to_string(),
                "target": { "type": "agent", "agent": agent.agent.id.to_string() }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "task_not_dispatchable");
}

#[tokio::test]
async fn concurrent_identical_backlog_dispatches_share_the_atomic_acknowledgment() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let agent = app.agent(INFRA, "mac").await;
    app.state
        .store
        .report_turn_at(
            agent.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            Some(app.clock.now()),
            app.clock.now(),
        )
        .await
        .unwrap();
    app.clock.advance(Duration::seconds(10));
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: agent.agent.project_id.unwrap(),
                title: "Concurrent identical dispatch".into(),
                requires_plan: Some(false),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let path = format!("/v1/operator/tasks/{}/dispatch", task.id);
    let body = json!({
        "request_id": uuid::Uuid::now_v7().to_string(),
        "target": { "type": "agent", "agent": agent.agent.id.to_string() }
    });
    let (first, second) = tokio::join!(
        app.call("POST", &path, Some(&device), Some(body.clone())),
        app.call("POST", &path, Some(&device), Some(body)),
    );
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(second.0, StatusCode::OK, "{}", second.1);
    assert_eq!(first.1, second.1);
    assert_eq!(
        app.state
            .store
            .pending_wakes(Some(agent.session.id))
            .await
            .unwrap()
            .iter()
            .filter(|wake| wake.task == Some(task.id))
            .count(),
        1
    );
}

#[tokio::test]
async fn pending_dispatch_retry_acknowledges_after_task_is_claimed() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let agent = app.agent(INFRA, "mac").await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: agent.agent.project_id.unwrap(),
                title: "Retry after a queued dispatch".into(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let (_, me) = app
        .call("GET", "/v1/operator/me", Some(&device), None)
        .await;
    let token = me["token_id"].as_str().unwrap().parse().unwrap();
    let request_id = uuid::Uuid::now_v7();
    let target = json!({ "type": "agent", "agent": agent.agent.id.to_string() });
    app.state
        .store
        .insert_operator_task_dispatch(&axle::store::OperatorTaskDispatch {
            token,
            request_id,
            task: task.id,
            payload: serde_json::to_string(
                &serde_json::from_value::<axle::http::operator::views::DispatchTarget>(
                    target.clone(),
                )
                .unwrap(),
            )
            .unwrap(),
            completed: false,
            created_at: app.clock.now(),
        })
        .await
        .unwrap();
    app.state.tasks.claim(&agent, task.id).await.unwrap();

    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/tasks/{}/dispatch", task.id),
            Some(&device),
            Some(json!({ "request_id": request_id.to_string(), "target": target })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["request_id"], request_id.to_string());
    assert_eq!(body["outcome"], "wake_queued");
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

/// A teammate reads whether wake-ups are paused; only a device or above sets it.
#[tokio::test]
async fn wake_pause_state_is_readable() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let teammate = app.operator("desk", OperatorRole::Teammate).await;
    let read = || async {
        let (status, body) = app
            .call("GET", "/v1/operator/wake-pause", Some(&teammate), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["paused"].as_bool().unwrap()
    };
    let set = |paused: bool, token: String| {
        let app = &app;
        async move {
            app.call(
                "POST",
                "/v1/operator/wake-pause",
                Some(&token),
                Some(json!({ "paused": paused })),
            )
            .await
        }
    };

    assert!(!read().await);
    assert_eq!(set(true, device.clone()).await.0, StatusCode::OK);
    assert!(read().await);
    assert_eq!(set(false, device.clone()).await.0, StatusCode::OK);
    assert!(!read().await);
    let (status, body) = set(true, teammate.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "insufficient_role");
    assert!(!read().await);
}

/// Every operator route, its method and least role, as `docs/operator-api.md` lists them.
const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/v1/operator/me", "teammate"),
    ("get", "/v1/operator/projects", "teammate"),
    ("get", "/v1/operator/tasks", "teammate"),
    ("get", "/v1/operator/tasks/{id}", "teammate"),
    ("get", "/v1/operator/tasks/{id}/children", "teammate"),
    ("get", "/v1/operator/tasks/{id}/events", "teammate"),
    ("get", "/v1/operator/tasks/{id}/checks", "teammate"),
    ("get", "/v1/operator/tasks/{id}/dispatch-targets", "device"),
    ("get", "/v1/operator/tasks/{id}/merge", "teammate"),
    ("get", "/v1/operator/backlog", "teammate"),
    ("get", "/v1/operator/backlog/bulk", "teammate"),
    ("get", "/v1/operator/board", "teammate"),
    ("get", "/v1/operator/queue", "teammate"),
    ("get", "/v1/operator/needs", "teammate"),
    ("get", "/v1/operator/inbox", "teammate"),
    ("get", "/v1/operator/chats", "device"),
    ("get", "/v1/operator/chats/agents", "device"),
    ("get", "/v1/operator/chats/agents/{id}", "device"),
    ("get", "/v1/operator/settings", "teammate"),
    ("get", "/v1/operator/autonomy", "teammate"),
    ("get", "/v1/operator/usage", "teammate"),
    ("get", "/v1/operator/usage/breakdown", "teammate"),
    ("get", "/v1/operator/stats", "teammate"),
    ("get", "/v1/operator/wake-pause", "teammate"),
    ("get", "/v1/operator/events", "teammate"),
    ("post", "/v1/operator/chats/agents/{id}/read", "device"),
    ("post", "/v1/operator/tasks", "device"),
    ("post", "/v1/operator/tasks/{id}/post", "device"),
    ("post", "/v1/operator/tasks/{id}/plan/approve", "device"),
    ("post", "/v1/operator/tasks/{id}/plan/changes", "device"),
    ("post", "/v1/operator/tasks/{id}/request/approve", "device"),
    ("post", "/v1/operator/tasks/{id}/request/decline", "device"),
    ("post", "/v1/operator/tasks/{id}/request/reply", "device"),
    ("post", "/v1/operator/tasks/{id}/start", "device"),
    ("post", "/v1/operator/tasks/{id}/dispatch", "device"),
    ("post", "/v1/operator/tasks/{id}/wake", "device"),
    ("post", "/v1/operator/tasks/{id}/merge", "device"),
    ("post", "/v1/operator/tasks/{id}/merge/approve", "device"),
    ("post", "/v1/operator/tasks/{id}/merge/cancel", "device"),
    ("post", "/v1/operator/queue/rank", "device"),
    ("post", "/v1/operator/backlog/bulk", "device"),
    ("post", "/v1/operator/tasks/{id}/plan-this", "device"),
    ("post", "/v1/operator/tasks/{id}/backlog", "device"),
    ("post", "/v1/operator/tasks/{id}/rank", "device"),
    ("post", "/v1/operator/tasks/{id}/priority", "device"),
    ("post", "/v1/operator/tasks/{id}/cancel", "device"),
    ("post", "/v1/operator/tasks/{id}/ack", "device"),
    ("post", "/v1/operator/tasks/{id}/mark-done", "device"),
    ("post", "/v1/operator/tasks/{id}/reopen", "device"),
    ("post", "/v1/operator/tasks/{id}/answer", "device"),
    ("post", "/v1/operator/tasks/{id}/pr", "device"),
    ("post", "/v1/operator/tasks/{id}/pr/unlink", "device"),
    ("post", "/v1/operator/tasks/{id}/advance", "device"),
    ("post", "/v1/operator/tasks/{id}/recheck", "device"),
    ("post", "/v1/operator/tasks/{id}/estimate", "device"),
    ("post", "/v1/operator/tasks/{id}/projects", "device"),
    ("post", "/v1/operator/tasks/{id}/related", "device"),
    (
        "post",
        "/v1/operator/tasks/{id}/related/{other}/remove",
        "device",
    ),
    ("post", "/v1/operator/tasks/{id}/parent", "device"),
    (
        "post",
        "/v1/operator/tasks/{id}/spec-change/approve",
        "device",
    ),
    (
        "post",
        "/v1/operator/tasks/{id}/spec-change/reject",
        "device",
    ),
    ("post", "/v1/operator/tasks/{id}/plan/stop", "device"),
    (
        "post",
        "/v1/operator/tasks/{id}/limit-continue/cancel",
        "device",
    ),
    ("post", "/v1/operator/tasks/{id}/auto-merge", "device"),
    (
        "post",
        "/v1/operator/tasks/{id}/auto-merge/approval",
        "device",
    ),
    ("post", "/v1/operator/tasks/{id}/handoff", "device"),
    ("post", "/v1/operator/tasks/{id}/handoff/cancel", "device"),
    ("post", "/v1/operator/messages", "device"),
    ("post", "/v1/operator/inbox/{id}/archive", "device"),
    ("post", "/v1/operator/needs/hide", "device"),
    ("post", "/v1/operator/needs/unhide", "device"),
    (
        "post",
        "/v1/operator/sources/pending/{id}/approve",
        "device",
    ),
    ("post", "/v1/operator/sources/pending/{id}/reject", "device"),
    (
        "post",
        "/v1/operator/sources/updates/{id}/approve",
        "device",
    ),
    ("post", "/v1/operator/sources/updates/{id}/reject", "device"),
    (
        "post",
        "/v1/operator/stalls/{kind}/{id}/redispatch",
        "device",
    ),
    ("post", "/v1/operator/stalls/{kind}/{id}/release", "device"),
    ("post", "/v1/operator/done/ack", "device"),
    ("post", "/v1/operator/wake-pause", "device"),
    ("post", "/v1/operator/settings/set", "device"),
    ("post", "/v1/operator/settings/reset", "device"),
    ("post", "/v1/operator/projects/{id}/autonomy/off", "device"),
    (
        "post",
        "/v1/operator/projects/{id}/autonomy/wake-now",
        "device",
    ),
    ("post", "/v1/operator/projects/{id}/released/off", "device"),
    ("post", "/v1/operator/projects/{id}/reprioritize", "device"),
    ("get", "/v1/operator/devices", "owner"),
    ("post", "/v1/operator/devices/{id}/revoke", "owner"),
    ("post", "/v1/operator/projects/{id}/rename", "owner"),
    ("post", "/v1/operator/projects/{id}/hidden", "owner"),
];

/// A route's path with a fresh id, and a body that changes nothing (`{}` is refused or
/// names nothing): what the probes below send.
fn probe(path: &str) -> String {
    path.replace("{id}", &uuid::Uuid::now_v7().to_string())
        .replace("{other}", &uuid::Uuid::now_v7().to_string())
        .replace("{kind}", "task")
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
            let content = if path == "/v1/operator/events" {
                "text/event-stream"
            } else {
                "application/json"
            };
            let answer = &op["responses"]["200"]["content"][content]["schema"];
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

    let chats = &doc["paths"]["/v1/operator/chats"]["get"];
    let parameters = chats["parameters"].as_array().unwrap();
    for name in ["agent", "before", "limit"] {
        assert!(parameters.iter().any(|p| {
            p["name"] == name && p["in"] == "query" && p["schema"]["description"].is_string()
        }));
    }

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
    assert_eq!(body["plan_only"], false);
    // Plan this marks it plan-only, which the task page reads.
    let (status, body) = app
        .call("POST", &at("plan-this"), Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["plan_only"], true, "{body}");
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
async fn device_direct_chats() {
    use axle::domain::{Actor, Address};
    use axle::service::messages::NewMessage;

    const PATH: &str = "/v1/operator/chats";
    let app = app().await;
    let device = app.paired("pixel").await;
    let teammate = app.operator("viewer", OperatorRole::Teammate).await;
    let owner = app.operator("desk", OperatorRole::Owner).await;
    let (_, agent_token) = app.state.auth.create("agent-token").await.unwrap();
    let agent = app.agent(INFRA, "mac").await;
    let other = app.agent(WEB, "laptop").await;
    let task = planning(&app, &agent).await;
    let (status, outgoing) = app
        .call(
            "POST",
            "/v1/operator/messages",
            Some(&device),
            Some(json!({"to": format!("agent:{}", agent.agent.id), "body": "hello"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{outgoing}");

    for to in [
        Address::Agent(other.agent.id),
        Address::Task(task),
        Address::Project(agent.project.as_ref().unwrap().id),
    ] {
        app.state
            .messages
            .send(
                &Actor::Agent(agent.agent.id, agent.session.id),
                NewMessage {
                    to,
                    subject: None,
                    body: "unrelated".into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }
    app.state
        .messages
        .send(
            &Actor::Agent(other.agent.id, other.session.id),
            NewMessage {
                to: Address::Human,
                subject: None,
                body: "another conversation".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    app.clock.advance(Duration::seconds(1));
    let incoming = app
        .state
        .messages
        .send(
            &Actor::Agent(agent.agent.id, agent.session.id),
            NewMessage {
                to: Address::Human,
                subject: Some("greeting".into()),
                body: "hi there".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    let incoming_id = incoming.id.to_string();
    let unread = app.state.store.human_unread_counts().await.unwrap();
    let ids = [
        incoming.id,
        outgoing["id"].as_str().unwrap().parse().unwrap(),
    ];
    let receipts = app.state.store.message_receipts(&ids).await.unwrap();

    let (status, page) = app
        .call(
            "GET",
            &format!("{PATH}?agent={}&limit=0", agent.agent.id),
            Some(&device),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let peer = json!({
        "id": agent.agent.id,
        "project_id": agent.agent.project_id,
        "host": agent.agent.host,
        "harness": agent.agent.harness,
    });
    assert_eq!(
        page,
        json!({
            "messages": [{
                "id": incoming_id,
                "agent": peer,
                "direction": "from_agent",
                "subject": "greeting",
                "body": "hi there",
                "created_at": incoming.created_at.format(&time::format_description::well_known::Rfc3339).unwrap(),
            }],
            "next": incoming_id,
        })
    );
    let (status, older) = app
        .call(
            "GET",
            &format!("{PATH}?agent={}&before={incoming_id}", agent.agent.id),
            Some(&owner),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{older}");
    assert_eq!(
        older,
        json!({
            "messages": [{
                "id": outgoing["id"],
                "agent": peer,
                "direction": "to_agent",
                "subject": null,
                "body": "hello",
                "created_at": outgoing["created_at"],
            }],
            "next": null,
        })
    );
    for query in [
        format!("agent={}&before={incoming_id}", other.agent.id),
        "before=invalid".into(),
    ] {
        let (status, page) = app
            .call("GET", &format!("{PATH}?{query}"), Some(&device), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page, json!({"messages": [], "next": null}));
    }
    let (status, page) = app.call("GET", PATH, Some(&device), None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["messages"].as_array().unwrap().len(), 3);
    assert!(page["next"].is_null());
    assert_eq!(app.state.store.human_unread_counts().await.unwrap(), unread);
    assert_eq!(
        app.state.store.message_receipts(&ids).await.unwrap(),
        receipts
    );

    for (token, error) in [
        (teammate, "insufficient_role"),
        (agent_token, "wrong_token_kind"),
    ] {
        let (status, body) = app.call("GET", PATH, Some(&token), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], error);
    }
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
async fn human_question_is_visible_and_answered_once_through_operator_api() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let owner = app.agent(INFRA, "mac").await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: owner.agent.project_id.unwrap(),
                title: "Pick a release channel".into(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.state.tasks.claim(&owner, task.id).await.unwrap();
    // A held task's lease is named; a blocked one's block says what it waits on.
    let (_, detail) = app
        .call(
            "GET",
            &format!("/v1/operator/tasks/{}", task.id),
            Some(&device),
            None,
        )
        .await;
    assert!(detail["task"]["lease_expires_at"].is_string(), "{detail}");
    assert!(detail["task"]["block"].is_null(), "{detail}");
    // The holder is named by host and harness.
    let holder = owner.agent.id.to_string();
    let named = detail["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == holder.as_str())
        .unwrap_or_else(|| panic!("{detail}"));
    assert_eq!(named["host"], "mac");
    app.state
        .tasks
        .block_with(
            &owner,
            task.id,
            BlockInput {
                reason: Some("Need a release decision".into()),
                waiting_on: Some(axle::domain::WaitingOn::Human),
                ask: Some("Which channel should I prepare?".into()),
                options: Some(vec!["Stable".into(), "Preview".into()]),
                ..BlockInput::default()
            },
        )
        .await
        .unwrap();
    let (_, detail) = app
        .call(
            "GET",
            &format!("/v1/operator/tasks/{}", task.id),
            Some(&device),
            None,
        )
        .await;
    let block = &detail["task"]["block"];
    assert_eq!(block["reason"], "Need a release decision", "{detail}");
    assert_eq!(block["waiting_on"], "human");
    assert!(block["waiting_task_id"].is_null());
    assert!(
        detail["task"]["lease_expires_at"].is_null(),
        "blocked never expires"
    );

    let (_, needs) = app
        .call("GET", "/v1/operator/needs", Some(&device), None)
        .await;
    let card = needs["needs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["task_id"] == task.id.to_string())
        .unwrap();
    assert_eq!(card["ask"], "Which channel should I prepare?");
    assert_eq!(card["options"], json!(["Stable", "Preview"]));
    let revision = card["question_revision"].as_i64().unwrap();

    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/tasks/{}/answer", task.id),
            Some(&device),
            Some(json!({"revision": revision - 1, "answer": "Stable"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/tasks/{}/answer", task.id),
            Some(&device),
            Some(json!({"revision": revision, "answer": "Stable", "note": "today"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "claimed");
    assert_eq!(body["owner_agent_id"], owner.agent.id.to_string());

    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/tasks/{}/answer", task.id),
            Some(&device),
            Some(json!({"revision": revision, "answer": "Preview"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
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

/// `usage/breakdown`: by day (oldest first) or by a dimension (most expensive first), the
/// subscription estimate included; an unknown group is a 422.
#[tokio::test]
async fn usage_breakdown_by_day_and_model() {
    let app = app().await;
    let teammate = app.operator("viewer", OperatorRole::Teammate).await;
    let by = app.agent("github.com/acme/api", "mbp").await;
    for (key, model, billing, at) in [
        ("r1", "claude-opus-5-5", "api", "2026-12-21T10:00:00Z"),
        (
            "r2",
            "claude-opus-5-5",
            "subscription",
            "2026-12-22T10:00:00Z",
        ),
        ("r3", "claude-opus-5-5", "api", "2026-12-22T11:00:00Z"),
    ] {
        let report = axle::usage::report::UsageReport {
            session_id: by.session.id,
            parser: "claude-code/1".into(),
            harness_version: None,
            harness_session_id: None,
            records: vec![json!({
                "key": key, "at": at, "model": model,
                "input": 1000, "output": 100,
                "cache_write_5m": 0, "cache_write_1h": 0, "cache_read": 0, "reasoning": 0,
                "billing": billing,
            })],
        };
        let out = app.state.usage.ingest(&by, &report).await.unwrap();
        assert_eq!(out.accepted, 1, "{out:?}");
    }
    let (status, days) = app
        .call("GET", "/v1/operator/usage/breakdown", Some(&teammate), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{days}");
    assert_eq!(days["group"], "day");
    let keys: Vec<&str> = days["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["2026-12-21", "2026-12-22"]);
    assert_eq!(days["rows"][1]["requests"], 2);
    assert!(days["rows"][1]["estimated_cost_micros"].as_f64().unwrap() > 0.0);
    assert_eq!(days["rows"][0]["estimated_cost_micros"], 0.0);

    let (status, models) = app
        .call(
            "GET",
            "/v1/operator/usage/breakdown?group=model&days=30",
            Some(&teammate),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{models}");
    assert_eq!(models["group"], "model");
    assert_eq!(models["rows"][0]["key"], "claude-opus-5-5", "{models}");
    assert_eq!(models["rows"][0]["requests"], 3);

    let (status, body) = app
        .call(
            "GET",
            "/v1/operator/usage/breakdown?group=planet",
            Some(&teammate),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

// ---------------------------------------------------------------- the event stream

use axle::domain::{TaskEventKind, short_id};
use axle::events::Event;
use futures_util::StreamExt;

type Frames = std::pin::Pin<Box<dyn futures_util::Stream<Item = String> + Send>>;

/// One SSE event: its `event:` name (`None` for a plain one), `id:` and JSON data.
#[derive(Debug)]
struct Frame {
    name: Option<String>,
    id: Option<i64>,
    data: Value,
}

impl App {
    /// Opens `GET /v1/operator/events`, resuming after `last` when given.
    async fn events(&self, token: &str, last: Option<&str>) -> (StatusCode, Frames) {
        let mut req = Request::get("/v1/operator/events")
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(last) = last {
            req = req.header("Last-Event-ID", last);
        }
        let res = self
            .router
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let frames = res
            .into_body()
            .into_data_stream()
            .map(|chunk| String::from_utf8(chunk.unwrap().to_vec()).unwrap());
        // One event per chunk, but split anyway: what the test reads is events.
        let events = futures_util::stream::unfold(
            (Box::pin(frames), String::new()),
            |(mut frames, mut buf)| async move {
                loop {
                    if let Some(at) = buf.find("\n\n") {
                        let event = buf[..at].to_string();
                        buf.drain(..at + 2);
                        return Some((event, (frames, buf)));
                    }
                    buf.push_str(&frames.next().await?);
                }
            },
        );
        (status, Box::pin(events))
    }

    /// A task change in `project`, published as a service would.
    async fn task_changed(&self, project: ProjectId) -> TaskId {
        let id = TaskId::new();
        self.state
            .bus
            .publish(Event::TaskChanged {
                id,
                project_id: project,
                status: TaskStatus::Open,
                kind: TaskEventKind::Created,
                audience: None,
            })
            .await
            .unwrap();
        id
    }
}

use axle::domain::ProjectId;

/// The next event within a second, skipping keep-alive comments; `None` when the stream
/// ended or nothing came.
async fn next_frame(frames: &mut Frames) -> Option<Frame> {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(raw) = frames.next().await {
            let (mut name, mut id, mut data) = (None, None, None);
            for line in raw.lines() {
                if let Some(v) = line.strip_prefix("event: ") {
                    name = Some(v.to_string());
                } else if let Some(v) = line.strip_prefix("id:") {
                    // An empty id clears the client's.
                    id = v.trim().parse().ok();
                } else if let Some(v) = line.strip_prefix("data: ") {
                    data = Some(serde_json::from_str(v).unwrap());
                }
            }
            if let Some(data) = data {
                return Some(Frame { name, id, data });
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// Whether the stream ended (rather than merely being quiet).
async fn ended(frames: &mut Frames) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(raw) = frames.next().await {
            assert!(
                raw.trim_start().starts_with(':'),
                "an event after the end: {raw}"
            );
        }
    })
    .await
    .is_ok()
}

/// The `task.changed` event of `task`.
fn is_task(frame: &Frame, task: TaskId) -> bool {
    frame.name.is_none()
        && frame.data["schema"] == "axle.event/1"
        && frame.data["type"] == "task.changed"
        && frame.data["project"] == INFRA
        && frame.data["data"]["task"] == short_id(task)
}

/// `stream_matrix!(name, tune, |app: App| async move { … })`: `name::sqlite` on the in-memory
/// app and, with `pg-tests`, `name::postgres` on a fresh Postgres schema.
macro_rules! stream_matrix {
    ($name:ident, $tune:expr, $body:expr) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn sqlite() {
                ($body)(app_with($tune).await).await;
            }

            #[cfg(feature = "pg-tests")]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres() {
                let (store, schema) = crate::common::pg_store().await;
                let app = serve(store, None, PG_URL, $tune);
                let outcome = crate::common::catch_body(($body)(app)).await;
                schema.drop().await;
                crate::common::resume(outcome);
            }
        }
    };
}

#[cfg(feature = "pg-tests")]
const PG_URL: &str = "postgres://localhost/axle-test";

/// No change to the default config.
fn untuned(_: &mut ServerConfig) {}

/// A token recheck every 100 ms.
fn fast_recheck(c: &mut ServerConfig) {
    c.operator_stream_recheck = std::time::Duration::from_millis(100);
}

stream_matrix!(
    a_live_event_arrives_with_its_outbox_seq,
    untuned,
    |app: App| async move {
        let infra = app.agent(INFRA, "mac").await.agent.project_id.unwrap();
        let viewer = app.operator("viewer", OperatorRole::Teammate).await;
        let (status, mut frames) = app.events(&viewer, None).await;
        assert_eq!(status, StatusCode::OK);
        let task = app.task_changed(infra).await;
        let frame = next_frame(&mut frames).await.expect("the live event");
        assert!(is_task(&frame, task), "{frame:?}");
        let seq = app.state.store.outbox_high_watermark().await.unwrap();
        assert_eq!(frame.id, Some(seq), "its id is the outbox sequence");
        // Ids and states only: the payload names no title, body or agent.
        assert_eq!(
            frame.data["data"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["kind", "status", "task"]
        );
    }
);

#[tokio::test]
async fn an_adopted_project_streams_under_its_new_key() {
    let app = app().await;
    let (token, _) = app.state.auth.create("mac").await.unwrap();
    let session = |key: &str| IdentityInput {
        project_key: Some(key.into()),
        folder: Some("0123456789abcdef".into()),
        host: "mac".into(),
        harness: "claude-code".into(),
        session: SessionId::new(),
        token,
    };
    let local = IdentityService::resolve(
        &*app.state.store,
        &*app.state.clock,
        session("local/mac/platform-infra"),
    )
    .await
    .unwrap()
    .agent
    .project_id
    .unwrap();
    let viewer = app.operator("viewer", OperatorRole::Teammate).await;
    let (_, mut frames) = app.events(&viewer, None).await;
    app.task_changed(local).await;
    let frame = next_frame(&mut frames).await.expect("the event before");
    assert_eq!(frame.data["project"], "local/mac/platform-infra");
    // The folder now has a git key; adopting renames the project in place.
    IdentityService::resolve(&*app.state.store, &*app.state.clock, session(INFRA))
        .await
        .unwrap();
    let adopted = IdentityService::adopt(&*app.state.store, &*app.state.clock, local)
        .await
        .unwrap();
    assert!(
        matches!(adopted, axle::domain::Adoption::Renamed(_)),
        "{adopted:?}"
    );
    let task = app.task_changed(local).await;
    let frame = next_frame(&mut frames).await.expect("the event after");
    assert!(is_task(&frame, task), "the new key: {frame:?}");
}

stream_matrix!(
    event_stream_resumes_after_last_event_id,
    untuned,
    |app: App| async move {
        let infra = app.agent(INFRA, "mac").await.agent.project_id.unwrap();
        let device = app.paired("pixel").await;
        let (_, mut frames) = app.events(&device, None).await;
        let first = app.task_changed(infra).await;
        let seen = next_frame(&mut frames).await.unwrap();
        assert!(is_task(&seen, first), "{seen:?}");
        let last = seen.id.unwrap();
        drop(frames);

        // Two task changes while it was away.
        let (a, b) = (app.task_changed(infra).await, app.task_changed(infra).await);
        let (status, mut frames) = app.events(&device, Some(&last.to_string())).await;
        assert_eq!(status, StatusCode::OK);
        let one = next_frame(&mut frames).await.unwrap();
        let two = next_frame(&mut frames).await.unwrap();
        assert!(is_task(&one, a), "{one:?}");
        assert!(is_task(&two, b), "{two:?}");
        assert!(last < one.id.unwrap() && one.id < two.id, "in order");
        // Then live ones, with nothing repeated in between.
        let live = app.task_changed(infra).await;
        let three = next_frame(&mut frames).await.unwrap();
        assert!(is_task(&three, live), "{three:?}");
        assert!(three.id > two.id);
    }
);

stream_matrix!(
    a_pruned_event_id_gets_one_reset_then_live,
    untuned,
    |app: App| async move {
        let infra = app.agent(INFRA, "mac").await.agent.project_id.unwrap();
        let device = app.paired("pixel").await;
        app.task_changed(infra).await;
        let gone = app.state.store.outbox_high_watermark().await.unwrap();
        let pruned = app
            .state
            .store
            .prune_outbox(app.clock.now() + Duration::seconds(1), 1000)
            .await
            .unwrap();
        assert!(pruned > 0);

        for last in [gone.to_string(), "not-a-number".into()] {
            let (_, mut frames) = app.events(&device, Some(&last)).await;
            let reset = next_frame(&mut frames).await.expect("a reset");
            assert_eq!(reset.name.as_deref(), Some("reset"), "{reset:?}");
            let newest = app.state.store.outbox_high_watermark().await.unwrap();
            // A reconnect resumes from it; none while the outbox is empty.
            assert_eq!(reset.id, (newest > 0).then_some(newest));
            let task = app.task_changed(infra).await;
            let live = next_frame(&mut frames).await.expect("then live");
            assert!(
                is_task(&live, task),
                "exactly one reset, then live: {live:?}"
            );
        }
    }
);

stream_matrix!(
    a_revoked_token_ends_its_stream,
    fast_recheck,
    |app: App| async move {
        let device = app.paired("pixel").await;
        let (status, mut frames) = app.events(&device, None).await;
        assert_eq!(status, StatusCode::OK);
        let id = app.token_id(&device).await.parse().unwrap();
        app.state.auth.revoke(id).await.unwrap();
        assert!(
            ended(&mut frames).await,
            "the stream ends at the next recheck"
        );
    }
);

#[tokio::test]
async fn a_revoke_ends_a_replay_still_being_read() {
    let app = app_with(fast_recheck).await;
    let infra = app.agent(INFRA, "mac").await.agent.project_id.unwrap();
    let device = app.paired("pixel").await;
    app.task_changed(infra).await;
    let from = app.state.store.outbox_high_watermark().await.unwrap();
    for _ in 0..5 {
        app.task_changed(infra).await;
    }
    let (_, mut frames) = app.events(&device, Some(&from.to_string())).await;
    assert!(next_frame(&mut frames).await.is_some(), "the replay starts");
    let id = app.token_id(&device).await.parse().unwrap();
    app.state.auth.revoke(id).await.unwrap();
    // A slow reader: the recheck falls due before the rest of the replay is sent.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        ended(&mut frames).await,
        "no replayed event outlives the revoke"
    );
}

#[tokio::test]
async fn only_an_operator_token_opens_the_stream() {
    let app = app().await;
    let (_, agent) = app.state.auth.create("laptop").await.unwrap();
    let (status, body) = app
        .call("GET", "/v1/operator/events", Some(&agent), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "wrong_token_kind");
    let (status, _) = app.call("GET", "/v1/operator/events", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// A second replica: its own store (pools, `LISTEN` connection) on the same schema.
#[cfg(feature = "pg-tests")]
async fn replica(schema: &crate::common::pg::TestSchema) -> App {
    let admin = schema.admin_pool().await;
    let runtime = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect_with(schema.options_as(crate::common::APP_ROLE))
        .await
        .unwrap();
    let store = axle::store::postgres::PostgresStore::from_pools(&admin, runtime)
        .await
        .unwrap();
    admin.close().await;
    serve(Arc::new(store), None, PG_URL, untuned)
}

/// Runs `body` on a fresh Postgres schema and drops it afterwards, panic or not.
#[cfg(feature = "pg-tests")]
async fn on_pg<F, Fut>(body: F)
where
    F: FnOnce(App, Arc<crate::common::pg::TestSchema>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (store, schema) = crate::common::pg_store().await;
    let schema = Arc::new(schema);
    let app = serve(store, None, PG_URL, untuned);
    let outcome = crate::common::catch_body(body(app, schema.clone())).await;
    let Ok(schema) = Arc::try_unwrap(schema) else {
        panic!("the body kept the schema");
    };
    schema.drop().await;
    crate::common::resume(outcome);
}

/// A row written through one replica reaches a stream open on another, woken by the
/// `LISTEN/NOTIFY` relay.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_on_one_replica_gets_another_replicas_rows() {
    on_pg(|a, schema| async move {
        let b = replica(&schema).await;
        let infra = a.agent(INFRA, "mac").await.agent.project_id.unwrap();
        let device = a.paired("pixel").await;
        let (status, mut frames) = b.events(&device, None).await;
        assert_eq!(status, StatusCode::OK);
        // Drive the stream past its initial outbox read, so only the relay can bring A's row.
        assert!(
            next_frame(&mut frames).await.is_none(),
            "nothing written yet"
        );
        let task = a.task_changed(infra).await;
        let frame = next_frame(&mut frames)
            .await
            .expect("the other replica's row");
        assert!(is_task(&frame, task), "{frame:?}");
        let seq = a.state.store.outbox_high_watermark().await.unwrap();
        assert_eq!(frame.id, Some(seq));
    })
    .await;
}

/// Inserts, in `tx`, a copy of outbox row `seq` (a valid event) and returns the copy's seq.
#[cfg(feature = "pg-tests")]
async fn copy_row(tx: &mut sqlx::PgConnection, seq: i64) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO outbox (kind, project_id, payload, created_at, published_at)
         SELECT kind, project_id, payload, created_at, published_at FROM outbox WHERE seq = $1
         RETURNING seq",
    )
    .bind(seq)
    .fetch_one(tx)
    .await
    .unwrap()
}

/// The documented limit (`docs/operator-api.md`, "Events"): on Postgres a row that commits
/// with a seq below a disconnected client's `Last-Event-ID` is not replayed on resume. The
/// id is one number and the server keeps nothing per client, so replaying below it would
/// resend rows the client already had. The writer here skips the outbox's per-scope commit
/// lock; axl's own writes take it (next test), so they never commit out of order.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_commit_below_last_event_id_is_not_replayed() {
    on_pg(|app, schema| async move {
        let infra = app.agent(INFRA, "mac").await.agent.project_id.unwrap();
        let device = app.paired("pixel").await;
        let template = app.task_changed(infra).await;
        let from = app.state.store.outbox_high_watermark().await.unwrap();
        let raw = schema.pool().await;
        let mut tx = raw.begin().await.unwrap();
        let late = copy_row(&mut tx, from).await;

        let (_, mut frames) = app.events(&device, None).await;
        let after = app.task_changed(infra).await;
        let seen = next_frame(&mut frames).await.unwrap();
        assert!(is_task(&seen, after), "{seen:?}");
        let last = seen.id.unwrap();
        assert!(late < last, "the late row's seq is below the client's id");
        drop(frames);
        tx.commit().await.unwrap();

        let (_, mut frames) = app.events(&device, Some(&last.to_string())).await;
        let live = app.task_changed(infra).await;
        let next = next_frame(&mut frames).await.unwrap();
        assert!(!is_task(&next, template), "the late row is not replayed");
        assert!(is_task(&next, live), "{next:?}");
        raw.close().await;
    })
    .await;
}

/// Why the limit above needs a writer outside the store: an outbox write waits for the
/// scope's commit lock, so it gets a higher seq and commits after the row holding it.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outbox_writes_commit_in_seq_order() {
    on_pg(|app, schema| async move {
        let infra = app.agent(INFRA, "mac").await.agent.project_id.unwrap();
        app.task_changed(infra).await;
        let from = app.state.store.outbox_high_watermark().await.unwrap();
        let raw = schema.pool().await;
        let mut tx = raw.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(axl_current_scope()::text, 0))")
            .execute(&mut *tx)
            .await
            .unwrap();
        let held = copy_row(&mut tx, from).await;

        let state = app.state.clone();
        let mut write = tokio::spawn(async move {
            state
                .bus
                .publish(Event::TaskChanged {
                    id: TaskId::new(),
                    project_id: infra,
                    status: TaskStatus::Open,
                    kind: TaskEventKind::Created,
                    audience: None,
                })
                .await
                .unwrap();
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut write)
                .await
                .is_err(),
            "the write waits for the lock"
        );
        tx.commit().await.unwrap();
        write.await.unwrap();
        let after = app.state.store.outbox_high_watermark().await.unwrap();
        assert!(
            after > held,
            "it commits after the held row, with a higher seq"
        );
        raw.close().await;
    })
    .await;
}

/// `task` of `by`'s with PR `n` of acme/web-app linked, completed into `delivering`.
async fn delivering_with_pr(app: &App, by: &Resolved, title: &str, n: i64) -> TaskId {
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: by.agent.project_id.unwrap(),
                title: title.into(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.state.tasks.claim(by, task.id).await.unwrap();
    app.state
        .delivery
        .link_pr(
            Caller::Agent(by),
            task.id,
            &format!("https://github.com/acme/web-app/pull/{n}"),
        )
        .await
        .unwrap();
    app.state
        .tasks
        .complete(
            by,
            task.id,
            axle::service::tasks::Completion {
                summary: "done".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    task.id
}

#[tokio::test]
async fn operator_stuck_actions() {
    use axle::domain::DeliveryStage::{InPr, Merged, Released};
    let app = app().await;
    let device = app.paired("pixel").await;
    let teammate = app.operator("reader", OperatorRole::Teammate).await;
    let web = app.agent(WEB, "mac").await;
    let project = app
        .state
        .store
        .get_project(web.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(&project, vec![InPr, Merged, Released])
        .await
        .unwrap();
    let mut d = app
        .state
        .store
        .get_project_delivery(project.id)
        .await
        .unwrap()
        .unwrap();
    d.release_source = axle::domain::ReleaseSource::None;
    app.state
        .store
        .set_project_delivery(&d, None, None)
        .await
        .unwrap();
    let closed = delivering_with_pr(&app, &web, "Closed prototype", 12).await;
    let merged = delivering_with_pr(&app, &web, "Merged work", 13).await;
    let reopened = delivering_with_pr(&app, &web, "Back to open", 14).await;
    app.state.delivery.advance(merged).await.unwrap();
    for n in [12, 14] {
        app.state
            .store
            .update_pr_snapshot(
                &axle::store::PrSnapshot {
                    repo: "acme/web-app".into(),
                    number: n,
                    state: axle::domain::PrState::Closed,
                    title: "t".into(),
                    head_ref: format!("feat/{n}"),
                    head_sha: format!("{n}aa"),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: None,
                    opened_at: None,
                },
                app.clock.now(),
            )
            .await
            .unwrap();
    }
    app.clock.advance(Duration::minutes(61));

    let (status, needs) = app
        .call("GET", "/v1/operator/needs", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{needs}");
    let kinds: Vec<&str> = needs["needs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["need"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"pr-closed"), "{needs}");
    assert!(kinds.contains(&"no-releases"), "{needs}");
    let releases = needs["needs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["need"] == "no-releases")
        .unwrap();
    assert_eq!(releases["project_key"], WEB);

    // The teammate reads, but may not act.
    for path in [
        format!("/v1/operator/tasks/{closed}/mark-done"),
        format!("/v1/operator/tasks/{reopened}/reopen"),
        format!("/v1/operator/projects/{}/released/off", project.id),
    ] {
        let (status, body) = app
            .call("POST", &path, Some(&teammate), Some(json!({})))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        assert_eq!(body["error"], "insufficient_role");
    }

    // Complete anyway, twice: the second is the same done task.
    let done = format!("/v1/operator/tasks/{closed}/mark-done");
    let (status, first) = app
        .call(
            "POST",
            &done,
            Some(&device),
            Some(json!({"note": "prototype only"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["status"], "done");
    let (status, again) = app
        .call(
            "POST",
            &done,
            Some(&device),
            Some(json!({"note": "prototype only"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["status"], "done");
    let notes = app
        .state
        .store
        .task_thread(closed)
        .await
        .unwrap()
        .iter()
        .filter(|m| m.body == "prototype only")
        .count();
    assert_eq!(notes, 1, "the note is posted once");

    // Back to open, twice.
    let reopen = format!("/v1/operator/tasks/{reopened}/reopen");
    for _ in 0..2 {
        let (status, task) = app
            .call("POST", &reopen, Some(&device), Some(json!({})))
            .await;
        assert_eq!(status, StatusCode::OK, "{task}");
        assert_eq!(task["status"], "open");
    }

    // Released off, twice: the merged task finishes once.
    let off = format!("/v1/operator/projects/{}/released/off", project.id);
    for _ in 0..2 {
        let (status, body) = app.call("POST", &off, Some(&device), Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
    }
    assert_eq!(
        app.state
            .store
            .get_task(merged)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Done
    );
    assert_eq!(
        app.state.delivery.settings(&project).await.unwrap().stages,
        [InPr, Merged]
    );
    // OpenAPI lists the three routes.
    let (_, doc) = app.call("GET", "/v1/openapi.json", None, None).await;
    for path in [
        "/v1/operator/tasks/{id}/mark-done",
        "/v1/operator/tasks/{id}/reopen",
        "/v1/operator/projects/{id}/released/off",
    ] {
        assert!(doc["paths"][path]["post"].is_object(), "{path}");
    }
}

// ---------------------------------------------------------------- backlog, several at once

impl App {
    /// A backlog task the human parked in `by`'s project.
    async fn parked(
        &self,
        by: &Resolved,
        title: &str,
        parent: Option<TaskId>,
        requires_plan: bool,
    ) -> TaskId {
        self.state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    parent_id: parent,
                    title: title.into(),
                    body: "body".into(),
                    requires_plan: Some(requires_plan),
                    backlog: true,
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id
    }

    /// An open task the human created in `by`'s project.
    async fn open_task(&self, by: &Resolved, title: &str) -> TaskId {
        self.state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    title: title.into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id
    }

    /// A backlog task with an approved plan: planned by `by`, approved back to the backlog.
    async fn approved_in_backlog(&self, by: &Resolved, title: &str) -> TaskId {
        let id = self.parked(by, title, None, false).await;
        self.state.tasks.plan_this(id).await.unwrap();
        self.state.tasks.claim(by, id).await.unwrap();
        let (_, plan) = self
            .state
            .tasks
            .propose_plan(by, id, "1. build".into(), None)
            .await
            .unwrap();
        self.state.tasks.approve_plan(id, plan.id).await.unwrap();
        id
    }

    async fn versions(&self, ids: &[TaskId]) -> Vec<i64> {
        let mut out = Vec::new();
        for id in ids {
            out.push(
                self.state
                    .store
                    .get_task(*id)
                    .await
                    .unwrap()
                    .unwrap()
                    .version,
            );
        }
        out
    }

    async fn count_events(&self, id: TaskId, kind: TaskEventKind) -> usize {
        self.state
            .store
            .task_events(id)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == kind)
            .count()
    }
}

fn csv(ids: &[TaskId]) -> String {
    ids.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

stream_matrix!(
    backlog_reads_the_classic_rows_and_ranks_them,
    untuned,
    |app: App| async move {
        let infra = app.agent(INFRA, "mac").await;
        let device = app.paired("pixel").await;
        let viewer = app.operator("viewer", OperatorRole::Teammate).await;
        let a = app.parked(&infra, "first a", None, false).await;
        let e = app.parked(&infra, "epic e", None, false).await;
        let e1 = app.parked(&infra, "child e1", Some(e), false).await;
        let b = app.approved_in_backlog(&infra, "approved b").await;
        app.open_task(&infra, "open c").await;

        let read = || async {
            let (status, body) = app
                .call("GET", "/v1/operator/backlog", Some(&viewer), None)
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        };
        let body = read().await;
        let sections = body["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 1, "{body}");
        let rows = sections[0]["rows"].as_array().unwrap();
        let ids: Vec<&str> = rows
            .iter()
            .map(|r| r["task"]["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [a.to_string(), e.to_string(), b.to_string()],
            "oldest first"
        );
        assert_eq!(rows[0]["plan"], "No plan");
        assert_eq!(rows[0]["created_by"], "you");
        assert_eq!(rows[0]["starts"], 1);
        assert_eq!(rows[0]["can_plan"], true);
        assert!(rows[0]["up"].is_null());
        assert_eq!(rows[0]["down"]["after"], e.to_string());
        assert_eq!(rows[1]["starts"], 2, "an epic starts its subtask too");
        assert_eq!(rows[1]["epic"], json!({"started": 0, "total": 1}));
        assert_eq!(rows[1]["children"][0]["task"]["id"], e1.to_string());
        assert_eq!(rows[2]["plan"], "Plan approved");
        assert_eq!(rows[2]["can_plan"], false);

        // A teammate only reads; the device moves the last row to the top.
        let top = json!({"before": a.to_string()});
        let path = format!("/v1/operator/tasks/{b}/rank");
        let (status, body) = app
            .call("POST", &path, Some(&viewer), Some(top.clone()))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = app.call("POST", &path, Some(&device), Some(top)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let body = read().await;
        let rows = body["sections"][0]["rows"].as_array().unwrap();
        assert_eq!(rows[0]["task"]["id"], b.to_string());
        assert_eq!(rows[0]["ranked"], true);

        let clear = json!({"clear": true});
        let (status, body) = app.call("POST", &path, Some(&device), Some(clear)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let body = read().await;
        assert_eq!(body["sections"][0]["rows"][2]["task"]["id"], b.to_string());

        let (status, body) = app
            .call(
                "GET",
                "/v1/operator/backlog?project=no-such-project",
                Some(&viewer),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let open = app.open_task(&infra, "open d").await;
        let (status, body) = app
            .call(
                "POST",
                &format!("/v1/operator/tasks/{open}/rank"),
                Some(&device),
                Some(json!({"clear": true})),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "not_in_backlog");
        let unknown = format!("/v1/operator/tasks/{}/rank", TaskId::new());
        let (status, body) = app
            .call(
                "POST",
                &unknown,
                Some(&device),
                Some(json!({"clear": true})),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
);

stream_matrix!(
    bulk_preview_is_a_teammates_read,
    untuned,
    |app: App| async move {
        let infra = app.agent(INFRA, "mac").await;
        let viewer = app.operator("viewer", OperatorRole::Teammate).await;
        let a = app.parked(&infra, "no plan a", None, false).await;
        let b = app.approved_in_backlog(&infra, "approved b").await;
        let e = app.parked(&infra, "epic e", None, false).await;
        app.parked(&infra, "child e1", Some(e), false).await;
        let c = app.open_task(&infra, "open c").await;
        let all = [a, b, e, c];
        let before = app.versions(&all).await;

        let path = |action: &str| {
            format!(
                "/v1/operator/backlog/bulk?action={action}&ids={}",
                csv(&all)
            )
        };
        let (status, body) = app.call("GET", &path("start"), Some(&viewer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tasks = body["tasks"].as_array().unwrap();
        let eligible: Vec<bool> = tasks.iter().map(|t| t["eligible"] == true).collect();
        assert_eq!(eligible, [true, true, true, false], "{body}");
        assert_eq!(tasks[2]["starts"], 2);
        assert_eq!(tasks[3]["reason"], "not_in_backlog");
        assert_eq!(body["eligible"], 3);
        assert_eq!(body["skipped"], 1);

        let (status, body) = app.call("GET", &path("plan"), Some(&viewer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["tasks"][1]["reason"], "plan_approved");
        let counted = body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["eligible"] == true)
            .count() as u64;
        assert_eq!(body["eligible"].as_u64(), Some(counted));
        assert_eq!(body["skipped"].as_u64(), Some(4 - counted));
        assert_eq!(
            app.versions(&all).await,
            before,
            "a preview changes nothing"
        );
        if let Some(pool) = &app.pool {
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM operator_task_dispatches")
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(rows, 0, "a preview reserves nothing");
        }

        let many: Vec<TaskId> = (0..51).map(|_| TaskId::new()).collect();
        let (status, body) = app
            .call(
                "GET",
                &format!("/v1/operator/backlog/bulk?action=start&ids={}", csv(&many)),
                Some(&viewer),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
);

stream_matrix!(
    bulk_start_answers_coded_outcomes,
    untuned,
    |app: App| async move {
        let infra = app.agent(INFRA, "mac").await;
        let device = app.paired("pixel").await;
        let viewer = app.operator("viewer", OperatorRole::Teammate).await;
        let e = app.parked(&infra, "epic e", None, false).await;
        let e1 = app.parked(&infra, "child e1", Some(e), false).await;
        let t = app.parked(&infra, "needs plan t", None, true).await;
        let c = app.open_task(&infra, "open c").await;
        let unknown = TaskId::new();
        let ids: Vec<String> = [e, e1, t, c, unknown]
            .iter()
            .map(|i| i.to_string())
            .collect();
        let request = |rid: String| json!({"request_id": rid, "action": "start", "ids": ids});

        let (status, body) = app
            .call(
                "POST",
                "/v1/operator/backlog/bulk",
                Some(&viewer),
                Some(request(uuid::Uuid::now_v7().to_string())),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "insufficient_role");

        let rid = uuid::Uuid::now_v7().to_string();
        let (status, body) = app
            .call(
                "POST",
                "/v1/operator/backlog/bulk",
                Some(&device),
                Some(request(rid.clone())),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["request_id"], rid);
        let o = &body["outcomes"];
        assert_eq!(o[0]["outcome"], "started");
        assert_eq!(o[0]["moved"], 2);
        assert_eq!(o[1]["outcome"], "started_with");
        assert_eq!(o[1]["with"], e.to_string());
        assert_eq!(o[2]["outcome"], "started");
        assert_eq!(o[3]["outcome"], "skipped");
        assert_eq!(o[3]["reason"], "not_in_backlog");
        assert_eq!(o[4]["outcome"], "skipped");
        assert_eq!(o[4]["reason"], "not_found");
        assert_eq!(
            body["summary"],
            json!({"started": 3, "plan_requested": 0, "skipped": 2, "failed": 0})
        );

        // The Started events are the human's, through this device.
        for id in [e, e1, t] {
            let (_, detail) = app
                .call(
                    "GET",
                    &format!("/v1/operator/tasks/{id}"),
                    Some(&device),
                    None,
                )
                .await;
            let started = detail["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|ev| ev["kind"] == "started")
                .unwrap_or_else(|| panic!("no started event: {detail}"))
                .clone();
            assert_eq!(started["agent_id"], Value::Null);
            assert_eq!(started["via"], "my phone (pixel)");
        }
    }
);

stream_matrix!(bulk_request_id_acts_once, untuned, |app: App| async move {
    let infra = app.agent(INFRA, "mac").await;
    let device = app.paired("pixel").await;
    let a = app.parked(&infra, "plan a", None, false).await;
    let b = app.parked(&infra, "plan b", None, false).await;
    let rid = uuid::Uuid::now_v7().to_string();
    let both = json!({"request_id": rid, "action": "plan", "ids": [a.to_string(), b.to_string()]});

    let post = |body: Value| {
        let app = &app;
        let device = device.clone();
        async move {
            app.call(
                "POST",
                "/v1/operator/backlog/bulk",
                Some(&device),
                Some(body),
            )
            .await
        }
    };
    let (status, first) = post(both.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["summary"]["plan_requested"], 2);
    let (status, again) = post(both).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, first, "a retry answers the same");
    for id in [a, b] {
        assert_eq!(app.count_events(id, TaskEventKind::PlanRequested).await, 1);
    }

    // The id with another body: refused, nothing changes.
    let before = app.versions(&[a, b]).await;
    let (status, body) =
        post(json!({"request_id": rid, "action": "plan", "ids": [a.to_string()]})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "request_id_reused");
    assert_eq!(app.versions(&[a, b]).await, before);

    // A reservation still pending: in progress while fresh, taken over once stale.
    let c = app.parked(&infra, "plan c", None, false).await;
    let token = app.token_id(&device).await.parse().unwrap();
    let r2 = uuid::Uuid::now_v7();
    let ids = vec![c.to_string()];
    app.state
        .store
        .insert_operator_task_dispatch(&axle::store::OperatorTaskDispatch {
            token,
            request_id: r2,
            task: c,
            payload: json!({"bulk": {"action": "plan", "ids": ids}}).to_string(),
            completed: false,
            created_at: app.clock.now(),
        })
        .await
        .unwrap();
    let pending = json!({"request_id": r2.to_string(), "action": "plan", "ids": ids});
    let (status, body) = post(pending.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "bulk_in_progress");
    assert_eq!(app.count_events(c, TaskEventKind::PlanRequested).await, 0);

    app.clock.advance(Duration::minutes(3));
    let (status, body) = post(pending).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcomes"][0]["outcome"], "plan_requested");
    assert_eq!(app.count_events(c, TaskEventKind::PlanRequested).await, 1);
});

#[tokio::test]
async fn reprioritize_files_one_task() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let viewer = app.operator("viewer", OperatorRole::Teammate).await;
    let lead = app.agent(INFRA, "mac").await;
    let project = lead.agent.project_id.unwrap();
    for title in ["Rotate the certs", "Patch the kernel"] {
        app.state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: project,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
    }
    let path = format!("/v1/operator/projects/{project}/reprioritize");
    let body = json!({ "request_id": uuid::Uuid::now_v7().to_string() });
    let (status, first) = app
        .call("POST", &path, Some(&device), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["title"], "Reprioritize the backlog");
    let (status, again) = app
        .call("POST", &path, Some(&device), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["id"], first["id"]);
    let filed = app
        .state
        .store
        .list_tasks(&axle::store::TaskFilter {
            project: Some(project),
            title: Some("Reprioritize the backlog".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(filed.len(), 1);

    let (status, refused) = app.call("POST", &path, Some(&viewer), Some(body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["error"], "insufficient_role");
}

// ---------------------------------------------------------------- force-wake

use axle::domain::{TurnState, WakeChannel, WakeKind, WakeOutcome, WakeTrigger};

impl App {
    /// An agent session in `project` on `host` running `harness`.
    async fn agent_on(&self, project: &str, host: &str, harness: &str) -> Resolved {
        let (token, _) = self.state.auth.create(host).await.unwrap();
        IdentityService::resolve(
            &*self.state.store,
            &*self.state.clock,
            IdentityInput {
                project_key: Some(project.into()),
                folder: None,
                host: host.into(),
                harness: harness.into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    /// `s` live, wakeable and idle past the settle time.
    async fn ready(&self, s: &Resolved) {
        let now = self.clock.now();
        self.state
            .store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                now - Duration::seconds(10),
            )
            .await
            .unwrap();
        self.state
            .store
            .touch_heartbeat(s.session.id, now)
            .await
            .unwrap();
    }

    /// A task the human created in `project`, open (or claimed by `holder`).
    async fn wake_task(
        &self,
        by: &Resolved,
        title: &str,
        holder: bool,
        harness: Option<&str>,
    ) -> TaskId {
        let task = self
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    title: title.into(),
                    requires_plan: Some(false),
                    eligibility: Eligibility {
                        harness: harness.map(Into::into),
                        host: None,
                    },
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        if holder {
            self.state.tasks.claim(by, task.id).await.unwrap();
        }
        task.id
    }

    async fn force(&self, token: &str, task: TaskId, extra: Value) -> (StatusCode, Value) {
        let mut body = json!({ "request_id": uuid::Uuid::now_v7().to_string() });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.call(
            "POST",
            &format!("/v1/operator/tasks/{task}/wake"),
            Some(token),
            Some(body),
        )
        .await
    }

    /// Forced wakes about `task` logged `outcome`.
    async fn forced(&self, task: TaskId, outcome: WakeOutcome) -> u32 {
        self.state
            .store
            .count_wake_attempts(&axle::store::AttemptQuery {
                kind: WakeKind::Wake,
                outcome,
                session: None,
                task: Some(task),
                from_agent: None,
                triggers: Some(vec![WakeTrigger::ForceWake]),
                since: self.clock.now() - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
    }

    async fn wake_forced_events(&self, task: TaskId) -> Vec<axle::domain::TaskEvent> {
        self.state
            .store
            .task_events(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::WakeForced)
            .collect()
    }
}

#[tokio::test]
async fn operator_force_wake_nudges_the_holder_without_reassigning() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let teammate = app.operator("reader", OperatorRole::Teammate).await;
    let a = app.agent(INFRA, "mac").await;
    let task = app
        .wake_task(&a, "Finish the bucket policy", true, None)
        .await;
    app.ready(&a).await;
    let before = app.state.store.get_task(task).await.unwrap().unwrap();
    let mut events = app.state.bus.subscribe();

    let (status, body) = app.force(&teammate, task, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = app.force(&device, task, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["chosen_by"], "holder");
    assert_eq!(body["outcome"], "sent");
    assert_eq!(body["holder"], true);
    assert_eq!(body["agent"], a.agent.id.to_string());

    let after = app.state.store.get_task(task).await.unwrap().unwrap();
    assert_eq!(after.owner_session_id, before.owner_session_id);
    assert_eq!(after.owner_agent_id, before.owner_agent_id);
    assert_eq!(after.status, before.status);
    assert_eq!(after.version, before.version);
    assert_eq!(after.lease_expires_at, before.lease_expires_at);
    assert_eq!(app.forced(task, WakeOutcome::Sent).await, 1);
    let forced = app.wake_forced_events(task).await;
    assert_eq!(forced.len(), 1);
    assert!(
        forced[0]
            .note
            .as_deref()
            .unwrap()
            .starts_with("Owner forced a wake of "),
        "{:?}",
        forced[0].note
    );
    assert_eq!(forced[0].payload.as_ref().unwrap()["chosen_by"], "holder");

    let mut prompt = None;
    while let Ok(e) = events.try_recv() {
        if let Event::WakeRequested {
            session,
            text,
            trigger,
            steer_ok,
            ..
        } = e
            && session == a.session.id
        {
            // Older bridges cannot read `force_wake`: it is a human post on the wire.
            assert_eq!(trigger, WakeTrigger::HumanPost);
            assert!(!steer_ok);
            prompt = Some(text);
        }
    }
    let prompt = prompt.expect("a wake prompt for the holder");
    assert!(prompt.contains("it is not reassigned to you"), "{prompt}");
    assert!(prompt.contains("does not reassign the task"), "{prompt}");
    assert!(
        prompt.contains("[axl from"),
        "the title stays framed: {prompt}"
    );
    assert!(prompt.contains("Finish the bucket policy"), "{prompt}");
}

#[tokio::test]
async fn operator_force_wake_picks_whoever_is_available() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let codex = app.agent_on(INFRA, "box", "codex").await;
    let claude = app.agent_on(INFRA, "mac", "claude-code").await;
    // Open, pinned to claude-code: the codex agent is not eligible. (Made before the
    // sessions are idle, so its own routing wakes nobody.)
    let open = app
        .wake_task(&claude, "Pinned to claude", false, Some("claude-code"))
        .await;
    app.ready(&codex).await;
    app.ready(&claude).await;
    let (status, body) = app.force(&device, open, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["chosen_by"], "available");
    assert_eq!(body["agent"], claude.agent.id.to_string());
    assert_eq!(body["holder"], false);
    let t = app.state.store.get_task(open).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Open);
    assert_eq!(t.owner_session_id, None);

    // A held task whose holder went offline: someone available is woken, the holder keeps it.
    let holder = app.agent_on(INFRA, "laptop", "claude-code").await;
    let held = app
        .wake_task(&holder, "Held by a sleeper", true, None)
        .await;
    app.clock.advance(Duration::minutes(3));
    let spare = app.agent_on(INFRA, "spare", "claude-code").await;
    app.ready(&spare).await;
    let (status, body) = app.force(&device, held, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["chosen_by"], "available");
    assert_eq!(body["agent"], spare.agent.id.to_string());
    assert_eq!(body["note"], "the holder is offline");
    let t = app.state.store.get_task(held).await.unwrap().unwrap();
    assert_eq!(t.owner_session_id, Some(holder.session.id));
    assert!(
        app.wake_forced_events(held).await[0]
            .note
            .as_deref()
            .unwrap()
            .ends_with("the holder is offline")
    );

    // Everyone busy (spare is reserved by its wake): nobody to wake, and why.
    let busy = app
        .wake_task(&spare, "Nobody is free", false, Some("claude-code"))
        .await;
    let (status, body) = app.force(&device, busy, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.starts_with("no_target_available: "), "{error}");
    assert!(error.len() > "no_target_available: ".len(), "{error}");
    assert_eq!(app.forced(busy, WakeOutcome::Sent).await, 0);
}

#[tokio::test]
async fn operator_force_wake_targets_a_chosen_agent_or_refuses() {
    let app = app_with(|c| c.wake_hold_hours = 0).await;
    let device = app.paired("pixel").await;
    let a = app.agent_on(INFRA, "mac", "claude-code").await;
    let b = app.agent_on(INFRA, "box", "claude-code").await;
    let task = app.wake_task(&a, "Held by a", true, None).await;
    app.ready(&a).await;
    app.ready(&b).await;

    let (status, body) = app
        .force(&device, task, json!({ "agent": b.agent.id.to_string() }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["chosen_by"], "you");
    assert_eq!(body["agent"], b.agent.id.to_string());
    assert_eq!(body["holder"], false);
    let t = app.state.store.get_task(task).await.unwrap().unwrap();
    assert_eq!(t.owner_session_id, Some(a.session.id));

    let (status, body) = app
        .force(
            &device,
            task,
            json!({ "agent": AgentId::new().to_string() }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "target_ineligible");

    // The holder offline with holding off: it cannot be reached.
    app.clock.advance(Duration::minutes(3));
    let (status, body) = app
        .force(&device, task, json!({ "target": "holder" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "target_unreachable");

    let done = app.wake_task(&a, "Already over", false, None).await;
    app.state.tasks.cancel(Caller::Human, done).await.unwrap();
    let (status, body) = app.force(&device, done, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "task_not_wakeable");
    assert!(app.wake_forced_events(done).await.is_empty());
}

#[tokio::test]
async fn operator_force_wake_request_id_is_reserved_and_replayed() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let token: axle::domain::TokenId = app.token_id(&device).await.parse().unwrap();
    let a = app.agent(INFRA, "mac").await;
    let task = app.wake_task(&a, "Replay me", true, None).await;
    app.ready(&a).await;
    let path = format!("/v1/operator/tasks/{task}/wake");

    let id = uuid::Uuid::now_v7().to_string();
    let (status, first) = app
        .call(
            "POST",
            &path,
            Some(&device),
            Some(json!({ "request_id": id })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, again) = app
        .call(
            "POST",
            &path,
            Some(&device),
            Some(json!({ "request_id": id })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, first);
    assert_eq!(app.forced(task, WakeOutcome::Sent).await, 1);
    let (status, body) = app
        .call(
            "POST",
            &path,
            Some(&device),
            Some(json!({ "request_id": id, "target": "holder" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "request_id_reused");

    // A reservation a minute old is still in progress; at three minutes it was abandoned.
    // (Made after the first wake, so that wake is not taken for this one's.)
    app.clock.advance(Duration::minutes(2));
    let stale = uuid::Uuid::now_v7();
    assert!(
        app.state
            .store
            .insert_operator_task_dispatch(&axle::store::OperatorTaskDispatch {
                token,
                request_id: stale,
                task,
                payload: json!({ "wake": { "target": null, "agent": null } }).to_string(),
                completed: false,
                created_at: app.clock.now() - Duration::minutes(1),
            })
            .await
            .unwrap()
    );
    let retry = json!({ "request_id": stale.to_string() });
    let (status, body) = app
        .call("POST", &path, Some(&device), Some(retry.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "wake_in_progress");
    app.clock.advance(Duration::minutes(2));
    app.ready(&a).await;
    let (status, body) = app
        .call("POST", &path, Some(&device), Some(retry.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent =
        app.forced(task, WakeOutcome::Sent).await + app.forced(task, WakeOutcome::Deferred).await;
    assert_eq!(sent, 2, "taken over with one send");
    let (status, replay) = app.call("POST", &path, Some(&device), Some(retry)).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay, body);

    // Another abandoned request is not answered with that wake: it is its own, and the
    // session was just woken, so it is refused (and its id freed).
    let other = uuid::Uuid::now_v7();
    assert!(
        app.state
            .store
            .insert_operator_task_dispatch(&axle::store::OperatorTaskDispatch {
                token,
                request_id: other,
                task,
                payload: json!({ "wake": { "target": null, "agent": null } }).to_string(),
                completed: false,
                created_at: app.clock.now() - Duration::minutes(3),
            })
            .await
            .unwrap()
    );
    let (status, body) = app
        .call(
            "POST",
            &path,
            Some(&device),
            Some(json!({ "request_id": other.to_string() })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "wake_too_recent");

    // A refusal frees its id.
    let refused = uuid::Uuid::now_v7();
    let (status, body) = app
        .call(
            "POST",
            &path,
            Some(&device),
            Some(json!({ "request_id": refused.to_string(), "agent": AgentId::new().to_string() })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        app.state
            .store
            .operator_task_dispatch(token, refused)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_second_forced_wake_within_a_minute_is_refused() {
    let app = app().await;
    let device = app.paired("pixel").await;
    let a = app.agent_on(INFRA, "mac", "claude-code").await;
    let b = app.agent_on(INFRA, "box", "claude-code").await;
    let task = app.wake_task(&a, "Not so fast", true, None).await;
    app.ready(&a).await;
    app.ready(&b).await;

    let (status, body) = app.force(&device, task, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.clock.advance(Duration::seconds(30));
    let (status, body) = app.force(&device, task, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "wake_too_recent");
    let (status, body) = app
        .force(&device, task, json!({ "agent": b.agent.id.to_string() }))
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "another agent is not limited: {body}"
    );
    app.clock.advance(Duration::seconds(31));
    let (status, body) = app.force(&device, task, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A task the human created in `project`.
async fn human_task(app: &App, project: ProjectId, title: &str) -> TaskId {
    app.state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project,
                title: title.into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap()
        .id
}

// The task page's panels (`docs/operator-api.md`): links, parent, projects, estimate,
// history paging, checks and the delivery actions, as the human via a device; a teammate
// reads them and is refused the writes.
stream_matrix!(
    task_page_panels_are_the_humans_via_the_device,
    untuned,
    |app: App| async move {
        let infra = app.agent(INFRA, "mac").await.agent.project_id.unwrap();
        let web = app.agent(WEB, "mini").await.agent.project_id.unwrap();
        let device = app.paired("pixel").await;
        let viewer = app.operator("viewer", OperatorRole::Teammate).await;
        let a = human_task(&app, infra, "Rotate the keys").await;
        let b = human_task(&app, infra, "Audit the vault").await;
        let at = |id: TaskId, what: &str| format!("/v1/operator/tasks/{id}/{what}");
        let post = |path: String, token: String, body: Value| {
            let app = &app;
            async move { app.call("POST", &path, Some(&token), Some(body)).await }
        };
        let detail = |id: TaskId| {
            let app = &app;
            let device = device.clone();
            async move {
                let (status, d) = app
                    .call(
                        "GET",
                        &format!("/v1/operator/tasks/{id}"),
                        Some(&device),
                        None,
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{d}");
                d
            }
        };

        // A teammate reads, and is refused every write.
        let (status, body) = post(
            at(a, "related"),
            viewer.clone(),
            json!({"task": b.to_string(), "kind": "relates"}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "insufficient_role");

        // Related: added, refused with a kind it does not know, removed.
        let (status, body) = post(
            at(a, "related"),
            device.clone(),
            json!({"task": b.to_string(), "kind": "relates"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let d = detail(a).await;
        assert_eq!(d["related"][0]["task_id"], b.to_string(), "{d}");
        assert_eq!(d["related"][0]["kind"], "relates");
        let (status, body) = post(
            at(a, "related"),
            device.clone(),
            json!({"task": b.to_string(), "kind": "sibling"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = post(
            at(a, &format!("related/{b}/remove")),
            device.clone(),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(detail(a).await["related"].as_array().unwrap().is_empty());

        // Parent, then the parent's children; a task is never its own parent.
        let (status, body) = post(
            at(b, "parent"),
            device.clone(),
            json!({"parent": a.to_string()}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["parent_id"], a.to_string());
        let (status, kids) = app
            .call("GET", &at(a, "children"), Some(&viewer), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{kids}");
        assert_eq!(kids["tasks"][0]["id"], b.to_string(), "{kids}");
        let (status, body) = post(
            at(a, "parent"),
            device.clone(),
            json!({"parent": a.to_string()}),
        )
        .await;
        assert!(status.is_client_error(), "{status} {body}");
        let (status, _) = app
            .call("GET", &at(TaskId::new(), "children"), Some(&viewer), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A participating project, by key; an unknown one is a 404.
        let (status, body) = post(at(a, "projects"), device.clone(), json!({"project": WEB})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(detail(a).await["projects"], json!([web.to_string()]));
        let (status, _) = post(
            at(a, "projects"),
            device.clone(),
            json!({"project": "github.com/acme/none"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Estimate: a new size with its rationale; a size it does not know is a 422.
        let (status, body) = post(
            at(a, "estimate"),
            device.clone(),
            json!({"size": "L", "rationale": "three services", "requirements": ["rust"]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["size"], "L");
        assert_eq!(body["requirements"], json!(["rust"]));
        let (status, _) = post(
            at(a, "estimate"),
            device.clone(),
            json!({"size": "huge", "rationale": "x"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // History pages newest first, each event once; a cursor it cannot read is a 422.
        let total = detail(a).await["events"].as_array().unwrap().len();
        assert!(total >= 3, "{total}");
        let mut seen = Vec::new();
        let mut before: Option<String> = None;
        loop {
            let q = before
                .as_ref()
                .map_or(String::new(), |b| format!("&before={b}"));
            let (status, page) = app
                .call(
                    "GET",
                    &format!("{}?limit=2{q}", at(a, "events")),
                    Some(&viewer),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            for e in page["events"].as_array().unwrap() {
                seen.push(e["id"].as_str().unwrap().to_string());
            }
            match page["next"].as_str() {
                Some(n) => before = Some(n.to_string()),
                None => break,
            }
        }
        assert_eq!(seen.len(), total);
        let (status, _) = app
            .call(
                "GET",
                &format!("{}?before=nope", at(a, "events")),
                Some(&viewer),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Checks: none recorded.
        let (status, checks) = app.call("GET", &at(a, "checks"), Some(&viewer), None).await;
        assert_eq!(status, StatusCode::OK, "{checks}");
        assert_eq!(checks["state"], "absent");

        // Delivery: a URL that is no PR is a 422; Recheck without a GitHub source and
        // Advance off delivery are 409s.
        let (status, body) = post(at(a, "pr"), device.clone(), json!({"url": "not a pr"})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = post(at(a, "recheck"), device.clone(), json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = post(at(a, "advance"), device.clone(), json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Stale guards: a spec change that is not the pending one, a plan with nothing
        // pending, a continuation or handoff without an owner session.
        let (status, body) = post(
            at(a, "spec-change/approve"),
            device.clone(),
            json!({"proposal": uuid::Uuid::now_v7().to_string()}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "spec_change_changed");
        let (status, body) = post(
            at(a, "plan/stop"),
            device.clone(),
            json!({"plan": uuid::Uuid::now_v7().to_string()}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "nothing_pending");
        let (status, body) = post(
            at(a, "limit-continue/cancel"),
            device.clone(),
            json!({"wait_id": "w1"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = post(at(a, "handoff"), device.clone(), json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = post(
            at(a, "auto-merge"),
            device.clone(),
            json!({"pr": 7, "paused": true}),
        )
        .await;
        assert!(status.is_client_error(), "{status} {body}");
    }
);

// Hand off: the owner session is asked, only the one you read; its live handoff is then
// on the task and Cancel ends it once.
stream_matrix!(
    a_task_hands_off_its_owner_session,
    untuned,
    |app: App| async move {
        let agent = app.agent(INFRA, "mac").await;
        let device = app.paired("pixel").await;
        let id = human_task(&app, agent.agent.project_id.unwrap(), "Rotate the keys").await;
        app.state.tasks.claim(&agent, id).await.unwrap();
        let at = |what: &str| format!("/v1/operator/tasks/{id}/{what}");
        let (status, body) = app
            .call(
                "POST",
                &at("handoff"),
                Some(&device),
                Some(json!({"session": SessionId::new().to_string()})),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "owner_changed");
        let (status, body) = app
            .call(
                "POST",
                &at("handoff"),
                Some(&device),
                Some(json!({"session": agent.session.id.to_string()})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, d) = app
            .call(
                "GET",
                &format!("/v1/operator/tasks/{id}"),
                Some(&device),
                None,
            )
            .await;
        assert!(d["handoff"].is_string(), "{d}");
        assert_eq!(d["task"]["owner_session_id"], agent.session.id.to_string());
        let (status, body) = app
            .call("POST", &at("handoff/cancel"), Some(&device), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = app
            .call("POST", &at("handoff/cancel"), Some(&device), None)
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }
);

fn spec(then: &str) -> axle::service::specs::Spec {
    axle::service::specs::Spec {
        name: "keys-rotate".into(),
        given: "an old key".into(),
        when: "the job runs".into(),
        then: then.into(),
        run: "true".into(),
    }
}

// A spec change the holder proposes is on the task and its Needs you card, with both sets
// of specs; approving the proposal read replaces the approved specs.
stream_matrix!(
    a_pending_spec_change_is_read_then_approved,
    untuned,
    |app: App| async move {
        let agent = app.agent(INFRA, "mac").await;
        let device = app.paired("pixel").await;
        let id = app
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: agent.agent.project_id.unwrap(),
                    title: "Rotate the keys".into(),
                    requires_plan: Some(true),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id;
        app.state.tasks.claim(&agent, id).await.unwrap();
        let (_, plan) = app
            .state
            .tasks
            .propose_plan_on(
                &agent,
                id,
                "1. rotate".into(),
                None,
                None,
                vec![spec("a new key")],
            )
            .await
            .unwrap();
        let task = format!("/v1/operator/tasks/{id}");
        let (status, body) = app
            .call(
                "POST",
                &format!("{task}/plan/approve"),
                Some(&device),
                Some(json!({"plan": plan.id.to_string()})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, detail) = app.call("GET", &task, Some(&device), None).await;
        assert_eq!(detail["pending_spec_change"], Value::Null, "{detail}");

        app.state
            .tasks
            .propose_spec_change(
                &agent,
                id,
                "the key lives in the vault".into(),
                vec![spec("a vault key")],
            )
            .await
            .unwrap();
        let (status, detail) = app.call("GET", &task, Some(&device), None).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        let change = &detail["pending_spec_change"];
        assert_eq!(change["reason"], "the key lives in the vault", "{change}");
        assert_eq!(change["proposer_agent_id"], agent.agent.id.to_string());
        assert_eq!(change["proposed"][0]["then"], "a vault key");
        assert_eq!(change["current"][0]["then"], "a new key");
        let proposal = change["proposal"].as_str().unwrap().to_string();
        let (_, needs) = app
            .call("GET", "/v1/operator/needs", Some(&device), None)
            .await;
        let card = needs["needs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["need"] == "spec-change")
            .unwrap_or_else(|| panic!("a spec-change card: {needs}"));
        assert_eq!(card["pending_spec_change"]["proposal"], proposal.as_str());

        let (status, body) = app
            .call(
                "POST",
                &format!("{task}/spec-change/approve"),
                Some(&device),
                Some(json!({"proposal": proposal})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, detail) = app.call("GET", &task, Some(&device), None).await;
        assert_eq!(detail["pending_spec_change"], Value::Null, "{detail}");
        let events = app.state.store.task_events(id).await.unwrap();
        let approved = axle::service::specs::approved(&events)
            .map(axle::service::specs::of)
            .unwrap();
        assert_eq!(approved[0].then, "a vault key");
    }
);

stream_matrix!(
    chat_agents_conversation_and_read,
    untuned,
    |app: App| async move {
        use axle::domain::{Actor, Address};
        use axle::service::messages::NewMessage;

        let device = app.paired("pixel").await;
        let teammate = app.operator("viewer", OperatorRole::Teammate).await;
        let agent = app.agent(INFRA, "mac").await;
        let id = agent.agent.id;
        let (status, sent) = app
            .call(
                "POST",
                "/v1/operator/messages",
                Some(&device),
                Some(json!({"to": format!("agent:{id}"), "body": "hello"})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{sent}");
        app.clock.advance(Duration::seconds(1));
        let asked = app
            .state
            .messages
            .send_with_options(
                &Actor::Agent(id, agent.session.id),
                NewMessage {
                    to: Address::Human,
                    subject: None,
                    body: "**Ship** it? <script>alert(1)</script>".into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
                &["Yes".to_string(), "No".to_string()],
            )
            .await
            .unwrap();

        // The list: the agent, waiting on you (its last message asks), one unread.
        let (status, list) = app
            .call("GET", "/v1/operator/chats/agents", Some(&device), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let row = &list["agents"][0];
        assert_eq!(row["agent"]["id"], id.to_string());
        assert_eq!(row["agent"]["host"], "mac");
        assert_eq!(row["agent"]["state"], "waiting_on_you");
        assert_eq!(row["agent"]["queues"], false);
        assert_eq!(row["unread"], 1);
        assert_eq!(row["last"]["direction"], "from_agent");
        // Plain text: markdown and tags stripped.
        assert_eq!(row["last"]["text"], "Ship it? alert(1)");

        // The conversation: oldest first, the agent's markdown rendered safely.
        let path = format!("/v1/operator/chats/agents/{id}");
        let (status, conv) = app.call("GET", &path, Some(&device), None).await;
        assert_eq!(status, StatusCode::OK, "{conv}");
        assert_eq!(conv["agent"]["id"], id.to_string());
        assert_eq!(conv["older"], Value::Null);
        let msgs = conv["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "{conv}");
        assert_eq!(msgs[0]["id"], sent["id"]);
        assert_eq!(msgs[0]["direction"], "to_agent");
        assert_eq!(msgs[0]["receipt"], "sent");
        assert_eq!(msgs[1]["id"], asked.id.to_string());
        assert_eq!(msgs[1]["options"], json!(["Yes", "No"]));
        assert_eq!(msgs[1]["unread"], true);
        assert_eq!(msgs[1]["receipt"], Value::Null);
        let html = msgs[1]["html"].as_str().unwrap();
        assert!(html.contains("<strong>Ship</strong>"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");

        // Reading is its own write: the GET marked nothing.
        let read = format!("{path}/read");
        let (status, done) = app
            .call("POST", &read, Some(&device), Some(json!({})))
            .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert_eq!(done["read"], 1);
        let (_, done) = app
            .call("POST", &read, Some(&device), Some(json!({})))
            .await;
        assert_eq!(done["read"], 0);
        let (_, list) = app
            .call("GET", "/v1/operator/chats/agents", Some(&device), None)
            .await;
        assert_eq!(list["agents"][0]["unread"], 0);

        // Chats are the device's: a teammate is refused; unknown ids are 404.
        for (method, p) in [
            ("GET", "/v1/operator/chats/agents".to_string()),
            ("GET", path.clone()),
            ("POST", read.clone()),
        ] {
            let (status, body) = app.call(method, &p, Some(&teammate), Some(json!({}))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{p}: {body}");
        }
        let nobody = AgentId::new();
        for (method, p) in [
            ("GET", format!("/v1/operator/chats/agents/{nobody}")),
            ("POST", format!("/v1/operator/chats/agents/{nobody}/read")),
            ("GET", format!("{path}?before=not-a-message")),
        ] {
            let (status, body) = app.call(method, &p, Some(&device), Some(json!({}))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{p}: {body}");
        }
    }
);

// ---------------------------------------------------------------- needs you: the React page's routes

fn card<'a>(needs: &'a Value, need: &str) -> &'a Value {
    needs["needs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["need"] == need)
        .unwrap_or_else(|| panic!("a {need} card: {needs}"))
}

store_matrix!(needs_you_sources_stalls_and_done_ack, |store: Arc<
    dyn axle::store::Store,
>| async move {
    use axle::store::{
        DelegationActivity, DelegationDispatch, DelegationStatus, PendingChangeWrite,
    };
    let app = serve(store, None, "sqlite::memory:", |_| {});
    let device = app.paired("pixel").await;
    let teammate = app.operator("reader", OperatorRole::Teammate).await;
    let store = &app.state.store;
    let now = app.clock.now();

    // A plugin install and a plugin commit card, decided by their change id.
    let install = uuid::Uuid::now_v7();
    let commit = uuid::Uuid::now_v7();
    for (id, kind) in [(install, "source_install"), (commit, "plugin_commit")] {
        store
            .create_pending_change(&PendingChangeWrite {
                id,
                kind: kind.into(),
                subject: format!("acme/{kind} @ {}", "0".repeat(40)),
                from_value: None,
                to_value: Some(json!({"skills": [], "external": [], "dropped": []})),
                snapshot_id: None,
                created_at: now,
            })
            .await
            .unwrap();
    }
    let (status, needs) = app
        .call("GET", "/v1/operator/needs", Some(&device), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{needs}");
    let c = card(&needs, "source-install");
    assert_eq!(c["change_id"], install.to_string(), "{c}");
    assert!(c["href"].is_string(), "{c}");
    assert!(needs["snoozed"].as_array().unwrap().is_empty());
    assert_eq!(
        card(&needs, "plugin-commit")["change_id"],
        commit.to_string()
    );

    // A teammate may not decide; a device may, once.
    let approve = format!("/v1/operator/sources/pending/{install}/approve");
    let (status, _) = app
        .call("POST", &approve, Some(&teammate), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = app
        .call("POST", &approve, Some(&device), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = app
        .call("POST", &approve, Some(&device), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no longer open: {body}");
    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/sources/pending/{commit}/reject"),
            Some(&device),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(store.open_pending_changes().await.unwrap().is_empty());
    let (status, _) = app
        .call(
            "POST",
            &format!(
                "/v1/operator/sources/updates/{}/approve",
                uuid::Uuid::now_v7()
            ),
            Some(&device),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A stalled delegation: re-dispatch, then release (marked lost). A task cannot be
    // re-dispatched.
    let by = app.agent(INFRA, "mac").await;
    let d = store
        .record_delegation(&DelegationDispatch {
            session: by.session.id,
            agent: by.agent.id,
            project: by.agent.project_id,
            call_id: Some("c1"),
            description: "review the store",
            brief: "go",
            model: None,
            subagent_type: Some("Explore"),
            isolation: None,
            task_hints: &[],
            launch: None,
            now,
        })
        .await
        .unwrap();
    store
        .delegation_activity(&DelegationActivity {
            session: by.session.id,
            harness_agent_id: "ag-1",
            agent_type: None,
            tool: Some("Grep"),
            start: false,
            finish: false,
            reopen: false,
            output_path: None,
            now,
        })
        .await
        .unwrap();
    app.clock.advance(Duration::minutes(31));
    let (_, needs) = app
        .call("GET", "/v1/operator/needs", Some(&device), None)
        .await;
    let stall = &card(&needs, "stalled")["stall"];
    assert_eq!(stall["kind"], "delegation", "{needs}");
    assert_eq!(stall["id"], d.id.to_string());
    assert_eq!(stall["can_redispatch"], true);
    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/stalls/delegation/{}/redispatch", d.id),
            Some(&device),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = app
        .call(
            "POST",
            &format!("/v1/operator/stalls/task/{}/redispatch", d.id),
            Some(&device),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = app
        .call(
            "POST",
            &format!("/v1/operator/stalls/nothing/{}/release", d.id),
            Some(&device),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = app
        .call(
            "POST",
            &format!("/v1/operator/stalls/delegation/{}/release", d.id),
            Some(&device),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let lost = store
        .get_delegation(d.id, app.clock.now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lost.status, DelegationStatus::Lost);

    // Bulk done ack: exactly the listed finished tasks; a bad id refuses them all.
    let mut done = Vec::new();
    for title in ["one", "two", "three"] {
        let t = app
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    title: title.into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        app.state.tasks.claim(&by, t.id).await.unwrap();
        app.state
            .tasks
            .complete(&by, t.id, axle::service::tasks::Completion::default())
            .await
            .unwrap();
        done.push(t.id);
    }
    let acked = |id: TaskId| async move {
        store
            .get_task(id)
            .await
            .unwrap()
            .unwrap()
            .acked_at
            .is_some()
    };
    let (status, _) = app
        .call(
            "POST",
            "/v1/operator/done/ack",
            Some(&device),
            Some(json!({"ids": [done[0].to_string(), "nope"]})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!acked(done[0]).await);
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/done/ack",
            Some(&device),
            Some(json!({"ids": [done[0].to_string(), done[1].to_string()]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(acked(done[0]).await && acked(done[1]).await);
    assert!(!acked(done[2]).await, "only the listed tasks");
});
