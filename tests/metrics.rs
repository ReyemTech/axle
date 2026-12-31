//! Prometheus metrics: the `AXL_METRICS_BIND` listener, `GET /metrics` as OpenMetrics text,
//! and the metrics it reports: wakes, SSE streams, store gauges, autonomy passes, handoff
//! transitions, GitHub reads, the delivery engine's tick, store query latency, background tick durations, and the
//! database pool, table-size and WAL gauges.

use crate::common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::domain::{DeliveryStage, HandoffBy, HandoffTrigger, SessionId};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::settings;
use axle::service::tasks::{Caller, NewTask};
use axle::settings::SettingScope;
use axle::store::{AccountKey, LimitReport, LimitSource, LimitWindow, Store};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::github_stub::{GithubStub, StubResponse};
use http_body_util::BodyExt;
use serde_json::json;
use time::macros::datetime;
use tower::ServiceExt;

struct App {
    state: AppState,
    clock: Arc<TestClock>,
    _db: common::TempDb,
}

/// A server state over a fresh SQLite file, with `extra` environment on top of the basics.
/// The UI runs without sign-in on its loopback bind, so `/ui/live` opens without a login.
async fn app(extra: &[(&'static str, &'static str)]) -> App {
    let (store, db) = common::sqlite_store().await;
    app_over(store, db, extra)
}

/// `app`, over `store` (which `db` holds the file of).
fn app_over(store: Arc<dyn Store>, db: common::TempDb, extra: &[(&'static str, &str)]) -> App {
    let clock = Arc::new(TestClock::new(datetime!(2026-12-02 9:00 UTC)));
    let extra: Vec<(&'static str, String)> =
        extra.iter().map(|(k, v)| (*k, (*v).to_string())).collect();
    let config = ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_UI_AUTH" => Some("none".into()),
        _ => extra
            .iter()
            .find(|(name, _)| *name == k)
            .map(|(_, v)| v.clone()),
    })
    .unwrap();
    App {
        state: AppState::new(store, clock.clone(), config),
        clock,
        _db: db,
    }
}

impl App {
    async fn call(&self, req: Request<Body>) -> axum::response::Response {
        router(self.state.clone()).oneshot(req).await.unwrap()
    }

    /// `GET /metrics` on the metrics router: the status, content type and body.
    async fn scrape(&self) -> (StatusCode, String, String) {
        let res = axle::http::metrics_router(self.state.clone())
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let ctype = res
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, ctype, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn body(&self) -> String {
        let (status, _, body) = self.scrape().await;
        assert_eq!(status, StatusCode::OK);
        parse_openmetrics(&body);
        body
    }

    /// Registers a session through `/v1/register`; returns its token and id.
    async fn session(&self) -> (String, SessionId) {
        let token = self.state.auth.create("test").await.unwrap().1;
        let session = SessionId::new();
        let res = self
            .call(
                Request::post("/v1/register")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "session_id": session,
                            "host": "mac",
                            "harness": "claude-code",
                            "project_key": "github.com/acme/platform",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await;
        assert_eq!(res.status(), StatusCode::OK);
        (token, session)
    }
}

/// The value of the sample `series` (name and labels exactly as encoded), if present.
fn sample(body: &str, series: &str) -> Option<f64> {
    body.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
        .map(|v| v.parse().unwrap())
}

/// Checks `body` is well-formed OpenMetrics text: `# TYPE`/`# HELP`/`# UNIT` lines, samples
/// `name{label="value",...} number` of a declared family, and a final `# EOF`. Returns the
/// declared families with their types.
fn parse_openmetrics(body: &str) -> Vec<(String, String)> {
    let mut families: Vec<(String, String)> = Vec::new();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.last(), Some(&"# EOF"), "ends with # EOF:\n{body}");
    assert!(body.ends_with('\n'));
    for line in &lines[..lines.len() - 1] {
        if let Some(rest) = line.strip_prefix("# ") {
            let mut parts = rest.splitn(3, ' ');
            let kind = parts.next().unwrap();
            let name = parts.next().expect("metadata names a family");
            assert!(name.starts_with("axl_"), "prefix: {line}");
            match kind {
                "TYPE" => {
                    let ty = parts.next().expect("a type");
                    assert!(
                        ["counter", "gauge", "info", "histogram", "unknown"].contains(&ty),
                        "{line}"
                    );
                    families.push((name.to_string(), ty.to_string()));
                }
                "HELP" | "UNIT" => {}
                other => panic!("unknown metadata {other:?}: {line}"),
            }
            continue;
        }
        let (series, value) = line.rsplit_once(' ').expect("a sample has a value");
        value
            .parse::<f64>()
            .unwrap_or_else(|_| panic!("numeric value: {line}"));
        let name = match series.split_once('{') {
            Some((name, labels)) => {
                let labels = labels.strip_suffix('}').expect("labels close");
                for pair in labels.split(',') {
                    let (k, v) = pair.split_once('=').expect("label=value");
                    assert!(
                        k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                        "{line}"
                    );
                    assert!(v.starts_with('"') && v.ends_with('"'), "{line}");
                }
                name
            }
            None => series,
        };
        let declared = families.iter().any(|(family, ty)| match ty.as_str() {
            "counter" => name == format!("{family}_total") || name == format!("{family}_created"),
            "info" => name == format!("{family}_info"),
            "histogram" => ["_bucket", "_sum", "_count", "_created"]
                .iter()
                .any(|suffix| name == format!("{family}{suffix}")),
            _ => name == family,
        });
        assert!(declared, "sample of an undeclared family: {line}");
    }
    families
}

#[tokio::test]
async fn off_by_default() {
    let off = app(&[]).await;
    assert_eq!(off.state.config.metrics_bind, None);
    // The main router never serves metrics, with or without the variable.
    let on = app(&[("AXL_METRICS_BIND", "127.0.0.1:0")]).await;
    for app in [&off, &on] {
        let res = app
            .call(Request::get("/metrics").body(Body::empty()).unwrap())
            .await;
        // Whatever answers there (the UI's sign-in check), it is not the metrics.
        assert_ne!(res.status(), StatusCode::OK);
        let body = res.into_body().collect().await.unwrap().to_bytes();
        assert!(!String::from_utf8_lossy(&body).contains("axl_build_info"));
    }
}

#[tokio::test]
async fn listener_serves_metrics_without_auth_and_stops_with_the_server() {
    let app = app(&[("AXL_METRICS_BIND", "127.0.0.1:0")]).await;
    let addr = app.state.config.metrics_bind.expect("metrics on");
    let metrics = tokio::net::TcpListener::bind(addr).await.unwrap();
    let metrics_addr: SocketAddr = metrics.local_addr().unwrap();
    let main = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let metrics_server = tokio::spawn(axle::http::serve_metrics(metrics, app.state.clone()));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(axle::http::serve(main, app.state.clone(), async {
        let _ = stopped.await;
    }));

    let client = reqwest::Client::new();
    let res = client
        .get(format!("http://{metrics_addr}/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        res.headers()[reqwest::header::CONTENT_TYPE],
        axle::metrics::CONTENT_TYPE
    );
    let body = res.text().await.unwrap();
    let families = parse_openmetrics(&body);
    // `axl_wakes_total` has no series until the first wake, so it is not listed yet.
    for (family, ty) in [("axl_build", "info"), ("axl_sse_subscribers", "gauge")] {
        assert!(
            families.iter().any(|(f, t)| f == family && t == ty),
            "{family} {ty} in:\n{body}"
        );
    }
    assert_eq!(
        sample(
            &body,
            &format!("axl_build_info{{version=\"{}\"}}", axle::version::VERSION)
        ),
        Some(1.0)
    );
    // Only `GET /metrics`: nothing else of the server is on this port.
    for path in ["/", "/healthz", "/ui", "/v1/whoami", "/mcp"] {
        let res = client
            .get(format!("http://{metrics_addr}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::NOT_FOUND, "{path}");
    }
    let res = client
        .post(format!("http://{metrics_addr}/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);

    // Stopping the server stops the metrics listener too.
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("server stops")
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), metrics_server)
        .await
        .expect("metrics listener stops with the server")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn wake_attempts_are_counted_by_trigger_and_outcome() {
    let app = app(&[]).await;
    let series = "axl_wakes_total{trigger=\"handoff_continue\",outcome=\"skipped\"}";
    assert_eq!(sample(&app.body().await, series), None);
    let (_, session) = app.session().await;
    app.state
        .wake
        .skip_continue(session, "started work")
        .await
        .unwrap();
    assert_eq!(sample(&app.body().await, series), Some(1.0));
    app.state
        .wake
        .skip_continue(session, "started work")
        .await
        .unwrap();
    assert_eq!(sample(&app.body().await, series), Some(2.0));
}

#[tokio::test]
async fn sse_subscribers_follow_open_streams() {
    let app = app(&[]).await;
    let v1 = "axl_sse_subscribers{stream=\"v1\"}";
    let ui = "axl_sse_subscribers{stream=\"ui\"}";
    let body = app.body().await;
    assert_eq!(sample(&body, v1), Some(0.0));
    assert_eq!(sample(&body, ui), Some(0.0));

    let (token, session) = app.session().await;
    let events = app
        .call(
            Request::get(format!("/v1/events?session={session}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(events.status(), StatusCode::OK);
    let live = app
        .call(
            Request::get("/ui/live")
                .header(header::HOST, "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(live.status(), StatusCode::OK);
    let body = app.body().await;
    assert_eq!(sample(&body, v1), Some(1.0));
    assert_eq!(sample(&body, ui), Some(1.0));

    // The client goes away: its stream is dropped and no longer counted.
    drop(events);
    let body = app.body().await;
    assert_eq!(sample(&body, v1), Some(0.0));
    assert_eq!(sample(&body, ui), Some(1.0));
    drop(live);
    assert_eq!(sample(&app.body().await, ui), Some(0.0));

    // A stream the server ends (shutdown) is taken off too.
    let mut events = app
        .call(
            Request::get(format!("/v1/events?session={session}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .into_body()
        .into_data_stream();
    assert_eq!(sample(&app.body().await, v1), Some(1.0));
    app.state.shutdown.trigger();
    use futures_util::StreamExt;
    tokio::time::timeout(Duration::from_secs(3), async {
        while events.next().await.is_some() {}
    })
    .await
    .expect("stream ends on shutdown");
    assert_eq!(sample(&app.body().await, v1), Some(0.0));
}

#[tokio::test]
async fn store_gauges_are_read_at_scrape_time_and_cached_for_15s() {
    let app = app(&[]).await;
    let limit = "axl_account_limit_used_percent{host=\"mac\",harness=\"claude-code\",\
                 account=\"0123456789abcdef\",window_minutes=\"300\"}";
    let body = app.body().await;
    assert_eq!(sample(&body, limit), None);
    // Every closed-set label is listed from the start, at 0.
    assert_eq!(sample(&body, "axl_tasks{status=\"open\"}"), Some(0.0));
    assert_eq!(
        sample(&body, "axl_handoffs{state=\"requested\"}"),
        Some(0.0)
    );
    assert_eq!(
        sample(&body, "axl_delegations_open{status=\"quiet\"}"),
        Some(0.0)
    );
    assert_eq!(sample(&body, "axl_sessions_live"), Some(0.0));
    assert_eq!(sample(&body, "axl_wake_queue_depth"), Some(0.0));
    assert_eq!(sample(&body, "axl_pending_wakes"), Some(0.0));
    assert_eq!(sample(&body, "axl_human_unread"), Some(0.0));
    assert_eq!(sample(&body, "axl_scrape_errors_total"), Some(0.0));

    let (_, session) = app.session().await;
    let now = app.clock.now();
    app.state
        .store
        .record_account_limits(&LimitReport {
            account_name: None,
            key: AccountKey {
                host: "mac".into(),
                harness: "claude-code".into(),
                account_ref: "0123456789abcdef".into(),
            },
            source: LimitSource::ClaudeStatusline,
            plan: None,
            session,
            observed_at: now,
            received_at: now,
            windows: vec![LimitWindow {
                minutes: 300,
                used_percent: 42.5,
                resets_at: None,
            }],
        })
        .await
        .unwrap();

    // Within 15 s of the last read the scrape answers from the cache.
    app.clock.advance(time::Duration::seconds(14));
    let body = app.body().await;
    assert_eq!(sample(&body, limit), None);
    assert_eq!(sample(&body, "axl_sessions_live"), Some(0.0));

    app.clock.advance(time::Duration::seconds(1));
    let body = app.body().await;
    assert_eq!(sample(&body, limit), Some(42.5));
    assert_eq!(sample(&body, "axl_sessions_live"), Some(1.0));
    assert_eq!(sample(&body, "axl_scrape_errors_total"), Some(0.0));
}

#[tokio::test]
async fn a_failing_store_read_counts_a_scrape_error_and_still_answers() {
    let (inner, db) = common::sqlite_store().await;
    let store = common::pausing_store::PausingStore::new(inner);
    let app = app_over(store.clone(), db, &[]);
    store.fail_once("metrics_counts");
    let (status, _, body) = app.scrape().await;
    assert_eq!(status, StatusCode::OK);
    parse_openmetrics(&body);
    assert_eq!(sample(&body, "axl_scrape_errors_total"), Some(1.0));
    // The reads that did not fail still report.
    assert_eq!(sample(&body, "axl_human_unread"), Some(0.0));

    // The next read (after the cache) succeeds and counts no error.
    app.clock.advance(time::Duration::seconds(15));
    let body = app.body().await;
    assert_eq!(sample(&body, "axl_scrape_errors_total"), Some(1.0));
}

#[tokio::test]
async fn an_autonomy_pass_reports_its_holds_and_actions() {
    let app = app(&[]).await;
    let quiet = "axl_autonomy_held_tasks{reason=\"quiet_hours\"}";
    let body = app.body().await;
    // Every reason and action is listed from the start, at 0.
    assert_eq!(sample(&body, quiet), Some(0.0));
    assert_eq!(
        sample(&body, "axl_autonomy_held_tasks{reason=\"owner_offline\"}"),
        Some(0.0)
    );
    assert_eq!(
        sample(&body, "axl_autonomy_actions_total{action=\"nudged\"}"),
        Some(0.0)
    );

    let token = app.state.auth.create("test").await.unwrap().0;
    let me = IdentityService::resolve(
        &*app.state.store,
        &*app.state.clock,
        IdentityInput {
            project_key: Some("github.com/acme/platform".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = me.agent.project_id.unwrap();
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project,
                title: "half done".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.state.tasks.claim(&me, task.id).await.unwrap();
    let now = app.clock.now();
    let store = &*app.state.store;
    settings::set(
        store,
        now,
        SettingScope::Project(project),
        "work.autonomy",
        &json!("resume"),
    )
    .await
    .unwrap();
    // 09:00 is inside 08:00–10:00.
    settings::set(
        store,
        now,
        SettingScope::User,
        "work.quiet_hours",
        &json!({"ranges": [{"start": "08:00", "end": "10:00"}], "human_mail_only": false}),
    )
    .await
    .unwrap();

    let report = app.state.autonomy.tick().await.unwrap();
    assert_eq!(report.nudged, 0);
    let body = app.body().await;
    assert_eq!(sample(&body, quiet), Some(1.0));
    assert_eq!(
        sample(&body, "axl_autonomy_actions_total{action=\"nudged\"}"),
        Some(0.0)
    );

    // The next pass replaces the gauge: out of quiet hours nothing holds the task (its
    // session is mid-turn, which is not a hold).
    settings::set(
        store,
        now,
        SettingScope::User,
        "work.quiet_hours",
        &json!({"ranges": [], "human_mail_only": false}),
    )
    .await
    .unwrap();
    app.state.autonomy.tick().await.unwrap();
    let body = app.body().await;
    assert_eq!(sample(&body, quiet), Some(0.0));
}

#[tokio::test]
async fn handoff_transitions_are_counted_by_target_state() {
    let app = app(&[]).await;
    let cancelled = "axl_handoff_transitions_total{to=\"cancelled\"}";
    assert_eq!(sample(&app.body().await, cancelled), None);
    let (_, session) = app.session().await;
    let h = app
        .state
        .handoff
        .request(session, HandoffTrigger::Human, HandoffBy::Human, None)
        .await
        .unwrap()
        .expect("requested");
    app.state
        .handoff
        .cancel(h.id, "changed my mind")
        .await
        .unwrap()
        .expect("cancelled");
    assert_eq!(sample(&app.body().await, cancelled), Some(1.0));
    // A move that does not happen (already cancelled) is not counted.
    assert!(
        app.state
            .handoff
            .cancel(h.id, "again")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(sample(&app.body().await, cancelled), Some(1.0));
}

#[tokio::test]
async fn github_reads_count_requests_and_304s_and_the_engine_tick_is_timed() {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let url = stub.url.clone();
    let app = app_over(
        store,
        db,
        &[
            ("AXL_GITHUB_TOKEN", "t0k"),
            ("AXL_GITHUB_API_URL", url.as_str()),
        ],
    );
    let token = app.state.auth.create("test").await.unwrap().0;
    let me = IdentityService::resolve(
        &*app.state.store,
        &*app.state.clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap();
    app.state
        .delivery
        .set_stages(
            me.project.as_ref().unwrap(),
            vec![DeliveryStage::InPr, DeliveryStage::Merged],
        )
        .await
        .unwrap();
    stub.get(
        "/repos/acme/web/pulls?state=all&sort=updated&direction=desc&per_page=50",
        vec![
            StubResponse::ok(json!([]))
                .etag("\"l1\"")
                .header("x-ratelimit-remaining", "4321"),
            StubResponse::not_modified().header("x-ratelimit-remaining", "4320"),
        ],
    );
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("t0k".into())))),
        app.state.store.clone(),
        app.state.clock.clone(),
    )
    .with_metrics(app.state.metrics.clone());
    let repo = axle::delivery::links::RepoRef::parse("acme/web").unwrap();
    let path = "/pulls?state=all&sort=updated&direction=desc&per_page=50";
    let sent = "axl_github_requests_total{result=\"sent\"}";
    let not_modified = "axl_github_requests_total{result=\"not_modified\"}";
    let remaining = "axl_github_rate_limit_remaining";
    let body = app.body().await;
    assert_eq!(sample(&body, sent), Some(0.0));
    assert_eq!(sample(&body, not_modified), Some(0.0));
    assert_eq!(sample(&body, remaining), None, "no reading yet");

    let got = client.get::<serde_json::Value>(&repo, path).await.unwrap();
    if let axle::delivery::github::client::Fetched::Fresh { key, etag, .. } = got {
        client.commit_etag(&key, &etag.unwrap()).await.unwrap();
    }
    let body = app.body().await;
    assert_eq!(sample(&body, sent), Some(1.0));
    assert_eq!(sample(&body, remaining), Some(4321.0));
    client.get::<serde_json::Value>(&repo, path).await.unwrap();
    let body = app.body().await;
    assert_eq!(sample(&body, not_modified), Some(1.0));
    assert_eq!(sample(&body, remaining), Some(4320.0));

    // One engine tick is timed under its own loop name.
    let engine = axle::delivery::engine::runner::Engine::from_state(&app.state).expect("engine");
    engine.tick_once(true).await;
    assert_eq!(
        sample(
            &app.body().await,
            "axl_tick_seconds_count{loop=\"delivery_engine\"}"
        ),
        Some(1.0)
    );
}

// GitHub request latency by endpoint: the client's sends under their own closed labels, the
// engine's transport under `graphql` or `rest`, never a URL.
#[tokio::test]
async fn github_request_seconds_by_endpoint() {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let url = stub.url.clone();
    let app = app_over(
        store,
        db,
        &[
            ("AXL_GITHUB_TOKEN", "t0k"),
            ("AXL_GITHUB_API_URL", url.as_str()),
        ],
    );
    let token = app.state.auth.create("test").await.unwrap().0;
    let me = IdentityService::resolve(
        &*app.state.store,
        &*app.state.clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap();
    app.state
        .delivery
        .set_stages(me.project.as_ref().unwrap(), vec![DeliveryStage::InPr])
        .await
        .unwrap();
    stub.get(
        "/repos/acme/web/pulls?per_page=1",
        vec![StubResponse::ok(json!([]))],
    );
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("t0k".into())))),
        app.state.store.clone(),
        app.state.clock.clone(),
    )
    .with_metrics(app.state.metrics.clone());
    let repo = axle::delivery::links::RepoRef::parse("acme/web").unwrap();
    let rest_get = "axl_github_request_seconds_count{endpoint=\"rest_get\"}";
    assert_eq!(sample(&app.body().await, rest_get), None);
    client
        .get::<serde_json::Value>(&repo, "/pulls?per_page=1")
        .await
        .unwrap();
    let body = app.body().await;
    assert_eq!(sample(&body, rest_get), Some(1.0));
    assert!(
        parse_openmetrics(&body)
            .iter()
            .any(|(f, ty)| f == "axl_github_request_seconds" && ty == "histogram")
    );
    let buckets = body
        .lines()
        .filter(|l| l.starts_with("axl_github_request_seconds_bucket{") && l.contains("rest_get"))
        .count();
    assert_eq!(buckets, 13, "the HTTP buckets and +Inf:\n{body}");

    // The engine's reads go through its transport, timed as `graphql` or `rest`.
    let engine = axle::delivery::engine::runner::Engine::from_state(&app.state).expect("engine");
    engine.tick_once(true).await;
    let body = app.body().await;
    let engine_reads = ["graphql", "rest"]
        .iter()
        .filter_map(|e| {
            sample(
                &body,
                &format!("axl_github_request_seconds_count{{endpoint=\"{e}\"}}"),
            )
        })
        .sum::<f64>();
    assert!(engine_reads >= 1.0, "{body}");
    assert!(
        body.lines()
            .filter(|l| l.starts_with("axl_github_request_seconds"))
            .all(|l| !l.contains("/repos/")),
        "{body}"
    );
}

#[tokio::test]
async fn one_store_call_records_one_sample_for_its_method() {
    let app = app(&[]).await;
    let count = "axl_store_query_seconds_count{method=\"list_tokens\"}";
    let body = app.body().await;
    assert_eq!(sample(&body, count), None);
    // The scrape's own store reads are timed too, under their own names.
    assert_eq!(
        sample(
            &body,
            "axl_store_query_seconds_count{method=\"metrics_counts\"}"
        ),
        Some(1.0)
    );
    app.state.store.list_tokens().await.unwrap();
    let body = app.body().await;
    assert_eq!(sample(&body, count), Some(1.0));
    let buckets = body
        .lines()
        .filter(|l| {
            l.starts_with("axl_store_query_seconds_bucket{") && l.contains("method=\"list_tokens\"")
        })
        .count();
    assert_eq!(buckets, 11, "10 buckets and +Inf:\n{body}");
    assert!(
        parse_openmetrics(&body)
            .iter()
            .any(|(f, ty)| f == "axl_store_query_seconds" && ty == "histogram")
    );
}

#[tokio::test]
async fn each_background_tick_records_a_duration() {
    let app = app(&[]).await;
    let count = |l: &str| format!("axl_tick_seconds_count{{loop=\"{l}\"}}");
    assert_eq!(sample(&app.body().await, &count("wake")), None);
    app.state.wake.tick().await.unwrap();
    app.state.handoff.tick().await.unwrap();
    app.state.autonomy.tick().await.unwrap();
    let body = app.body().await;
    for l in ["wake", "handoff", "autonomy"] {
        assert_eq!(sample(&body, &count(l)), Some(1.0), "{l}:\n{body}");
    }
    app.state.wake.tick().await.unwrap();
    assert_eq!(sample(&app.body().await, &count("wake")), Some(2.0));
}

#[tokio::test]
async fn pool_table_and_wal_gauges_appear_in_the_scrape() {
    let app = app(&[]).await;
    app.state
        .store
        .insert_outbox("TaskChanged", None, &json!({}), app.clock.now())
        .await
        .unwrap();
    let body = app.body().await;
    let families = parse_openmetrics(&body);
    for (family, ty) in [
        ("axl_db_pool_connections", "gauge"),
        ("axl_db_pool_acquire_seconds", "histogram"),
        ("axl_table_rows", "gauge"),
        ("axl_sqlite_wal_bytes", "gauge"),
        ("axl_process_resident_memory_bytes", "gauge"),
        ("axl_process_open_fds", "gauge"),
    ] {
        assert!(
            families.iter().any(|(f, t)| f == family && t == ty),
            "{family} ({ty}) missing:\n{body}"
        );
    }
    let idle = sample(&body, "axl_db_pool_connections{state=\"idle\"}").unwrap();
    let in_use = sample(&body, "axl_db_pool_connections{state=\"in_use\"}").unwrap();
    assert!(idle + in_use >= 1.0, "{body}");
    // The insert and the scrape's own reads waited for connections.
    assert!(sample(&body, "axl_db_pool_acquire_seconds_count").unwrap() >= 2.0);
    assert_eq!(sample(&body, "axl_table_rows{table=\"outbox\"}"), Some(1.0));
    for table in [
        "messages",
        "message_recipients",
        "task_events",
        "wake_attempts",
    ] {
        assert!(
            sample(&body, &format!("axl_table_rows{{table=\"{table}\"}}")).is_some(),
            "{table}"
        );
    }
    assert!(sample(&body, "axl_sqlite_wal_bytes").unwrap() > 0.0);

    // Rows are counted at most every 50 s; the pool is read at every scrape.
    app.state
        .store
        .insert_outbox("TaskChanged", None, &json!({}), app.clock.now())
        .await
        .unwrap();
    app.clock.advance(time::Duration::seconds(49));
    let body = app.body().await;
    assert_eq!(sample(&body, "axl_table_rows{table=\"outbox\"}"), Some(1.0));
    app.clock.advance(time::Duration::seconds(1));
    let body = app.body().await;
    assert_eq!(sample(&body, "axl_table_rows{table=\"outbox\"}"), Some(2.0));
}

#[tokio::test]
async fn http_requests_are_timed_by_route_pattern_and_ui_pages_carry_server_timing() {
    let app = app(&[]).await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: app
                    .state
                    .store
                    .upsert_project("github.com/acme/web", "web", app.clock.now())
                    .await
                    .unwrap()
                    .id,
                title: "timed".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let get = |path: String| {
        Request::get(path)
            .header(header::HOST, "localhost")
            .body(Body::empty())
            .unwrap()
    };

    let board = app.call(get("/ui/board".into())).await;
    assert_eq!(board.status(), StatusCode::OK);
    let timing = board.headers()["server-timing"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(timing.starts_with("total;dur="), "{timing}");
    assert!(timing.contains(", store;dur="), "{timing}");
    let calls: u64 = timing
        .split("desc=\"")
        .nth(1)
        .and_then(|d| d.strip_suffix(" calls\""))
        .unwrap()
        .parse()
        .unwrap();
    assert!(calls > 0, "the board reads the store: {timing}");
    let page = app.call(get(format!("/ui/tasks/{}", task.id))).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.headers().contains_key("server-timing"));
    // Probes are timed but not given the header.
    let probe = app.call(get("/healthz".into())).await;
    assert!(!probe.headers().contains_key("server-timing"));
    let missing = app.call(get("/no-such-page".into())).await;
    // The token-guarded MCP router's fallback answers a path no route matches.
    let missing = missing.status().as_u16();

    let body = app.body().await;
    let count = |route: &str, status: u16| {
        sample(
            &body,
            &format!(
                "axl_http_request_seconds_count{{route=\"{route}\",method=\"GET\",status=\"{status}\"}}"
            ),
        )
    };
    assert_eq!(count("/ui/board", 200), Some(1.0));
    assert_eq!(count("/ui/tasks/{id}", 200), Some(1.0));
    assert_eq!(count("/healthz", 200), Some(1.0));
    assert_eq!(count("unmatched", missing), Some(1.0));
    // The raw path never becomes a label value.
    assert!(!body.contains(&task.id.to_string()), "{body}");
    assert!(!body.contains("no-such-page"), "{body}");
    assert!(
        parse_openmetrics(&body)
            .iter()
            .any(|(f, ty)| f == "axl_http_request_seconds" && ty == "histogram")
    );
}

#[tokio::test]
async fn store_calls_per_request_are_counted_by_route_pattern() {
    let app = app(&[]).await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: app
                    .state
                    .store
                    .upsert_project("github.com/acme/web", "web", app.clock.now())
                    .await
                    .unwrap()
                    .id,
                title: "counted".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let get = |path: String| {
        Request::get(path)
            .header(header::HOST, "localhost")
            .body(Body::empty())
            .unwrap()
    };
    for _ in 0..2 {
        let page = app.call(get(format!("/ui/tasks/{}", task.id))).await;
        assert_eq!(page.status(), StatusCode::OK);
    }
    let _ = app.call(get(format!("/no-such-page/{}", task.id))).await;

    let body = app.body().await;
    let route = "route=\"/ui/tasks/{id}\"";
    assert_eq!(
        sample(
            &body,
            &format!("axl_store_calls_per_request_count{{{route}}}")
        ),
        Some(2.0)
    );
    assert!(
        sample(
            &body,
            &format!("axl_store_calls_per_request_sum{{{route}}}")
        )
        .unwrap()
            >= 2.0,
        "a task page reads the store:\n{body}"
    );
    assert_eq!(
        sample(
            &body,
            "axl_store_calls_per_request_count{route=\"unmatched\"}"
        ),
        Some(1.0)
    );
    // The request latency histogram has the 1.5 s and 5 s buckets alert rules use.
    for le in ["1.5", "5.0"] {
        assert!(
            body.lines()
                .any(|l| l.starts_with("axl_http_request_seconds_bucket{")
                    && l.contains(route)
                    && l.contains(&format!("le=\"{le}\""))),
            "le={le}:\n{body}"
        );
    }
    // No raw id or path in any label.
    assert!(!body.contains(&task.id.to_string()), "{body}");
    assert!(!body.contains("no-such-page"), "{body}");
    assert!(
        parse_openmetrics(&body)
            .iter()
            .any(|(f, ty)| f == "axl_store_calls_per_request" && ty == "histogram")
    );
}

#[tokio::test]
async fn pool_size_reports_the_pools_maximum() {
    let app = app(&[]).await;
    let body = app.body().await;
    let size = sample(&body, "axl_db_pool_size").expect("axl_db_pool_size");
    let idle = sample(&body, "axl_db_pool_connections{state=\"idle\"}").unwrap();
    let in_use = sample(&body, "axl_db_pool_connections{state=\"in_use\"}").unwrap();
    assert!(size >= 1.0 && idle + in_use <= size, "{body}");
    let threads = sample(&body, "axl_runtime_worker_threads").expect("axl_runtime_worker_threads");
    assert!(threads >= 1.0, "{body}");
}

#[tokio::test]
async fn background_jobs_are_timed_and_their_failures_counted() {
    let (inner, db) = common::sqlite_store().await;
    let store = common::pausing_store::PausingStore::new(inner);
    let app = app_over(store.clone(), db, &[]);
    let errors =
        |body: &str, l: &str| sample(body, &format!("axl_tick_errors_total{{loop=\"{l}\"}}"));
    let count =
        |body: &str, l: &str| sample(body, &format!("axl_tick_seconds_count{{loop=\"{l}\"}}"));

    // Every loop is listed at 0 before anything failed.
    let body = app.body().await;
    for l in [
        "wake",
        "autonomy",
        "handoff",
        "delivery_engine",
        "outbox_relay",
        "autonomy_snapshot",
        "outbox_prune",
    ] {
        assert_eq!(errors(&body, l), Some(0.0), "{l}:\n{body}");
    }

    // An autonomy pass publishes its snapshot; a prune runs with retention on (the default).
    app.state.autonomy.tick().await.unwrap();
    app.state.wake.prune_outbox().await.unwrap();
    let body = app.body().await;
    assert_eq!(count(&body, "autonomy"), Some(1.0), "{body}");
    assert_eq!(count(&body, "autonomy_snapshot"), Some(1.0), "{body}");
    assert_eq!(count(&body, "outbox_prune"), Some(1.0), "{body}");

    // The relay reads the outbox on its own task, at once and then every 1.5 s.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if count(&app.body().await, "outbox_relay").is_some_and(|n| n >= 1.0) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the relay never ran");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A failing pass is timed and counted, by loop.
    store.fail_once("expire_receivers");
    assert!(app.state.wake.tick().await.is_err());
    store.fail_once("prune_outbox");
    assert!(app.state.wake.prune_outbox().await.is_err());
    let body = app.body().await;
    assert_eq!(errors(&body, "wake"), Some(1.0), "{body}");
    assert_eq!(count(&body, "wake"), Some(1.0), "{body}");
    assert_eq!(errors(&body, "outbox_prune"), Some(1.0), "{body}");
    assert_eq!(count(&body, "outbox_prune"), Some(2.0), "{body}");
    assert_eq!(errors(&body, "autonomy"), Some(0.0), "{body}");
    app.state.wake.tick().await.unwrap();
    let body = app.body().await;
    assert_eq!(errors(&body, "wake"), Some(1.0), "{body}");
    assert_eq!(count(&body, "wake"), Some(2.0), "{body}");

    // A snapshot that could not be stored still serves here, but counts as a failure.
    store.fail_once("put_autonomy_snapshot");
    app.state.autonomy.publish().await.unwrap();
    let body = app.body().await;
    assert_eq!(errors(&body, "autonomy_snapshot"), Some(1.0), "{body}");
}
