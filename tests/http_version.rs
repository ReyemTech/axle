//! The version handshake on the server: every response carries `X-Axl-Server-Version` and
//! `X-Axl-Min-Client`; `/v1` and `/mcp` refuse a client below `MIN_CLIENT` with 426.

use std::sync::Arc;

use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::{AppState, router};
use axle::store::sqlite::SqliteStore;
use axle::version::{MIN_CLIENT, VERSION};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

struct App {
    state: AppState,
    router: Router,
}

async fn app() -> App {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let store = Arc::new(SqliteStore::from_pool(pool).await.unwrap());
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    App {
        router: router(state.clone()),
        state,
    }
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    fn assert_versions(&self, what: &str) {
        assert_eq!(
            self.headers.get("x-axl-server-version").unwrap(),
            VERSION,
            "{what}"
        );
        assert_eq!(
            self.headers.get("x-axl-min-client").unwrap(),
            MIN_CLIENT,
            "{what}"
        );
    }
}

impl App {
    async fn send(&self, req: Request<Body>) -> Reply {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn get(&self, path: &str, client: Option<&str>, token: Option<&str>) -> Reply {
        let mut req = Request::get(path);
        if let Some(c) = client {
            req = req.header("x-axl-client-version", c);
        }
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        self.send(req.body(Body::empty()).unwrap()).await
    }
}

fn mcp_initialize(client: Option<&str>, token: &str) -> Request<Body> {
    let mut req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::HOST, "127.0.0.1:7420");
    if let Some(c) = client {
        req = req.header("x-axl-client-version", c);
    }
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "t", "version": "0" }
        }
    });
    req.body(Body::from(body.to_string())).unwrap()
}

#[tokio::test]
async fn every_response_carries_the_versions() {
    let app = app().await;
    let token = app.state.auth.create("t").await.unwrap().1;

    for probe in ["/healthz", "/readyz"] {
        let r = app.get(probe, None, None).await;
        assert_eq!(r.status, StatusCode::OK, "{probe}");
        assert_eq!(r.body, "ok", "{probe}: the probe body is unchanged");
        r.assert_versions(probe);
    }
    // Errors and the UI carry them too.
    let r = app.get("/v1/whoami", None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    r.assert_versions("401");
    app.get("/ui", None, None).await.assert_versions("/ui");
    let r = app.send(mcp_initialize(None, &token)).await;
    assert!(r.status.is_success(), "{} {}", r.status, r.body);
    r.assert_versions("/mcp");
}

#[tokio::test]
async fn whoami_reports_min_client() {
    let app = app().await;
    let token = app.state.auth.create("laptop").await.unwrap().1;
    let r = app.get("/v1/whoami", Some(VERSION), Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = r.json();
    assert_eq!(body["version"], VERSION);
    assert_eq!(body["min_client"], MIN_CLIENT);
    assert_eq!(body["label"], "laptop");
}

#[tokio::test]
async fn a_client_below_min_client_gets_426() {
    let app = app().await;
    let token = app.state.auth.create("t").await.unwrap().1;
    let check = |r: &Reply, what: &str| {
        assert_eq!(r.status, StatusCode::UPGRADE_REQUIRED, "{what}: {}", r.body);
        let body = r.json();
        assert_eq!(body["error"], "client_too_old", "{what}");
        assert_eq!(body["min_client"], MIN_CLIENT, "{what}");
        assert_eq!(body["server_version"], VERSION, "{what}");
        let detail = body["detail"].as_str().unwrap();
        assert!(
            detail.contains("axl upgrade") && detail.contains("0.0.1"),
            "{what}: {detail}"
        );
        r.assert_versions(what);
    };
    check(
        &app.get("/v1/whoami", Some("0.0.1"), Some(&token)).await,
        "authenticated /v1",
    );
    // Before the token check: no token, a 426 all the same.
    check(
        &app.get("/v1/whoami", Some("0.0.1"), None).await,
        "no token",
    );
    // The unauthenticated /v1 routes too.
    let enroll = Request::post("/v1/enroll")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-axl-client-version", "0.0.1")
        .body(Body::from(
            json!({"code": "AAAAA-BBBBB", "host": "m"}).to_string(),
        ))
        .unwrap();
    check(&app.send(enroll).await, "enroll");
    check(
        &app.send(mcp_initialize(Some("0.0.1"), &token)).await,
        "/mcp",
    );
    // Probes never refuse.
    let r = app.get("/healthz", Some("0.0.1"), None).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn current_newer_missing_and_garbage_versions_pass() {
    let app = app().await;
    let token = app.state.auth.create("t").await.unwrap().1;
    for client in [
        Some(VERSION),
        Some(MIN_CLIENT),
        Some("999.0.0"),
        Some("junk"),
        None,
    ] {
        let r = app.get("/v1/whoami", client, Some(&token)).await;
        assert_eq!(r.status, StatusCode::OK, "{client:?}: {}", r.body);
        let r = app.send(mcp_initialize(client, &token)).await;
        assert!(r.status.is_success(), "{client:?}: {} {}", r.status, r.body);
    }
}
