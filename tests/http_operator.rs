//! `/v1/operator/*` and operator tokens over HTTP
//! (`docs/superpowers/specs/2026-12-23-public-operator-api-design.md`): which token kind
//! reaches which routes, phone pairing through `/v1/enroll`, the operator device login with
//! the role its approval chose, and revoking an operator token.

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
    let store = Arc::new(SqliteStore::from_pool(pool).await.unwrap());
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
