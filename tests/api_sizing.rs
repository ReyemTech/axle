//! Task sizing and agent fit on the agent-facing surfaces (sizing stage 4): the MCP tools
//! (`task_create`, `task_update`, `task_get`, `task_list`, `fetch_inbox`, `task_claim`,
//! `capability_profile`) over a real rmcp client, and `/v1` (`/v1/tasks`, `/v1/profile`,
//! `/v1/tasks/recommended`), on both backends. The rules themselves are pinned in
//! `tests/service_sizing.rs`; these check that the surfaces carry them.

#[macro_use]
mod common;

use std::collections::HashMap;
use std::future::IntoFuture;
use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::SessionId;
use axle::http::{AppState, router};
use axle::store::Store;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Request, StatusCode, header};
use http_body_util::BodyExt;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, ProtocolVersion,
};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use time::macros::datetime;
use tower::ServiceExt as _;

const PROJECT: &str = "github.com/reyemtech/axle";
const SECRET: &str = "PRIVATE-NOTE-7f3a";

struct Server {
    url: String,
    token: String,
    state: AppState,
    router: Router,
}

type Client = RunningService<RoleClient, ClientConfig>;

async fn start(store: Arc<dyn Store>) -> Server {
    let clock = Arc::new(TestClock::new(datetime!(2026-12-17 9:00 UTC)));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock, config);
    let token = state.auth.create("test").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = router(state.clone());
    tokio::spawn(axum::serve(listener, router.clone()).into_future());
    Server {
        url,
        token,
        state,
        router,
    }
}

impl Server {
    /// An MCP client for agent `(PROJECT, host, claude-code)` with its own session.
    async fn agent(&self, host: &str) -> Client {
        let session = uuid::Uuid::now_v7().to_string();
        let headers: HashMap<HeaderName, HeaderValue> = [
            ("x-axl-project", PROJECT),
            ("x-axl-host", host),
            ("x-axl-harness", "claude-code"),
            ("x-axl-session", session.as_str()),
        ]
        .iter()
        .map(|(k, v)| {
            (
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            )
        })
        .collect();
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(self.url.as_str())
                .auth_header(self.token.clone())
                .custom_headers(headers),
        );
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("axle-test", "0"),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
        .serve(transport)
        .await
        .expect("connect mcp client")
    }

    async fn http(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let req = req
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Registers a `/v1` session for `(PROJECT, host, claude-code)` under `token`.
    async fn register(&self, token: &str, host: &str) -> SessionId {
        let session = SessionId::new();
        let (status, body) = self
            .http(
                token,
                "POST",
                "/v1/register",
                Some(json!({
                    "session_id": session,
                    "host": host,
                    "harness": "claude-code",
                    "project_key": PROJECT,
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        session
    }
}

/// Calls `name` and returns `(is_error, text)`.
async fn call(client: &Client, name: &str, args: Value) -> (bool, String) {
    let args = args.as_object().cloned().unwrap_or_default();
    let result = client
        .call_tool(CallToolRequestParams::new(name.to_string()).with_arguments(args))
        .await
        .unwrap_or_else(|e| panic!("{name} failed at the transport: {e}"));
    let text = result
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    (result.is_error.unwrap_or(false), text)
}

async fn ok(client: &Client, name: &str, args: Value) -> Value {
    let (is_error, text) = call(client, name, args).await;
    assert!(!is_error, "{name} returned an error: {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}: {text}"))
}

async fn err(client: &Client, name: &str, args: Value) -> String {
    let (is_error, text) = call(client, name, args).await;
    assert!(is_error, "{name} should have failed: {text}");
    text
}

async fn create(client: &Client, args: Value) -> Value {
    let mut base = json!({"title": "Sized work", "body": "Do it."});
    base.as_object_mut()
        .unwrap()
        .extend(args.as_object().cloned().unwrap_or_default());
    ok(client, "task_create", base).await
}

store_matrix!(legacy_create_defaults_and_lists_show_size, |store: Arc<
    dyn Store,
>| async move {
    let server = start(store).await;
    let a = server.agent("mac").await;
    let legacy = create(&a, json!({})).await;
    assert_eq!(legacy["size"], "M");
    assert_eq!(legacy["requirements"], json!([]));

    let sized = create(
        &a,
        json!({
            "size": "l",
            "estimate_rationale": "Two backends and a migration.",
            "requirements": ["rust", "postgres", "rust"],
        }),
    )
    .await;
    assert_eq!(sized["size"], "L");
    assert_eq!(sized["requirements"], json!(["postgres", "rust"]));

    let list = ok(&a, "task_list", json!({})).await;
    let sizes: Vec<&str> = list["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["size"].as_str().unwrap())
        .collect();
    assert_eq!(sizes, ["M", "L"]);

    // The creator's estimate is the first entry of the history, its rationale framed.
    let got = ok(&a, "task_get", json!({"id": sized["id"]})).await;
    let history = got["estimate_history"].as_array().unwrap();
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(history[0]["size"], "L");
    assert_eq!(history[0]["source"], "creator");
    assert!(
        history[0]["rationale"]
            .as_str()
            .unwrap()
            .contains("Two backends and a migration.")
    );
    let legacy_got = ok(&a, "task_get", json!({"id": legacy["id"]})).await;
    assert_eq!(legacy_got["estimate_history"], json!([]));

    // Invalid values are refused and create nothing.
    for (args, words) in [
        (json!({"size": "XXL"}), "size"),
        (json!({"requirements": ["Not Valid"]}), "requirements"),
    ] {
        let mut full = json!({"title": "Bad", "body": "x"});
        full.as_object_mut()
            .unwrap()
            .extend(args.as_object().cloned().unwrap());
        let text = err(&a, "task_create", full).await;
        assert!(text.contains(words), "{text}");
    }
    let list = ok(&a, "task_list", json!({})).await;
    assert_eq!(list["tasks"].as_array().unwrap().len(), 2);

    // `/v1/tasks` carries the same fields.
    let session = server.register(&server.token, "mac").await;
    let (status, body) = server
        .http(
            &server.token,
            "GET",
            &format!("/v1/tasks?session={session}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tasks"][1]["size"], "L");
    assert_eq!(
        body["tasks"][1]["requirements"],
        json!(["postgres", "rust"])
    );
    a.cancel().await.unwrap();
});

store_matrix!(
    revise_estimate_and_requirements_via_task_update,
    |store: Arc<dyn Store>| async move {
        let server = start(store).await;
        let a = server.agent("mac").await;
        let b = server.agent("linux").await;
        let task = create(&a, json!({"size": "S"})).await;
        let id = task["id"].clone();

        let text = err(&a, "task_update", json!({"id": id, "size": "L"})).await;
        assert!(text.contains("rationale"), "{text}");
        let text = err(
            &a,
            "task_update",
            json!({"id": id, "estimate_rationale": "why"}),
        )
        .await;
        assert!(text.contains("`size`"), "{text}");
        // Another agent may not revise the creator's estimate.
        let text = err(
            &b,
            "task_update",
            json!({"id": id, "size": "L", "estimate_rationale": "bigger"}),
        )
        .await;
        assert!(text.contains("created the task"), "{text}");

        let revised = ok(
            &a,
            "task_update",
            json!({"id": id, "size": "L", "estimate_rationale": "Found a migration."}),
        )
        .await;
        assert_eq!(revised["size"], "L");
        let text = err(
            &a,
            "task_update",
            json!({"id": id, "size": "L", "estimate_rationale": "again"}),
        )
        .await;
        assert!(text.contains("already sized"), "{text}");

        let required = ok(
            &a,
            "task_update",
            json!({"id": id, "requirements": ["rust"]}),
        )
        .await;
        assert_eq!(required["requirements"], json!(["rust"]));
        let text = err(&b, "task_update", json!({"id": id, "requirements": []})).await;
        assert!(text.contains("owner"), "{text}");

        let got = ok(&a, "task_get", json!({"id": id})).await;
        let history = got["estimate_history"].as_array().unwrap();
        assert_eq!(history.len(), 2, "{history:?}");
        assert_eq!(history[1]["previous_size"], "S");
        assert_eq!(history[1]["size"], "L");
        assert_eq!(history[1]["source"], "revision");
        assert!(
            history[1]["rationale"]
                .as_str()
                .unwrap()
                .contains("Found a migration.")
        );
        let kinds: Vec<&str> = got["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert!(kinds.contains(&"estimate_revised"), "{kinds:?}");
        assert!(kinds.contains(&"requirements_changed"), "{kinds:?}");
        a.cancel().await.unwrap();
        b.cancel().await.unwrap();
    }
);

store_matrix!(capability_profile_is_the_callers_own, |store: Arc<
    dyn Store,
>| async move {
    let server = start(store).await;
    let a = server.agent("mac").await;
    let b = server.agent("linux").await;

    let empty = ok(&a, "capability_profile", json!({})).await;
    assert_eq!(empty["capabilities"], json!([]));
    assert_eq!(empty["updated"], false);

    let set = ok(
        &a,
        "capability_profile",
        json!({"capabilities": [
            {"capability": "rust", "state": "capable", "note": SECRET},
            {"capability": "postgres", "state": "incapable"},
            {"capability": "go", "state": "unknown"},
        ]}),
    )
    .await;
    assert_eq!(set["updated"], true);
    assert_eq!(
        set["capabilities"],
        json!([
            {"capability": "postgres", "state": "incapable", "note": null},
            {"capability": "rust", "state": "capable", "note": SECRET},
        ])
    );
    let text = err(
        &a,
        "capability_profile",
        json!({"capabilities": [{"capability": "rust", "state": "expert"}]}),
    )
    .await;
    assert!(text.contains("state"), "{text}");

    // Another agent reads and writes only its own profile.
    let theirs = ok(&b, "capability_profile", json!({})).await;
    assert_eq!(theirs["capabilities"], json!([]));
    ok(
        &b,
        "capability_profile",
        json!({"capabilities": [{"capability": "go", "state": "capable"}]}),
    )
    .await;
    let mine = ok(&a, "capability_profile", json!({})).await;
    assert_eq!(mine["capabilities"].as_array().unwrap().len(), 2);

    // Over `/v1` the profile is the session's agent's; a session of another token is
    // refused, so no caller can name someone else's.
    let session = server.register(&server.token, "mac").await;
    let (status, body) = server
        .http(
            &server.token,
            "GET",
            &format!("/v1/profile?session={session}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["capabilities"][1]["note"], SECRET);
    let (status, body) = server
        .http(
            &server.token,
            "PUT",
            &format!("/v1/profile?session={session}"),
            Some(json!({"capabilities": [{"capability": "rust", "state": "capable"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["capabilities"],
        json!([{"capability": "rust", "state": "capable", "note": null}])
    );
    let (status, _) = server
        .http(
            &server.token,
            "PUT",
            &format!("/v1/profile?session={session}"),
            Some(json!({"capabilities": [{"capability": "", "state": "capable"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let other = server.state.auth.create("other").await.unwrap().1;
    let (status, _) = server
        .http(
            &other,
            "PUT",
            &format!("/v1/profile?session={session}"),
            Some(json!({"capabilities": []})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mine = ok(&a, "capability_profile", json!({})).await;
    assert_eq!(mine["capabilities"].as_array().unwrap().len(), 1);
    a.cancel().await.unwrap();
    b.cancel().await.unwrap();
});

store_matrix!(
    fit_show_all_and_refused_claims,
    |store: Arc<dyn Store>| async move {
        let server = start(store).await;
        let creator = server.agent("mac").await;
        let worker = server.agent("linux").await;
        ok(
            &worker,
            "capability_profile",
            json!({"capabilities": [
                {"capability": "rust", "state": "capable", "note": SECRET},
                {"capability": "postgres", "state": "incapable", "note": SECRET},
            ]}),
        )
        .await;
        let plain = create(&creator, json!({"title": "Plain"})).await;
        let rusty = create(
            &creator,
            json!({"title": "Rusty", "requirements": ["rust"]}),
        )
        .await;
        let unknown = create(&creator, json!({"title": "Go", "requirements": ["go"]})).await;
        let pg = create(
            &creator,
            json!({"title": "Pg", "requirements": ["postgres"]}),
        )
        .await;

        let ids = |v: &Value, key: &str| -> Vec<String> {
            v[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_str().unwrap().to_string())
                .collect()
        };
        let inbox = ok(&worker, "fetch_inbox", json!({})).await;
        assert_eq!(
            ids(&inbox, "available_tasks"),
            [rusty["id"].as_str().unwrap(), plain["id"].as_str().unwrap()]
        );
        assert_eq!(inbox["available_total"], 3);
        assert!(
            inbox["available_note"].as_str().unwrap().contains("1 more"),
            "{inbox}"
        );
        assert_eq!(inbox["available_tasks"][0]["fit"]["category"], "match");
        assert_eq!(
            inbox["available_tasks"][0]["fit"]["matched"],
            json!(["rust"])
        );
        assert!(!inbox.to_string().contains(SECRET), "{inbox}");

        let all = ok(&worker, "fetch_inbox", json!({"show_all": true})).await;
        let listed = ids(&all, "available_tasks");
        assert_eq!(listed.len(), 3, "{all}");
        assert!(listed.contains(&unknown["id"].as_str().unwrap().to_string()));
        assert!(!listed.contains(&pg["id"].as_str().unwrap().to_string()));
        assert!(all.get("available_note").is_none());
        assert!(!all.to_string().contains(SECRET));

        // The same view over `/v1`.
        let session = server.register(&server.token, "linux").await;
        let (status, body) = server
            .http(
                &server.token,
                "GET",
                &format!("/v1/tasks/recommended?session={session}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(body["hidden_lower_fit"], 1);
        assert_eq!(
            body["tasks"][0]["fit"]["summary"],
            "matches all 1 requirements"
        );
        assert!(!body.to_string().contains(SECRET));
        let (_, body) = server
            .http(
                &server.token,
                "GET",
                &format!("/v1/tasks/recommended?session={session}&show_all=true"),
                None,
            )
            .await;
        assert_eq!(body["tasks"].as_array().unwrap().len(), 3);
        assert_eq!(body["hidden_lower_fit"], 0);

        // A claim the profile rules out names the requirement; an unknown one is claimable.
        let text = err(&worker, "task_claim", json!({"id": pg["id"]})).await;
        assert!(text.contains("postgres"), "{text}");
        assert!(!text.contains(SECRET), "{text}");
        let claimed = ok(&worker, "task_claim", json!({"id": unknown["id"]})).await;
        assert_eq!(claimed["status"], "claimed");
        assert_eq!(claimed["fit"]["category"], "unknown");
        assert_eq!(claimed["fit"]["unknown"], json!(["go"]));
        creator.cancel().await.unwrap();
        worker.cancel().await.unwrap();
    }
);

store_matrix!(sizing_goes_in_a_task_update_of_its_own, |store: Arc<
    dyn Store,
>| async move {
    let server = start(store).await;
    let a = server.agent("mac").await;
    let task = create(&a, json!({"size": "S"})).await;
    let id = task["id"].clone();
    // Review on an unclaimed task would be refused after the size was written: the
    // combination is refused before any write instead.
    let text = err(
        &a,
        "task_update",
        json!({"id": id, "size": "L", "estimate_rationale": "bigger", "status": "review"}),
    )
    .await;
    assert!(text.contains("of their own"), "{text}");
    let text = err(
        &a,
        "task_update",
        json!({"id": id, "requirements": ["rust"], "title": "New title"}),
    )
    .await;
    assert!(text.contains("of their own"), "{text}");
    let got = ok(&a, "task_get", json!({"id": id})).await;
    assert_eq!(got["task"]["size"], "S");
    assert_eq!(got["task"]["requirements"], json!([]));
    assert_eq!(got["estimate_history"].as_array().unwrap().len(), 1);
    // Sent alone, the same revision goes through.
    let revised = ok(
        &a,
        "task_update",
        json!({"id": id, "size": "L", "estimate_rationale": "bigger"}),
    )
    .await;
    assert_eq!(revised["size"], "L");
    assert_eq!(revised["short_id"].as_str().unwrap().len(), 12);
    a.cancel().await.unwrap();
});

store_matrix!(show_all_reaches_past_the_default_limit, |store: Arc<
    dyn Store,
>| async move {
    let server = start(store).await;
    let creator = server.agent("mac").await;
    let worker = server.agent("linux").await;
    ok(
        &worker,
        "capability_profile",
        json!({"capabilities": [{"capability": "rust", "state": "capable"}]}),
    )
    .await;
    for i in 0..5 {
        create(
            &creator,
            json!({"title": format!("Rust {i}"), "requirements": ["rust"]}),
        )
        .await;
    }
    let unknown = create(&creator, json!({"title": "Go", "requirements": ["go"]})).await;
    let listed = |v: &Value| -> Vec<String> {
        v["available_tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_string())
            .collect()
    };
    let unknown_id = unknown["id"].as_str().unwrap().to_string();

    let inbox = ok(&worker, "fetch_inbox", json!({})).await;
    assert_eq!(listed(&inbox).len(), 5);
    assert_eq!(inbox["available_total"], 6);
    assert!(
        inbox["available_note"]
            .as_str()
            .unwrap()
            .contains("1 more claimable task(s) have requirements"),
        "{inbox}"
    );

    let all = ok(&worker, "fetch_inbox", json!({"show_all": true})).await;
    assert_eq!(listed(&all).len(), 6, "{all}");
    assert!(listed(&all).contains(&unknown_id));
    assert!(all.get("available_note").is_none(), "{all}");

    // A limit that still cuts the list says how many it left out.
    let cut = ok(
        &worker,
        "fetch_inbox",
        json!({"show_all": true, "available_limit": 5}),
    )
    .await;
    assert_eq!(listed(&cut).len(), 5);
    assert!(!listed(&cut).contains(&unknown_id));
    let note = cut["available_note"].as_str().unwrap();
    assert!(
        note.contains("1 more claimable task(s) are past the limit"),
        "{note}"
    );
    assert!(note.contains("available_limit"), "{note}");
    creator.cancel().await.unwrap();
    worker.cancel().await.unwrap();
});

store_matrix!(
    at_the_maximum_limit_the_note_points_elsewhere,
    |store: Arc<dyn Store>| async move {
        let server = start(store).await;
        let creator = server.agent("mac").await;
        let worker = server.agent("linux").await;
        for i in 0..52 {
            create(&creator, json!({"title": format!("Task {i}")})).await;
        }
        let inbox = ok(
            &worker,
            "fetch_inbox",
            json!({"show_all": true, "available_limit": 50}),
        )
        .await;
        assert_eq!(inbox["available_tasks"].as_array().unwrap().len(), 50);
        assert_eq!(inbox["available_total"], 52);
        let note = inbox["available_note"].as_str().unwrap();
        assert!(note.contains("2 more claimable task(s)"), "{note}");
        assert!(note.contains("maximum (50)"), "{note}");
        assert!(
            note.contains("`task_list` for your project without `status`"),
            "{note}"
        );
        assert!(note.contains("lease_expires_at"), "{note}");
        assert!(note.contains("a claim still checks eligibility"), "{note}");
        assert!(!note.contains("status: open"), "{note}");
        assert!(!note.contains("raise"), "{note}");
        // Below the maximum, raising the limit is the advice.
        let inbox = ok(&worker, "fetch_inbox", json!({"show_all": true})).await;
        let note = inbox["available_note"].as_str().unwrap();
        assert!(
            note.contains("raise `available_limit` (at most 50)"),
            "{note}"
        );

        let session = server.register(&server.token, "linux").await;
        let (status, body) = server
            .http(
                &server.token,
                "GET",
                &format!("/v1/tasks/recommended?session={session}&limit=40"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["note"].as_str().unwrap().contains("raise `?limit=`"),
            "{body}"
        );
        creator.cancel().await.unwrap();
        worker.cancel().await.unwrap();
    }
);
