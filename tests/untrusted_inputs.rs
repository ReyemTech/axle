//! Bounded property coverage for production boundaries that receive peer-authored input.

use std::collections::HashMap;
use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Duration;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::seal;
use axle::delivery::signal::{ReportBody, ReportKind};
use axle::domain::{ProjectId, SignalSource};
use axle::hook::Harness;
use axle::http::{AppState, router};
use axle::store::Store;
use axle::store::sqlite::SqliteStore;
use axle::usage::parsers::{self, ParserState, parse_all};
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Request, header};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde_json::json;
use time::macros::datetime;
use tokio::runtime::{Builder, Runtime};
use tower::ServiceExt as TowerServiceExt;

const MAX_INPUT: usize = 8 * 1024;
const QUICK_CASES: u32 = 32;
static MCP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|key| match key {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_RATE_LIMIT_PER_SEC" => Some("10000".into()),
        "AXL_RATE_LIMIT_BURST" => Some("10000".into()),
        _ => None,
    })
    .unwrap()
}

fn runtime() -> Runtime {
    Builder::new_multi_thread().enable_all().build().unwrap()
}

fn bounded_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        2 => prop::collection::vec(any::<u8>(), 0..=MAX_INPUT),
        1 => Just(vec![0; MAX_INPUT]),
    ]
}

fn bounded_string() -> impl Strategy<Value = String> {
    // A char is at most four UTF-8 bytes, so this is bounded to 8 KiB.
    prop_oneof![
        2 => prop::collection::vec(any::<char>(), 0..=(MAX_INPUT / 4))
            .prop_map(|chars| chars.into_iter().collect()),
        1 => Just("🦀".repeat(MAX_INPUT / 4)),
    ]
}

fn property_config() -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(QUICK_CASES);
    ProptestConfig {
        cases,
        max_shrink_iters: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn parse_and_check(harness: Harness, input: &[u8]) {
    let mut state = ParserState::default();
    let records = parse_all(parsers::for_harness(harness), input, &mut state);
    for record in records {
        assert!(!record.key.is_empty());
        assert!(!record.model.is_empty());
        let _wire = record.to_wire(axle::domain::Billing::Api);
    }
}

proptest! {
    #![proptest_config(property_config())]

    #[test]
    fn delivery_report_decode_validation_and_signatures_are_total(
        bytes in bounded_bytes(),
        secret in bounded_bytes(),
        timestamp in any::<i64>(),
        header in bounded_string(),
        deployed in any::<bool>(),
        version in "[a-zA-Z0-9._+/-]{0,128}",
        environment in "[a-zA-Z0-9._-]{0,64}",
        tasks in prop::collection::vec("[a-zA-Z0-9-]{0,20}", 0..4),
    ) {
        prop_assert!(bytes.len() <= MAX_INPUT);
        if let Ok(report) = serde_json::from_slice::<ReportBody>(&bytes) {
            match report.kind {
                ReportKind::Released => {
                    let _ = report.into_release(ProjectId::new(), SignalSource::Cli, None);
                }
                ReportKind::Deployed => {
                    let _ = report.into_deploy(ProjectId::new(), SignalSource::Cli, None);
                }
            }
        }

        let kind = if deployed { "deployed" } else { "released" };
        let mut generated = json!({"kind": kind, "version": version, "tasks": tasks});
        if deployed {
            generated["environment"] = json!(environment);
        }
        let generated = serde_json::to_vec(&generated).unwrap();
        prop_assert!(generated.len() <= MAX_INPUT);
        let report = serde_json::from_slice::<ReportBody>(&generated).unwrap();
        if deployed {
            let _ = report.into_deploy(ProjectId::new(), SignalSource::Cli, None);
        } else {
            let _ = report.into_release(ProjectId::new(), SignalSource::Cli, None);
        }

        let signature = seal::sign(&secret, timestamp, &bytes);
        prop_assert!(seal::verify(&secret, timestamp, &bytes, &signature));
        let _ = seal::verify(&secret, timestamp, &bytes, &header);
    }

    #[test]
    fn usage_parsers_accept_bounded_arbitrary_and_generated_jsonl(
        noise in bounded_bytes(),
        names in prop::collection::vec("[a-zA-Z0-9_-]{0,24}", 0..8),
        counts in prop::collection::vec(any::<i64>(), 0..8),
    ) {
        let mut claude_lines = Vec::new();
        let mut codex_lines = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let n = counts.get(i).copied().unwrap_or_default();
            claude_lines.push(json!({
                "type": "assistant",
                "timestamp": "2026-11-27T09:00:00Z",
                "requestId": format!("request-{i}"),
                "message": {
                    "id": format!("message-{i}"),
                    "model": name,
                    "usage": {"input_tokens": n, "output_tokens": n}
                }
            }).to_string());
            codex_lines.push(json!({
                "timestamp": "2026-11-27T09:00:00Z",
                "type": "token_usage_record",
                "payload": {
                    "response_id": format!("response-{i}"),
                    "usage": {"input_tokens": n, "output_tokens": n}
                }
            }).to_string());
        }
        let claude = claude_lines.join("\n");
        let mut codex = String::from(r#"{"type":"turn_context","payload":{"model":"test-model"}}"#);
        codex.push('\n');
        codex.push_str(&codex_lines.join("\n"));
        prop_assert!(claude.len() <= MAX_INPUT);
        prop_assert!(codex.len() <= MAX_INPUT);
        parse_and_check(Harness::ClaudeCode, &noise);
        parse_and_check(Harness::Codex, &noise);
        parse_and_check(Harness::ClaudeCode, claude.as_bytes());
        parse_and_check(Harness::Codex, codex.as_bytes());
    }

    #[test]
    fn markdown_from_authors_keeps_active_markup_and_schemes_inert(
        text in bounded_string(),
    ) {
        let source = format!(
            "{text}\n\n<script>alert(1)</script>\n\n[x](javascript:alert(1))\n\n\
             [fragment](#md-prop-test-1)"
        );
        let rendered = axle::ui::markdown::render(&source, None);
        let html = scraper::Html::parse_fragment(&rendered);
        for selector in ["script", "iframe", "object", "embed", "svg", "math"] {
            prop_assert_eq!(html.select(&scraper::Selector::parse(selector).unwrap()).count(), 0);
        }
        for element in html.select(&scraper::Selector::parse("*").unwrap()) {
            for (name, _) in element.value().attrs() {
                prop_assert!(!name.to_ascii_lowercase().starts_with("on"));
            }
        }
        for link in html.select(&scraper::Selector::parse("a[href]").unwrap()) {
            let href = link.value().attr("href").unwrap_or_default().to_ascii_lowercase();
            prop_assert!(href.starts_with("https://") || href.starts_with("http://") || href.starts_with("mailto:"), "unsafe href: {href}");
        }
        prop_assert_eq!(
            html.select(&scraper::Selector::parse("a[href^='#']").unwrap())
                .count(),
            0
        );
    }
}

#[test]
fn markdown_contents_anchors_are_namespaced_and_author_fragments_stay_inert() {
    let source = "# One\n\n## Two\n\n## Three\n\n## Four\n\n## Five\n\n\
                 [fragment](#md-prop-test-1)\n\n[javascript](javascript:alert(1))";
    let rendered = axle::ui::markdown::render(source, Some("prop-test"));
    let html = scraper::Html::parse_fragment(&rendered);
    let selector = scraper::Selector::parse("details.md-toc a[href]").unwrap();
    let links: Vec<_> = html.select(&selector).collect();
    assert_eq!(links.len(), 5, "{rendered}");
    for link in links {
        let href = link.value().attr("href").unwrap();
        let number = href
            .strip_prefix("#md-prop-test-")
            .expect("contents anchor has the caller namespace")
            .parse::<usize>()
            .expect("contents anchor has a numeric heading index");
        assert!((1..=5).contains(&number), "{href}");
        let id = format!("[id=\"md-prop-test-{number}\"]");
        assert_eq!(
            html.select(&scraper::Selector::parse(&id).unwrap()).count(),
            1
        );
    }
    assert_eq!(
        html.select(&scraper::Selector::parse("a[href='#md-prop-test-1']").unwrap())
            .count(),
        1
    );
    assert_eq!(
        html.select(&scraper::Selector::parse("a[href^='javascript:']").unwrap())
            .count(),
        0
    );
}

struct HttpApp {
    router: axum::Router,
    token: String,
}

async fn http_app() -> HttpApp {
    let store: Arc<dyn Store> = Arc::new(
        SqliteStore::from_pool(crate::common::sqlite_pool().await)
            .await
            .unwrap(),
    );
    let state = AppState::new(
        store,
        Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC))),
        config(),
    );
    let token = state.auth.create("property-test").await.unwrap().1;
    HttpApp {
        router: router(state),
        token,
    }
}

#[test]
fn authenticated_v1_report_route_handles_arbitrary_bodies_without_panicking() {
    let runtime = runtime();
    let app = runtime.block_on(http_app());
    let strategy = bounded_bytes();
    let mut runner = TestRunner::new(property_config());
    runner
        .run(&strategy, |bytes| {
            prop_assert!(bytes.len() <= MAX_INPUT);
            let request = Request::post("/v1/delivery/report")
                .header(header::AUTHORIZATION, format!("Bearer {}", app.token))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(bytes))
                .unwrap();
            let response = runtime.block_on(app.router.clone().oneshot(request));
            prop_assert!(response.is_ok());
            let response = response.unwrap();
            prop_assert!(
                response.status().is_client_error(),
                "unexpected status: {}",
                response.status()
            );
            Ok(())
        })
        .unwrap();
}

struct McpApp {
    client: rmcp::service::RunningService<RoleClient, ClientConfig>,
    server: tokio::task::JoinHandle<Result<(), std::io::Error>>,
}

async fn mcp_app() -> McpApp {
    let store: Arc<dyn Store> = Arc::new(
        SqliteStore::from_pool(crate::common::sqlite_pool().await)
            .await
            .unwrap(),
    );
    let state = AppState::new(
        store,
        Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC))),
        config(),
    );
    let token = state.auth.create("property-test").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(axum::serve(listener, router(state)).into_future());
    let session = uuid::Uuid::now_v7().to_string();
    let headers = [
        ("x-axl-project", "github.com/example/property-test"),
        ("x-axl-host", "property-host"),
        ("x-axl-harness", "claude-code"),
        ("x-axl-session", session.as_str()),
    ]
    .into_iter()
    .map(|(name, value)| {
        (
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        )
    })
    .collect::<HashMap<_, _>>();
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url.as_str())
            .auth_header(token)
            .custom_headers(headers),
    );
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("untrusted-inputs-test", "0"),
    )
    .serve(transport)
    .await
    .unwrap();
    McpApp { client, server }
}

#[test]
fn typed_mcp_arguments_dispatch_numeric_limits_and_return_tool_content() {
    let _lock = MCP_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let runtime = runtime();
    let app = runtime.block_on(mcp_app());
    let strategy = (1u32..=100, bounded_bytes(), bounded_string(), 0usize..=16);
    let mut runner = TestRunner::new(property_config());
    runner
        .run(&strategy, |(limit, bytes, text, depth)| {
            let mut deep = serde_json::Value::Null;
            for _ in 0..depth {
                deep = json!([deep]);
            }
            let args = json!({
                "limit": limit,
                "after": text,
                "extra": deep,
                "other_extra": bytes.len(),
            });
            let arguments = args.as_object().cloned().unwrap_or_default();
            let result = runtime.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    app.client.call_tool(
                        CallToolRequestParams::new("project_list".to_string())
                            .with_arguments(arguments),
                    ),
                )
                .await
            });
            prop_assert!(
                result.is_ok(),
                "MCP dispatch did not return within the test bound"
            );
            let result = result.unwrap();
            prop_assert!(
                result.is_ok(),
                "valid arguments should return an MCP result: {}",
                result
                    .as_ref()
                    .err()
                    .map(ToString::to_string)
                    .unwrap_or_default()
            );
            let result = result.unwrap();
            prop_assert!(!result.is_error.unwrap_or(false));
            let output = result
                .content
                .iter()
                .filter_map(|item| item.as_text().map(|text| text.text.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            prop_assert!(
                !output.is_empty(),
                "successful tool result must contain text"
            );
            let output: serde_json::Value =
                serde_json::from_str(&output).expect("project_list success content is JSON");
            prop_assert!(output.get("projects").is_some());
            prop_assert!(output.get("next").is_some());
            Ok(())
        })
        .unwrap();
    app.server.abort();
}

#[test]
fn typed_mcp_arguments_reject_wrong_limit_types() {
    let _lock = MCP_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let runtime = runtime();
    let app = runtime.block_on(mcp_app());
    let wrong_limit = prop_oneof![
        bounded_string().prop_map(serde_json::Value::String),
        Just(json!(true)),
        Just(json!([1, 2, 3])),
        Just(json!({"nested": "value"})),
    ];
    let mut runner = TestRunner::new(property_config());
    runner
        .run(&wrong_limit, |limit| {
            let args = json!({"limit": limit});
            let arguments = args.as_object().cloned().unwrap_or_default();
            let result = runtime.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    app.client.call_tool(
                        CallToolRequestParams::new("project_list".to_string())
                            .with_arguments(arguments),
                    ),
                )
                .await
            });
            prop_assert!(
                result.is_ok(),
                "MCP dispatch did not return within the test bound"
            );
            match result.unwrap() {
                Err(error) => prop_assert!(!error.to_string().is_empty()),
                Ok(result) => {
                    prop_assert_eq!(result.is_error, Some(true));
                    prop_assert!(!result.content.is_empty());
                }
            }
            Ok(())
        })
        .unwrap();
    app.server.abort();
}
