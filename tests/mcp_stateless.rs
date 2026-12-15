//! `/mcp` is stateless: two server instances on one store (two replicas behind a load
//! balancer) serve one client's MCP requests alternately, with no `initialize` on the
//! second and no session error, on both backends.

#[macro_use]
mod common;

use std::collections::HashMap;
use std::future::IntoFuture;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::http::{AppState, router};
use axle::store::Store;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Request};
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, ProtocolVersion,
};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};
use time::macros::datetime;
use tower::ServiceExt as _;

const PROJECT: &str = "github.com/reyemtech/axle";
const PROTOCOL: &str = "2025-06-18";

fn state(store: Arc<dyn Store>) -> AppState {
    let clock = Arc::new(TestClock::new(datetime!(2026-12-14 9:00 UTC)));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    AppState::new(store, clock, config)
}

/// Serves `app` on a fresh loopback port; returns its `/mcp` URL.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

/// Two replicas on `store` and a bearer token both accept.
async fn replicas(store: Arc<dyn Store>) -> (Router, Router, String) {
    let a = state(store.clone());
    let b = state(store);
    let token = a.auth.create("test").await.unwrap().1;
    (router(a), router(b), token)
}

/// The JSON-RPC message in an `/mcp` response body (plain JSON or the last SSE `data:`).
fn rpc(body: &str) -> Value {
    let data = body
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .rfind(|d| !d.is_empty());
    serde_json::from_str(data.unwrap_or(body))
        .unwrap_or_else(|e| panic!("not a JSON-RPC message ({e}): {body}"))
}

/// One raw POST to `url`: the identity headers a bridge sends, no `Mcp-Session-Id`.
async fn post(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    session: &str,
    payload: Value,
) -> reqwest::Response {
    http.post(url)
        .bearer_auth(token)
        .header("x-axl-project", PROJECT)
        .header("x-axl-host", "mac")
        .header("x-axl-harness", "claude-code")
        .header("x-axl-session", session)
        .header("mcp-protocol-version", PROTOCOL)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&payload)
        .send()
        .await
        .unwrap()
}

/// A tool call's JSON text, asserting the call succeeded.
async fn call(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    session: &str,
    id: u64,
    name: &str,
    args: Value,
) -> Value {
    let res = post(
        http,
        url,
        token,
        session,
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": name, "arguments": args}}),
    )
    .await;
    let status = res.status();
    let body = res.text().await.unwrap();
    assert!(status.is_success(), "{name} on {url}: {status} {body}");
    let msg = rpc(&body);
    assert!(msg.get("error").is_none(), "{name} on {url}: {msg}");
    let result = &msg["result"];
    assert_ne!(result["isError"], json!(true), "{name} on {url}: {result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{name} is not JSON ({e}): {text}"))
}

store_matrix!(
    raw_calls_alternate_between_replicas_without_a_session,
    |store: Arc<dyn Store>| async move {
        let (a, b, token) = replicas(store).await;
        let (a, b) = (serve(a).await, serve(b).await);
        let http = reqwest::Client::new();
        let session = uuid::Uuid::now_v7().to_string();

        // initialize on A only: answered, and no transport session is handed out.
        let res = post(
            &http,
            &a,
            &token,
            &session,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": PROTOCOL, "capabilities": {},
                "clientInfo": {"name": "axle-test", "version": "0"}}}),
        )
        .await;
        assert!(res.status().is_success(), "initialize: {}", res.status());
        assert!(
            res.headers().get("mcp-session-id").is_none(),
            "a stateless server hands out no Mcp-Session-Id"
        );
        let init = rpc(&res.text().await.unwrap());
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL, "{init}");

        // B never saw an initialize; it serves the call anyway, as the same caller.
        let on_b = call(&http, &b, &token, &session, 2, "whoami", json!({})).await;
        let on_a = call(&http, &a, &token, &session, 3, "whoami", json!({})).await;
        assert_eq!(on_a["session"], on_b["session"]);
        assert_eq!(on_a["session"], json!(session));
        assert_eq!(on_a["agent"], format!("{PROJECT}/mac/claude-code"));

        // A write on one replica is read on the other: the store is the only state.
        let created = call(
            &http,
            &b,
            &token,
            &session,
            4,
            "task_create",
            json!({"title": "served by either replica", "body": "any replica"}),
        )
        .await;
        let id = created["id"].as_str().expect("task id").to_string();
        let claimed = call(
            &http,
            &a,
            &token,
            &session,
            5,
            "task_claim",
            json!({"id": id}),
        )
        .await;
        assert_eq!(claimed["id"], json!(id), "{claimed}");
        let got = call(
            &http,
            &b,
            &token,
            &session,
            6,
            "task_get",
            json!({"id": id}),
        )
        .await;
        assert_eq!(got["task"]["id"], json!(id), "{got}");
        assert_eq!(got["task"]["status"], claimed["status"], "{got}");
        assert_ne!(got["task"]["status"], "open", "{got}");

        // A stale Mcp-Session-Id (from an older, stateful server) is ignored, not a 404.
        let res = http
            .post(&a)
            .bearer_auth(&token)
            .header("x-axl-session", &session)
            .header("mcp-session-id", "gone-after-a-restart")
            .header("mcp-protocol-version", PROTOCOL)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"}))
            .send()
            .await
            .unwrap();
        assert!(
            res.status().is_success(),
            "stale session id: {}",
            res.status()
        );
        assert!(rpc(&res.text().await.unwrap())["result"]["tools"].is_array());

        // Nothing is pushed over /mcp: no standalone GET stream, no session to DELETE.
        for method in [reqwest::Method::GET, reqwest::Method::DELETE] {
            let res = http
                .request(method.clone(), &b)
                .bearer_auth(&token)
                .header("accept", "text/event-stream")
                .send()
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                reqwest::StatusCode::METHOD_NOT_ALLOWED,
                "{method}"
            );
        }
    }
);

/// A load balancer in front of `replicas`: request `n` goes to replica `n % len`.
fn round_robin(replicas: Vec<Router>, served: Arc<Vec<AtomicUsize>>) -> Router {
    let next = Arc::new(AtomicUsize::new(0));
    Router::new().fallback(move |req: Request<Body>| {
        let i = next.fetch_add(1, Ordering::SeqCst) % replicas.len();
        served[i].fetch_add(1, Ordering::SeqCst);
        replicas[i].clone().oneshot(req)
    })
}

store_matrix!(
    rmcp_client_behind_round_robin_keeps_working,
    |store: Arc<dyn Store>| async move {
        let (a, b, token) = replicas(store).await;
        let served = Arc::new(vec![AtomicUsize::new(0), AtomicUsize::new(0)]);
        let url = serve(round_robin(vec![a, b], served.clone())).await;
        let session = uuid::Uuid::now_v7().to_string();
        let headers: HashMap<HeaderName, HeaderValue> = [
            ("x-axl-project", PROJECT),
            ("x-axl-host", "mac"),
            ("x-axl-harness", "codex"),
            ("x-axl-session", session.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| {
            (
                HeaderName::from_static(k),
                HeaderValue::from_str(v).unwrap(),
            )
        })
        .collect();
        // The bridge's client: rmcp's Streamable HTTP transport, session-era protocol.
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url.as_str())
                .auth_header(token)
                .custom_headers(headers),
        );
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("axle-test", "0"),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
        .serve(transport)
        .await
        .expect("initialize through the balancer");

        let tools = client.list_all_tools().await.expect("tools/list");
        assert!(tools.iter().any(|t| t.name == "whoami"));
        for _ in 0..6 {
            let result = client
                .call_tool(CallToolRequestParams::new("whoami"))
                .await
                .expect("whoami on either replica");
            assert_ne!(result.is_error, Some(true), "{result:?}");
            let text = &result.content[0].as_text().unwrap().text;
            let me: Value = serde_json::from_str(text).unwrap();
            assert_eq!(me["session"], json!(session));
        }
        assert!(!client.is_closed(), "the client never lost its connection");
        let counts: Vec<usize> = served.iter().map(|c| c.load(Ordering::SeqCst)).collect();
        assert!(
            counts.iter().all(|&n| n >= 3),
            "both replicas served requests: {counts:?}"
        );
        client.cancel().await.unwrap();
    }
);
