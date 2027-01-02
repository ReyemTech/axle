//! Store calls per request, on a realistic board: 10 projects, 20 agent sessions, 50 active
//! tasks (planning, claimed, blocked, delivering with PRs and stages). Every query is a round
//! trip in production, so these budgets pin the query count of the pages and API calls that
//! run most often. `cargo test --test store query_count:: -- --nocapture` prints each route's calls
//! by store method and its time.

use crate::common;

use std::collections::BTreeMap;
use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Instant;

use axle::config::ServerConfig;
use axle::domain::{
    Actor, Address, DeliveryStage, Importance, SessionId, TaskId, TaskStatus, WaitingOn,
};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::NewMessage;
use axle::service::tasks::{BlockInput, Caller, Completion, NewTask};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::json;
use time::macros::datetime;
use tower::ServiceExt as _;

/// Store calls by method, from the `axl_store_query_seconds` counts.
fn store_counts(state: &AppState) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for line in state.metrics.encode().lines() {
        let Some(rest) = line.strip_prefix("axl_store_query_seconds_count{method=\"") else {
            continue;
        };
        let Some((method, value)) = rest.split_once("\"} ") else {
            continue;
        };
        out.insert(method.to_string(), value.trim().parse().unwrap_or(0));
    }
    out
}

/// What one request cost: total store calls, by method, and its wall time.
struct Cost {
    calls: u64,
    by_method: BTreeMap<String, u64>,
    millis: f64,
}

/// Store methods only the event bus's outbox relay calls, on its own timer and task (it
/// polls every 1.5s): a poll that lands while a request is measured is not the request's.
const BACKGROUND: &[&str] = &["relay_outbox_since", "outbox_start_cursor"];

async fn measure<F: std::future::Future<Output = ()>>(state: &AppState, run: F) -> Cost {
    let before = store_counts(state);
    let started = Instant::now();
    run.await;
    let millis = started.elapsed().as_secs_f64() * 1000.0;
    let after = store_counts(state);
    let mut by_method = BTreeMap::new();
    for (m, n) in after {
        let d = n - before.get(&m).copied().unwrap_or(0);
        if d > 0 && !BACKGROUND.contains(&m.as_str()) {
            by_method.insert(m, d);
        }
    }
    Cost {
        calls: by_method.values().sum(),
        by_method,
        millis,
    }
}

/// A full `/ui` GET on `state`: its own store calls (`Server-Timing`).
async fn ui_on(state: &AppState, path: &str) -> Cost {
    let req = Request::get(path)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let mut status = StatusCode::OK;
    let mut own = None;
    let mut cost = measure(state, async {
        let res = router(state.clone()).oneshot(req).await.unwrap();
        status = res.status();
        own = server_timing_calls(&res);
        let _ = res.into_body().collect().await.unwrap();
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{path}");
    // The request's own count: background loops' calls meanwhile are not its.
    cost.calls = own.expect("a /ui response has Server-Timing");
    cost
}

struct Board {
    state: AppState,
    tokens: Vec<String>,
    agents: Vec<Resolved>,
    task: TaskId,
    mcp_url: String,
}

const T0: time::OffsetDateTime = datetime!(2026-12-10 9:00 UTC);

async fn seed() -> (Board, common::TempDb) {
    seed_n(10).await
}

/// `seed` with `projects` projects (two agents and one of each task shape per project).
async fn seed_n(projects: usize) -> (Board, common::TempDb) {
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(axle::clock::TestClock::new(T0));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_UI_AUTH" => Some("none".into()),
        // The classic pages' costs (the React board is a static shell).
        "AXL_UI_REACT" => Some("off".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock.clone(), config);
    let mut tokens = Vec::new();
    let mut token_ids = Vec::new();
    for host in ["mac", "linux"] {
        let (id, plain) = state.auth.create(host).await.unwrap();
        tokens.push(plain);
        token_ids.push(id);
    }
    let mut agents = Vec::new();
    for p in 0..projects {
        for (h, host) in ["mac", "linux"].iter().enumerate() {
            let r = IdentityService::resolve(
                &*state.store,
                &*state.clock,
                IdentityInput {
                    project_key: Some(format!("github.com/acme/p{p}")),
                    folder: None,
                    host: (*host).into(),
                    harness: "claude-code".into(),
                    session: SessionId::new(),
                    token: token_ids[h],
                },
            )
            .await
            .unwrap();
            agents.push(r);
        }
        let project = agents.last().unwrap().project.clone().unwrap();
        state
            .delivery
            .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
            .await
            .unwrap();
    }
    let mut first = None;
    for p in 0..projects {
        let a = agents[p * 2].clone();
        let b = agents[p * 2 + 1].clone();
        let new = |title: String, requires_plan: Option<bool>| NewTask {
            project_id: a.agent.project_id.unwrap(),
            title,
            body: "body".into(),
            requires_plan,
            ..NewTask::default()
        };
        // Claimed with an open PR (review rounds).
        let t = state
            .tasks
            .create(Caller::Agent(&a), new(format!("p{p} claimed"), None))
            .await
            .unwrap();
        state.tasks.claim(&a, t.id).await.unwrap();
        state
            .delivery
            .link_pr(
                Caller::Agent(&a),
                t.id,
                &format!("https://github.com/acme/p{p}/pull/{}", 100 + p),
            )
            .await
            .unwrap();
        first.get_or_insert(t.id);
        // Claimed, no PR.
        let t = state
            .tasks
            .create(Caller::Agent(&b), new(format!("p{p} working"), None))
            .await
            .unwrap();
        state.tasks.claim(&b, t.id).await.unwrap();
        // Blocked on the human.
        let t = state
            .tasks
            .create(Caller::Agent(&b), new(format!("p{p} blocked"), None))
            .await
            .unwrap();
        state
            .tasks
            .create(Caller::Agent(&b), new(format!("p{p} queued"), None))
            .await
            .unwrap();
        // b already holds one task; blocking is allowed on any held one.
        state.tasks.claim(&b, t.id).await.unwrap();
        state
            .tasks
            .block_with(
                &b,
                t.id,
                BlockInput {
                    ask: None,
                    options: None,
                    reason: Some("needs a decision".into()),
                    waiting_on: Some(WaitingOn::Human),
                    unblock: Some("pick one".into()),
                    until: None,
                },
            )
            .await
            .unwrap();
        // Delivering: PR linked, completed.
        let t = state
            .tasks
            .create(Caller::Agent(&a), new(format!("p{p} shipping"), None))
            .await
            .unwrap();
        state.tasks.claim(&a, t.id).await.unwrap();
        state
            .delivery
            .link_pr(
                Caller::Agent(&a),
                t.id,
                &format!("https://github.com/acme/p{p}/pull/{}", 200 + p),
            )
            .await
            .unwrap();
        let done = state
            .tasks
            .complete(
                &a,
                t.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Delivering);
        // Planning: a gated task with a plan waiting for approval.
        let t = state
            .tasks
            .create(Caller::Human, new(format!("p{p} planned"), Some(true)))
            .await
            .unwrap();
        state.tasks.claim(&a, t.id).await.unwrap();
        state
            .tasks
            .propose_plan(&a, t.id, "1. do it".into(), None)
            .await
            .unwrap();
        // Mail for the human.
        state
            .messages
            .send(
                &Actor::Agent(a.agent.id, a.session.id),
                NewMessage {
                    to: Address::Human,
                    subject: Some(format!("p{p} question")),
                    body: "please look".into(),
                    importance: Importance::Urgent,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
    (
        Board {
            state,
            tokens,
            agents,
            task: first.unwrap(),
            mcp_url,
        },
        db,
    )
}

impl Board {
    async fn send(&self, req: Request<Body>) -> StatusCode {
        let res = router(self.state.clone()).oneshot(req).await.unwrap();
        let status = res.status();
        let _ = res.into_body().collect().await.unwrap();
        status
    }

    async fn ui(&self, path: &str) -> Cost {
        ui_on(&self.state, path).await
    }

    async fn v1(&self, method: &str, path: &str, body: Option<serde_json::Value>) -> Cost {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.tokens[0]));
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let req = req
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let mut status = StatusCode::OK;
        let cost = measure(&self.state, async { status = self.send(req).await }).await;
        assert!(status.is_success(), "{path}: {status}");
        cost
    }
}

/// The store calls `Server-Timing` counts for `res`: those made on the request's own task.
fn server_timing_calls<B>(res: &axum::http::Response<B>) -> Option<u64> {
    res.headers()
        .get("server-timing")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split("desc=\"").nth(1))
        .and_then(|v| v.split(' ').next())
        .and_then(|n| n.parse::<u64>().ok())
}

/// The value of the first `attr="` … `"` after `marker` in `html`.
fn value_after(html: &str, marker: &str) -> String {
    let at = html
        .find(marker)
        .unwrap_or_else(|| panic!("{marker} in page"))
        + marker.len();
    html[at..].split('"').next().unwrap().to_string()
}

impl Board {
    /// A signed-in (no sign-in) session: its cookie and CSRF token.
    async fn session(&self) -> (String, String) {
        let req = Request::get("/ui/board")
            .header(header::HOST, "localhost")
            .body(Body::empty())
            .unwrap();
        let res = router(self.state.clone()).oneshot(req).await.unwrap();
        let cookie = res.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        (cookie, value_after(&html, r#"name="csrf-token" content=""#))
    }

    /// A request in `cookie`'s session (htmx headers in `hx`): its cost and body.
    async fn in_session(
        &self,
        method: &str,
        path: &str,
        cookie: &str,
        hx: &[(&str, &str)],
        form: Option<String>,
    ) -> (Cost, String) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "localhost")
            .header(header::COOKIE, cookie);
        for (k, v) in hx {
            req = req.header(*k, *v);
        }
        if form.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        let req = req.body(form.map_or_else(Body::empty, Body::from)).unwrap();
        let mut out = (StatusCode::OK, String::new(), None);
        let mut cost = measure(&self.state, async {
            let res = router(self.state.clone()).oneshot(req).await.unwrap();
            let status = res.status();
            // The request's own count (`Server-Timing`): store calls made by this request's
            // task only, not by the hub working in the background meanwhile.
            let own = server_timing_calls(&res);
            let body = res.into_body().collect().await.unwrap().to_bytes();
            out = (status, String::from_utf8_lossy(&body).into_owned(), own);
        })
        .await;
        assert!(out.0.is_success(), "{path}: {} {}", out.0, out.1);
        if let Some(own) = out.2 {
            cost.calls = own;
        }
        (cost, out.1)
    }
}

fn report(rows: &[(&str, &Cost)]) {
    println!("\n{:<28} {:>6} {:>9}", "route", "calls", "ms");
    for (route, c) in rows {
        println!("{route:<28} {:>6} {:>9.1}", c.calls, c.millis);
    }
    for (route, c) in rows {
        let methods: Vec<String> = c
            .by_method
            .iter()
            .map(|(m, n)| format!("{m}={n}"))
            .collect();
        println!("  {route}: {}", methods.join(" "));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn store_calls_per_route() {
    let (board, _db) = seed().await;
    // Warm what is cached in process, as in a running server: the first render pays for it.
    for path in ["/ui/", "/ui/board", "/ui/needs", "/ui/pulse"] {
        board.ui(path).await;
    }
    let task_path = format!("/ui/tasks/{}", board.task);
    let overview = board.ui("/ui/").await;
    let pulse = board.ui("/ui/pulse").await;
    let board_page = board.ui("/ui/board").await;
    let needs = board.ui("/ui/needs").await;
    let task = board.ui(&task_path).await;
    let engine = board.ui("/ui/engine").await;
    let metrics = board.ui("/ui/metrics").await;
    let activity = board.ui("/ui/activity").await;
    let activity_all = board.ui("/ui/activity?view=all").await;
    let finished = board.ui("/ui/activity?view=finished").await;
    // UI rework 5/6: Projects, a project's page and Settings.
    let some_project = board.agents[0].agent.project_id.unwrap();
    let projects = board.ui("/ui/projects").await;
    let project_page = board.ui(&format!("/ui/projects/{some_project}")).await;
    let settings = board.ui("/ui/settings").await;
    let settings_project = board
        .ui(&format!("/ui/settings?scope={some_project}"))
        .await;

    // UI rework 2/6b: the boosted board, the shared top bar counts and the item actions.
    let (cookie, csrf) = board.session().await;
    let item = [("HX-Request", "true")];
    let boosted = [("HX-Request", "true"), ("HX-Boosted", "true")];
    // Timeline 4/5: the task page's lazily loaded Timeline panel.
    let (timeline, _) = board
        .in_session(
            "GET",
            &format!("/ui/tasks/{}/timeline", board.task),
            &cookie,
            &item,
            None,
        )
        .await;
    let (board_boosted, _) = board
        .in_session("GET", "/ui/board", &cookie, &boosted, None)
        .await;
    // Cold: with no tab open and the counts not kept warm, a request computes them itself
    // (this is also what the hub computes once per burst for every open tab) ...
    let cold = board.state.clone().with_timing(axle::http::Timing {
        pulse_warm_for: std::time::Duration::ZERO,
        ..board.state.timing
    });
    let pulse_cold = ui_on(&cold, "/ui/pulse").await;
    // ... and with a tab open, the hub's computation is shared while nothing changes: the
    // top bar, the strip and a full page's bar.
    let (mut tab, _) = board.state.ui.pulse.subscribe(&board.state);
    tab.changed().await.unwrap();
    let pulse_shared = board.ui("/ui/pulse").await;
    let (strip_shared, _) = board
        .in_session("GET", "/ui/needs-you", &cookie, &item, None)
        .await;
    // The top bar's scope controls re-fetch on `ProjectsChanged`: from the shared snapshot.
    let (scope_shared, scope_html) = board
        .in_session("GET", "/ui/scope/controls", &cookie, &item, None)
        .await;
    assert!(scope_html.contains(r#"id="scope-picker""#), "{scope_html}");
    // The counters sink re-fetches on every pushed pulse: from the shared snapshot only.
    let counters_item = [
        ("HX-Request", "true"),
        ("HX-Current-URL", "http://localhost/ui/needs"),
    ];
    let (counters_shared, counters_html) = board
        .in_session("GET", "/ui/counters", &cookie, &counters_item, None)
        .await;
    assert!(
        counters_html.contains(r#"id="needs-count-snoozed""#),
        "{counters_html}"
    );
    // UI rework 4/6: Home reads Needs you and the top bar from the shared snapshot, so a
    // boosted Home (a tab is open whenever one is boosted) builds no Needs you of its own;
    // its live regions re-fetch from it too.
    let (home_boosted, home_html) = board
        .in_session("GET", "/ui/", &cookie, &boosted, None)
        .await;
    assert!(home_html.contains(r#"id="home-attention""#), "{home_html}");
    let (home_attention, _) = board
        .in_session("GET", "/ui/home/attention", &cookie, &item, None)
        .await;
    let (home_panel, _) = board
        .in_session("GET", "/ui/home/panel", &cookie, &item, None)
        .await;
    let (activity_boosted, _) = board
        .in_session("GET", "/ui/activity", &cookie, &boosted, None)
        .await;
    let (finished_boosted, _) = board
        .in_session("GET", "/ui/activity?view=finished", &cookie, &boosted, None)
        .await;
    // UI rework 5/6, boosted, and a setting saved in place (the row and its Undo toast).
    let (projects_boosted, _) = board
        .in_session("GET", "/ui/projects", &cookie, &boosted, None)
        .await;
    let (project_boosted, _) = board
        .in_session(
            "GET",
            &format!("/ui/projects/{some_project}"),
            &cookie,
            &boosted,
            None,
        )
        .await;
    let (settings_boosted, _) = board
        .in_session("GET", "/ui/settings", &cookie, &boosted, None)
        .await;
    let save_form = serde_urlencoded::to_string([
        ("csrf", csrf.as_str()),
        ("scope", "user"),
        ("key", "ui.board_column_cap"),
        ("ui.board_column_cap:value", "20"),
    ])
    .unwrap();
    let (setting_saved, saved_body) = board
        .in_session("POST", "/ui/settings/set", &cookie, &item, Some(save_form))
        .await;
    assert!(saved_body.contains("toast-undo"), "{saved_body}");
    let (_, needs_html) = board
        .in_session("GET", "/ui/needs", &cookie, &[], None)
        .await;
    let key = value_after(&needs_html, r#"name="key" value=""#);
    let fingerprint = value_after(&needs_html, r#"name="fingerprint" value=""#);
    let hide_form = serde_urlencoded::to_string([
        ("csrf", csrf.as_str()),
        ("key", &key),
        ("fingerprint", &fingerprint),
        ("for", "1h"),
        ("back", "/ui/needs"),
    ])
    .unwrap();
    // With the tab still open, the action's out-of-band counts come from the hub's snapshot
    // (the hub's recomputation after the hide is not this request's cost).
    let (snooze, snooze_body) = board
        .in_session("POST", "/ui/needs/hide", &cookie, &item, Some(hide_form))
        .await;
    assert!(
        snooze_body.contains(r#"id="tab-need-count""#),
        "out-of-band counts: {snooze_body}"
    );
    drop(tab);
    // A finished, unseen task to Ack.
    let me = &board.agents[0];
    let done = board
        .state
        .tasks
        .create(
            Caller::Agent(me),
            NewTask {
                project_id: me.agent.project_id.unwrap(),
                title: "finished".into(),
                body: "b".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    board.state.tasks.claim(me, done.id).await.unwrap();
    board
        .state
        .tasks
        .complete(
            me,
            done.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    let ack_form =
        serde_urlencoded::to_string([("csrf", csrf.as_str()), ("back", "/ui/board")]).unwrap();
    let (ack, ack_body) = board
        .in_session(
            "POST",
            &format!("/ui/tasks/{}/ack", done.id),
            &cookie,
            &item,
            Some(ack_form),
        )
        .await;
    assert!(ack_body.contains(r#"id="done-unseen""#), "{ack_body}");

    // A hook's calls, for the first agent (its token is `tokens[0]`, host mac), on a board
    // of the same shape whose UI was never opened: on `board` the warm top-bar counts are
    // recomputed in the background after each of these calls' events, and these costs are
    // read from the store's totals, not from the request's own tally.
    let (hooks, _hooks_db) = seed().await;
    // Warm its in-process caches as `board`'s were, without warming the counts.
    let hooks_ui = hooks.state.clone().with_timing(axle::http::Timing {
        pulse_warm_for: std::time::Duration::ZERO,
        ..hooks.state.timing
    });
    for path in ["/ui/", "/ui/board", "/ui/needs", "/ui/pulse"] {
        ui_on(&hooks_ui, path).await;
    }
    let me = &hooks.agents[0];
    let heartbeat_body = json!({ "session_id": me.session.id });
    hooks
        .v1("POST", "/v1/heartbeat", Some(heartbeat_body.clone()))
        .await;
    let heartbeat = hooks
        .v1("POST", "/v1/heartbeat", Some(heartbeat_body))
        .await;
    let inbox_path = format!("/v1/inbox/summary?session={}", me.session.id);
    let inbox = hooks.v1("GET", &inbox_path, None).await;
    let whoami_v1 = hooks.v1("GET", "/v1/whoami", None).await;

    // MCP tool calls over the real transport, for the same agent.
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(hooks.mcp_url.as_str())
            .auth_header(hooks.tokens[0].clone())
            .custom_headers(
                [
                    ("x-axl-project", "github.com/acme/p0"),
                    ("x-axl-host", "mac"),
                    ("x-axl-harness", "claude-code"),
                    ("x-axl-session", &me.session.id.to_string()),
                ]
                .into_iter()
                .map(|(k, v)| {
                    (
                        axum::http::HeaderName::from_static(k),
                        axum::http::HeaderValue::from_str(v).unwrap(),
                    )
                })
                .collect(),
            ),
    );
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("axle-test", "0"),
    )
    .serve(transport)
    .await
    .unwrap();
    let call = |name: &'static str| {
        let client = &client;
        async move {
            let r = client
                .call_tool(CallToolRequestParams::new(name.to_string()))
                .await
                .unwrap();
            assert_ne!(r.is_error, Some(true), "{name}: {r:?}");
        }
    };
    // The first call registers the session's activity (throttled after that).
    call("whoami").await;
    let whoami = measure(&hooks.state, call("whoami")).await;
    let fetch_inbox = measure(&hooks.state, call("fetch_inbox")).await;
    let task_list = measure(&hooks.state, call("task_list")).await;

    report(&[
        ("GET /ui/ (home)", &overview),
        ("GET /ui/activity", &activity),
        ("GET /ui/activity?view=all", &activity_all),
        ("GET /ui/activity finished", &finished),
        ("GET /ui/projects", &projects),
        ("GET /ui/projects/{id}", &project_page),
        ("GET /ui/settings", &settings),
        ("GET /ui/settings?scope=", &settings_project),
        ("GET /ui/projects (boosted)", &projects_boosted),
        ("GET /ui/projects/{id} (b.)", &project_boosted),
        ("GET /ui/settings (boosted)", &settings_boosted),
        ("POST /ui/settings/set (htmx)", &setting_saved),
        ("GET /ui/ (home, boosted)", &home_boosted),
        ("GET /ui/home/attention", &home_attention),
        ("GET /ui/home/panel", &home_panel),
        ("GET /ui/activity (boosted)", &activity_boosted),
        ("GET /ui/activity fin. (b.)", &finished_boosted),
        ("GET /ui/pulse (top bar)", &pulse),
        ("GET /ui/board", &board_page),
        ("GET /ui/needs", &needs),
        ("GET /ui/tasks/{id}", &task),
        ("GET /ui/tasks/{id}/timeline", &timeline),
        ("GET /ui/engine", &engine),
        ("GET /ui/metrics", &metrics),
        ("GET /ui/board (boosted)", &board_boosted),
        ("GET /ui/pulse (cold)", &pulse_cold),
        ("GET /ui/pulse (shared)", &pulse_shared),
        ("GET /ui/needs-you (shared)", &strip_shared),
        ("GET /ui/scope/controls (sh.)", &scope_shared),
        ("GET /ui/counters (shared)", &counters_shared),
        ("POST /ui/needs/hide (htmx)", &snooze),
        ("POST /ui/tasks/{id}/ack", &ack),
        ("POST /v1/heartbeat", &heartbeat),
        ("GET /v1/inbox/summary", &inbox),
        ("GET /v1/whoami", &whoami_v1),
        ("mcp whoami", &whoami),
        ("mcp fetch_inbox", &fetch_inbox),
        ("mcp task_list", &task_list),
    ]);

    // Budgets: none of these grows with the number of tasks, agents or sessions (each was
    // several reads per row before). Raise one only with a reason.
    // Every `/ui` budget includes one session call: UI sessions live in the database so
    // every replica knows them, so each request reads its session (`ui_session`, one
    // primary-key read) or, without a cookie, starts one (`create_ui_session`). That call
    // replaced an in-memory lookup and raised each `/ui` budget by one.
    // A full page computes the top bar's shared counts when no tab is open; they include the
    // human inbox's unread count (one read) since the live counters (Activity's "N unread").
    // Quick scope choices add one constant-time project_activity read to rank the five
    // projects with the newest activity on each full-page request.
    // Needs you's "Keeps being released" kind lists the backlog (one read; one more for
    // the newest `backlogged` events when it is not empty), so every count it feeds grew by
    // one.
    let budget = |route: &str, cost: &Cost, max: u64| {
        assert!(
            cost.calls <= max,
            "{route}: {} store calls, budget {max}: {:?}",
            cost.calls,
            cost.by_method
        );
    };
    // The computed counts include the human inbox's unread count (one read), so the counters
    // sink answers Activity's "N unread" from the shared snapshot.
    // Needs you reads every live agent in one call (`Labels::prefetch_agents`) instead of
    // one `get_agent` per card: one more call on this small board, a constant one, where a
    // large one saved a call per card (`needs_you_calls_do_not_grow_with_items`). Each page
    // whose top bar computes the shared counts here pays that one call.
    // Needs you's "PR needs a fixer" reads the open tasks (one list, for every follow-up):
    // one more call on each page whose top bar computes the shared counts.
    // Needs you's "Repeated queue removals" reads the last 24 hours' repeated dequeues (one
    // grouped read; the task lists only when it finds any): one more call on the same pages.
    // The board resolves external source links for all its lanes in one batched read.
    // Plan cards read their tasks' newest `plan_submitted` events in one read, for the model
    // each plan was written on: one more call on every page whose top bar computes the
    // shared counts (home, activity, board, projects, project page, settings, needs, task
    // page, engine), and on hiding a card in place. The settings page also reads the models
    // each machine reported (`reported_models`, one read) for the planning-model row.
    // Needs you's "Stale holder" cards read the held tasks' owner activity (`task_activity`,
    // one batched read; their PRs come with the delivery cards' read): one more call on each
    // page whose top bar computes the shared counts.
    // Busy-silence cards add three constant reads when computing the top bar: held tasks,
    // live sessions, and open delegations.
    // The Backlog tab's count is one indexed `count_tasks` in the shared counts: one more
    // call on each page whose top bar computes them (top bar, home, activity, board,
    // projects, project page, settings, needs, task page, engine), none on a shared read.
    // Fleets 2/7: Needs you's fleet cards read the enrolled nodes and the live runs (two
    // reads; with neither, the fleet is off and nothing more is read): two more calls on each page whose top bar
    // computes the shared counts. The board reads every live fleet run once per render for
    // the cards' "Running on macmini" words (one more on the board, boosted or not); the task
    // page's Fleet panel reads the task's runs and the nodes (two more).
    // Needs you's config cards (Config change, Config file refused) read the open pending
    // changes and the refused config files, one read each (the layers in force come from the
    // settings cache): two more calls on each page whose top bar computes the shared counts,
    // none on a shared read.
    // Needs you's "Event sink stopped" cards read every approval (one read; the sinks'
    // delivery rows only when one is stopped): one more call on each page whose top bar
    // computes the shared counts.
    // Needs you's "No releases" cards read every project's delivery settings once (the
    // merged tasks and their stages only when a project has Released on): one more call
    // on each page whose top bar computes the shared counts.
    // Warm counts: the first full page keeps the shared counts current for
    // `PULSE_WARM_FOR` with no tab open, so every later full page here reads them (none of
    // the computed calls listed above). "top bar, computed" is what one computation costs.
    budget("top bar", &pulse, 1);
    budget("top bar, computed", &pulse_cold, 38);
    budget("top bar, shared", &pulse_shared, 1);
    budget("strip summary, shared", &strip_shared, 1);
    budget("scope controls, shared", &scope_shared, 1);
    budget("counters, shared", &counters_shared, 1);
    // UI rework 6/6: the board has no project picker of its own (the top bar's scope), so
    // it no longer reads which projects have board work.
    // Rebases 2/5: the cards' "overlaps #N (same code)" chips read every live branch's
    // hunks once per render (`live_branch_hunks`, one read).
    // Standing jobs 3/5: the cards' "Standing job" chips read their jobs' names once per
    // render (`list_task_standing_jobs`, one batched read, none without cards).
    // The boosted request creates the UI session, and the spec-wait explanation adds one
    // batched linked-PR read (`task_prs`) for the claimed cards.
    // Automatic plan approval: cards whose plan waits on the owner read their latest
    // `plan_submitted` events once (one batched read; the queue only when one opted in).
    budget("board, boosted", &board_boosted, 44);
    // Hiding a plan card rebuilds it, with its plan's `plan_submitted` event (one read).
    budget("snooze in place", &snooze, 6);
    budget("ack in place", &ack, 7);

    // Home: the shared counts (computed here, no tab open), the panel's task lists by state,
    // its agents' sessions and Recent (the shared counts include the unread count). The
    // panel's delivery-health line adds three constant-time reads (follow-ups by day, owner
    // waits, first push to deployed). Busy-silence cards add three constant reads through
    // the shared top bar: held tasks, live sessions, and open delegations.
    // Standing jobs 3/5: the agent rows' "handles" read every enabled pinned job once
    // (`list_pinned_standing_jobs`, none without agent rows); the boosted home stays within
    // its budget. Their "skills served" lines read the sessions' served skills once
    // (`session_skills`).
    budget("home", &overview, 20);
    budget("home, boosted", &home_boosted, 20);
    budget("home attention re-fetch", &home_attention, 4);
    budget("home panel re-fetch", &home_panel, 20);
    // Activity: the top bar's counts plus one read per list; thread titles in one read.
    // Busy-silence cards add three constant reads to the shared top bar: held tasks, live
    // sessions, and open delegations.
    budget("activity", &activity, 6);
    budget("activity, all messages", &activity_all, 6);
    // The cross-replica event relay adds one outbox page read on each request.
    budget("activity, finished", &finished, 3);
    budget("activity, boosted", &activity_boosted, 7);
    budget("activity finished, boosted", &finished_boosted, 4);
    // The strip's shared counts include the unread count (one read).
    // Rebases 2/5: plus the same-code chips' one `live_branch_hunks` read.
    // Standing jobs 3/5: plus the chips' one `list_task_standing_jobs` read. Claimed cards'
    // Claimed cards' spec waits add one batched `task_prs` read.
    // Plus the plan cards' one batched `plan_submitted` read.
    budget("board", &board_page, 44);
    // Projects: one read each for the projects, deliveries, settings, webhook health and
    // every project's App repository links (the filters), the task lists by state Home reads
    // too, and the top bar; nothing per project.
    budget("projects", &projects, 12);
    budget("projects, boosted", &projects_boosted, 13);
    // A project's page: its delivery, webhook, signals, autonomy status, recent wakes and
    // App repository links ("last seen via").
    // A project page reads source configuration and queued lifecycle-effect health.
    // Findings: one list read, plus one history read per listed note (none here).
    // Docs: one more list read, of the project's open docs (no bodies).
    // Waiting for an agent: one list read of its open tasks, plus one history read per
    // sanctioned one (none here) for a current `not_routed` note.
    // Reprioritize backlog: one capped read of the open tasks, and one of the backlog when
    // fewer than two are open (as here), to decide whether the button shows.
    budget("project page", &project_page, 24);
    budget("project page, boosted", &project_boosted, 22);
    // Settings: every scope's rows in one read and the projects (both cached for 30 s) and
    // the top bar, which includes the unread count (GitHub credentials moved to the Tokens
    // page). Config files: the open pending changes and the refused files, one read each.
    budget("settings", &settings, 4);
    // A project's page also lists its standing jobs, reads approvals once to populate the
    // risk-tier picker, and reads its config sync diagnostic. Other settings consumers skip
    // those project-scoped reads.
    budget("settings, a project", &settings_project, 7);
    assert_eq!(
        settings_project.by_method.get("extension_approvals"),
        Some(&1)
    );
    budget("settings, boosted", &settings_boosted, 4);
    // A save in place: the scope's rows before, the write, its outbox row; the row it
    // answers with reads the (just cleared, then cached) settings once; the workspace repo's
    // locks are checked before the write (one read of the config file layers), and the row
    // reads the open pending changes for its own.
    budget("setting saved in place", &setting_saved, 7);
    budget("needs", &needs, 37);
    // The task page: the confirm dialogs are markup only; nothing per subtask, link or message.
    // It reads the latest estimate event, or the creation event when no revision exists.
    // A task page also reads its external source reference for the issue link.
    // Rebases 2/5: its Same code list reads the project's live hunks (one read).
    // Findings: the task's other projects and one read of the notes naming the task per
    // project (one here).
    // Guardrails: the Checks panel reads the task's `checked` events and its last push (two
    // reads).
    // Standing jobs 3/5: the "Standing job" chip reads the task's job (one read).
    // Registry links read the project's enabled extension approvals once, even when none
    // are enabled; this fixed cost keeps the page bounded as tasks and links grow.
    // The wake engine's "Wake decisions" list reads the task's last ten wake attempts (one
    // read).
    // Operator API 2/3: the history's "you, via <device>" reads the task's device-made
    // events once, when the page shows an event of the human's (one read).
    budget("task page", &task, 41);
    // The Timeline panel (a fragment): the session, the task, one children read per level of
    // its tree (one here, a leaf) and one page of spans. Nothing per span or per task.
    budget("timeline fragment", &timeline, 4);
    // Engine: the top bar, one read per panel (queue, repos, failures, budget, removals),
    // and one delivery-settings read to list stage rules that do not apply to each project.
    // The repos panel also reads linked-PR repositories (including cross-project PRs and
    // done tasks' late links) in one read. The #489 stack adds one bounded health sample; this
    // branch adds one more bounded failed-action lookup for the label-permission notice. The
    // status line reads the engine's last stored pass (one row), credential or not.
    budget("engine", &engine, 13);
    // Metrics: the session, the process report's four reads (stages and the rest, follow-ups
    // by day, owner waits, first push to deployed) and velocity's five (merges, features,
    // WIP spans, release cadence, merge-queue events, run at once); projects and settings
    // come from the cache and the top bar from the warm counts. Nothing per task, merge or
    // project.
    budget("metrics", &metrics, 10);
    budget("heartbeat", &heartbeat, 4);
    budget("inbox summary", &inbox, 3);
    // whoami's findings summary: the session's reservations and two board reads. Held
    // tasks the human created add one read of their external refs (an imported task is
    // framed as from its source). Its skill list reads the sources (no source: nothing more).
    // Its plugin questions read the machine's install report (none reported: nothing more).
    budget("mcp whoami", &whoami, 13);
    // `available_tasks` is ranked by fit: one read of the caller's capability profile.
    budget("mcp fetch_inbox", &fetch_inbox, 8);
    budget("mcp task_list", &task_list, 11);
    // Every authenticated call checks its token and grants in one read, and an MCP call
    // resolves its caller with two more (its machine alias and its session); projects and
    // agents come from the cache.
    for cost in [&whoami, &fetch_inbox, &task_list] {
        assert_eq!(cost.by_method.get("check_token_scopes"), Some(&1));
        assert_eq!(cost.by_method.get("create_session"), Some(&1));
        assert_eq!(cost.by_method.get("host_alias"), Some(&1));
        for cached in [
            "check_token",
            "token_scopes",
            "upsert_project",
            "upsert_agent",
            "get_agent",
            "get_project",
        ] {
            assert_eq!(cost.by_method.get(cached), None, "{cached}");
        }
    }
}

/// Needs you's store calls do not grow with the number of items: the same shapes at 5 and
/// at 50 projects (a claimed task with a PR, a blocked one, a delivering one, a plan to
/// approve and urgent mail each) cost the same number of calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn needs_you_calls_do_not_grow_with_items() {
    let mut costs = Vec::new();
    for n in [5, 50] {
        let (board, _db) = seed_n(n).await;
        let cost = board.ui("/ui/needs").await;
        println!(
            "needs n={n}: {} calls, {:.0} ms, {:?}",
            cost.calls, cost.millis, cost.by_method
        );
        costs.push(cost);
    }
    let grew: Vec<_> = costs[1]
        .by_method
        .iter()
        .filter(|(m, n)| costs[0].by_method.get(*m).copied().unwrap_or(0) < **n)
        .collect();
    assert!(grew.is_empty(), "calls that grow with the items: {grew:?}");
}

/// The engine page's store calls do not grow with the number of projects: with auto-merge
/// on in the owner's defaults (so every project's merge guard is watched) and cold caches,
/// the first `GET /ui/engine` costs the same calls by method at 5 and at 50 projects.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_calls_do_not_grow_with_projects() {
    let mut costs = Vec::new();
    for n in [5, 50] {
        let (board, _db) = seed_n(n).await;
        board
            .state
            .store
            .put_setting(
                axle::settings::SettingScope::User,
                "delivery.auto_merge",
                Some(&json!("on")),
                "test",
                T0,
            )
            .await
            .unwrap();
        let cost = board.ui("/ui/engine").await;
        println!(
            "engine n={n}: {} calls, {:.0} ms, {:?}",
            cost.calls, cost.millis, cost.by_method
        );
        costs.push(cost);
    }
    let grew: Vec<_> = costs[1]
        .by_method
        .iter()
        .filter(|(m, n)| costs[0].by_method.get(*m).copied().unwrap_or(0) < **n)
        .collect();
    assert!(
        grew.is_empty(),
        "calls that grow with the projects: {grew:?}"
    );
}

/// Adds to each of the first `projects` projects of `board` a stack of three open PRs
/// (`s1` on `main`, `s2` on `s1`, `s3` on `s2`), one delivering task each, with Axle's PR
/// rows and the engine's snapshots: open, CI passing, mergeable (ready to merge).
async fn add_stacks(board: &Board, projects: usize) {
    let state = &board.state;
    let host = axle::delivery::engine::github::github_host(&state.config.github.api_url);
    for p in 0..projects {
        let a = board.agents[p * 2].clone();
        let repo = format!("acme/p{p}");
        for i in 1..=3i64 {
            let number = 300 + i;
            let (head_ref, base_ref) = (
                format!("s{i}"),
                if i == 1 {
                    "main".into()
                } else {
                    format!("s{}", i - 1)
                },
            );
            let head = format!("{i}").repeat(40);
            let t = state
                .tasks
                .create(
                    Caller::Agent(&a),
                    NewTask {
                        project_id: a.agent.project_id.unwrap(),
                        title: format!("p{p} stack {i}"),
                        body: "body".into(),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
            state.tasks.claim(&a, t.id).await.unwrap();
            state
                .delivery
                .link_pr(
                    Caller::Agent(&a),
                    t.id,
                    &format!("https://github.com/{repo}/pull/{number}"),
                )
                .await
                .unwrap();
            let done = state
                .tasks
                .complete(&a, t.id, Completion::default())
                .await
                .unwrap();
            assert_eq!(done.status, TaskStatus::Delivering);
            state
                .store
                .update_pr_snapshot(
                    &axle::store::PrSnapshot {
                        repo: repo.clone(),
                        number,
                        state: axle::domain::PrState::Open,
                        title: format!("PR {number}"),
                        head_ref: head_ref.clone(),
                        head_sha: head.clone(),
                        base_ref: base_ref.clone(),
                        default_branch: Some("main".into()),
                        merged_at: None,
                        merge_commit_sha: None,
                        mergeable: Some("clean".into()),
                        opened_at: None,
                    },
                    state.clock.now(),
                )
                .await
                .unwrap();
            let snap = json!({
                "repo": {"forge": "github", "host": host, "path": repo},
                "change": {
                    "number": number, "state": "open", "draft": false, "title": "t",
                    "author": {"login": "octo", "bot": false},
                    "source_branch": head_ref, "target_branch": base_ref,
                    "default_branch": "main", "head_sha": head, "base_sha": "base",
                    "mergeable": true, "merge_state": "clean", "commits": [],
                    "commits_complete": true,
                    "files": [{"path": "docs/guide.md", "additions": 1, "deletions": 0,
                               "change": "modified", "previous_path": null}],
                    "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
                    "merged_at": null, "merge_method": null
                },
                "checks": {"rollup": "passing", "complete": true, "items": []},
                "reviews": {"items": [], "complete": true},
                "threads": {"items": [], "complete": true},
                "conversation": {"comments": [], "complete": true},
                "taken_at": "2026-12-10T09:00:00Z",
                "observed_with": "env:AXL_GITHUB_TOKEN"
            });
            let key = axle::store::PrKey {
                forge: "github".into(),
                host: host.clone(),
                repo_path: repo.clone(),
                number,
            };
            state
                .store
                .upsert_pr_snapshot(&axle::store::SnapshotWrite {
                    key: &key,
                    head_sha: &head,
                    base_sha: "base",
                    state: "open",
                    draft: false,
                    ci: "passing",
                    merge_state: "clean",
                    patch_hash: None,
                    snapshot: &snap,
                    credential: "env:AXL_GITHUB_TOKEN",
                    taken_at: state.clock.now(),
                })
                .await
                .unwrap();
        }
    }
}

/// Needs you's store calls do not grow with open stacks: every project's delivering stack
/// of three PRs, at 5 and at 50 projects, is read in the same calls (no `pr_snapshot` per PR).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn needs_you_calls_do_not_grow_with_stacks() {
    let mut costs = Vec::new();
    for n in [5, 50] {
        let (board, _db) = seed_n(n).await;
        add_stacks(&board, n).await;
        let cost = board.ui("/ui/needs").await;
        println!(
            "needs with stacks n={n}: {} calls, {:.0} ms, {:?}",
            cost.calls, cost.millis, cost.by_method
        );
        assert!(
            !cost.by_method.contains_key("pr_snapshot"),
            "{:?}",
            cost.by_method
        );
        assert!(
            cost.by_method.contains_key("pr_snapshots"),
            "the stacks were read: {:?}",
            cost.by_method
        );
        costs.push(cost);
    }
    let grew: Vec<_> = costs[1]
        .by_method
        .iter()
        .filter(|(m, n)| costs[0].by_method.get(*m).copied().unwrap_or(0) < **n)
        .collect();
    assert!(grew.is_empty(), "calls that grow with the stacks: {grew:?}");
}

/// The top bar's computed counts keep their budget with ready stacks open (`add_stacks` on
/// two of `seed`'s projects): the stacks' reads are batched, not one per PR or per chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn top_bar_budget_holds_with_ready_stacks() {
    let (board, _db) = seed().await;
    add_stacks(&board, 2).await;
    for path in ["/ui/", "/ui/board", "/ui/needs", "/ui/pulse"] {
        board.ui(path).await;
    }
    let cold = board.state.clone().with_timing(axle::http::Timing {
        pulse_warm_for: std::time::Duration::ZERO,
        ..board.state.timing
    });
    let pulse_cold = ui_on(&cold, "/ui/pulse").await;
    report(&[("GET /ui/pulse (cold, stacks)", &pulse_cold)]);
    assert!(
        pulse_cold.calls <= 42,
        "{} store calls, budget 42: {:?}",
        pulse_cold.calls,
        pulse_cold.by_method
    );
}

/// The board's store calls do not grow with its cards either (`needs_you_calls_…`'s
/// shapes at 5 and at 50 projects).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn board_calls_do_not_grow_with_items() {
    let mut costs = Vec::new();
    for n in [5, 50] {
        let (board, _db) = seed_n(n).await;
        let cost = board.ui("/ui/board").await;
        println!(
            "board n={n}: {} calls, {:.0} ms, {:?}",
            cost.calls, cost.millis, cost.by_method
        );
        costs.push(cost);
    }
    let grew: Vec<_> = costs[1]
        .by_method
        .iter()
        .filter(|(m, n)| costs[0].by_method.get(*m).copied().unwrap_or(0) < **n)
        .collect();
    assert!(grew.is_empty(), "calls that grow with the items: {grew:?}");
}

/// One measurement of autonomy's routes on a board with `projects` projects that all have
/// autonomy on (`chain`): three with agents, sessions, every task shape and a resume nudge
/// out on a claimed and a planning task, the rest bare. Returns `status_on`, `/ui/counters`
/// (computed: no tab open), `/ui/board`, `/ui/needs` and `/ui/board/autonomy`.
async fn autonomy_costs(projects: usize) -> Vec<(&'static str, Cost)> {
    let (board, _db) = seed_n(3).await;
    let state = &board.state;
    for i in 3..projects {
        state
            .store
            .upsert_project(&format!("github.com/acme/bare{i}"), "bare", T0)
            .await
            .unwrap();
    }
    for p in state.store.list_projects().await.unwrap() {
        axle::service::settings::set(
            &*state.store,
            T0,
            axle::settings::SettingScope::Project(p.id),
            "work.autonomy",
            &json!("chain"),
        )
        .await
        .unwrap();
    }
    // A resume nudge on each seeded project's claimed and planning tasks.
    for status in [TaskStatus::Claimed, TaskStatus::Planning] {
        for t in state
            .store
            .list_tasks(&axle::store::TaskFilter {
                status: Some(status),
                ..Default::default()
            })
            .await
            .unwrap()
        {
            state
                .store
                .insert_wake_attempt(&axle::domain::WakeAttempt {
                    id: uuid::Uuid::now_v7(),
                    kind: axle::domain::WakeKind::Wake,
                    trigger: axle::domain::WakeTrigger::AutonomyResume,
                    task_id: Some(t.id),
                    session_id: t.owner_session_id,
                    from_agent_id: None,
                    runner_id: None,
                    run_id: None,
                    outcome: axle::domain::WakeOutcome::Sent,
                    detail: None,
                    pr_url: None,
                    at: T0,
                })
                .await
                .unwrap();
        }
    }
    // Warm what is cached in process, as in a running server.
    for path in ["/ui/board", "/ui/needs", "/ui/counters"] {
        board.ui(path).await;
    }
    let status = measure(state, async {
        let on = state.autonomy.status_on().await.unwrap();
        assert_eq!(on.len(), projects);
    })
    .await;
    vec![
        ("status_on", status),
        ("/ui/counters", board.ui("/ui/counters").await),
        ("/ui/board", board.ui("/ui/board").await),
        ("/ui/needs", board.ui("/ui/needs").await),
        ("/ui/board/autonomy", board.ui("/ui/board/autonomy").await),
    ]
}

/// Autonomy's evaluation reads every project's data in batches: `status_on`, the counters,
/// the board and Needs you cost the same store calls at 10 and at 100 projects with autonomy
/// on (they were several reads per project, about 15 per project for the counters).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn autonomy_calls_do_not_grow_with_projects() {
    let small = autonomy_costs(10).await;
    let large = autonomy_costs(100).await;
    for ((route, a), (_, b)) in small.iter().zip(&large) {
        println!(
            "{route}: {} calls at 10 projects, {} at 100 ({:.0} ms); 100: {:?}",
            a.calls, b.calls, b.millis, b.by_method
        );
    }
    for ((route, a), (_, b)) in small.iter().zip(&large) {
        let grew: Vec<_> = b
            .by_method
            .iter()
            .filter(|(m, n)| a.by_method.get(*m).copied().unwrap_or(0) < **n)
            .collect();
        assert!(
            grew.is_empty(),
            "{route}: calls that grow with projects: {grew:?}"
        );
    }
}

/// What `/ui/counters`, `/ui/board`, `/ui/needs` and `/ui/board/autonomy` cost on the
/// autonomy seed (`autonomy_costs`' shape, 10 projects) with autonomy `on` or off
/// everywhere, once autonomy's status snapshot is published (the worker's pass did).
async fn warm_costs(on: bool) -> (Vec<(&'static str, Cost)>, Cost) {
    let (board, _db) = seed_n(3).await;
    let state = &board.state;
    for i in 3..10 {
        state
            .store
            .upsert_project(&format!("github.com/acme/bare{i}"), "bare", T0)
            .await
            .unwrap();
    }
    if on {
        for p in state.store.list_projects().await.unwrap() {
            axle::service::settings::set(
                &*state.store,
                T0,
                axle::settings::SettingScope::Project(p.id),
                "work.autonomy",
                &json!("chain"),
            )
            .await
            .unwrap();
        }
    }
    // The cost of one cold computation (what a request without a snapshot pays once).
    let cold = measure(state, async {
        state.autonomy.publish().await.unwrap();
    })
    .await;
    for path in ["/ui/board", "/ui/needs", "/ui/counters"] {
        board.ui(path).await;
    }
    let routes = vec![
        ("/ui/counters", board.ui("/ui/counters").await),
        ("/ui/board", board.ui("/ui/board").await),
        ("/ui/needs", board.ui("/ui/needs").await),
        ("/ui/board/autonomy", board.ui("/ui/board/autonomy").await),
    ];
    (routes, cold)
}

/// With autonomy's snapshot published, a warm request makes no autonomy store call: every
/// route costs, method by method, what it costs with autonomy off everywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn warm_requests_make_no_autonomy_calls() {
    let (on, cold) = warm_costs(true).await;
    let (off, _) = warm_costs(false).await;
    println!(
        "cold snapshot computation: {} calls: {:?}",
        cold.calls, cold.by_method
    );
    for ((route, a), (_, b)) in on.iter().zip(&off) {
        println!(
            "{route}: {} calls with autonomy on (warm), {} with it off; on: {:?}",
            a.calls, b.calls, a.by_method
        );
    }
    for ((route, a), (_, b)) in on.iter().zip(&off) {
        let extra: Vec<_> = a
            .by_method
            .iter()
            .filter(|(m, n)| b.by_method.get(*m).copied().unwrap_or(0) < **n)
            .collect();
        assert!(extra.is_empty(), "{route}: autonomy calls: {extra:?}");
    }
}

/// What one wake-routing call cost: store calls and pool checkouts on its own task, and its
/// calls by method.
async fn tallied<F: std::future::Future<Output = ()>>(
    run: F,
) -> (u64, u64, BTreeMap<&'static str, u64>) {
    let tally = Arc::new(axle::store::metered::StoreTally::default());
    axle::store::metered::StoreTally::scope(tally.clone(), run).await;
    let by_method = tally
        .top(usize::MAX)
        .into_iter()
        .map(|m| (m.method, m.calls))
        .collect();
    (tally.calls(), tally.acquires(), by_method)
}

/// Wake routing's store calls: a turn going idle with 3 queued tasks to place, then a new
/// task announced to a project with 10 live, wakeable sessions (2 idle, 8 busy or reserved).
/// Both made one or more calls per session or candidate (a wake-log row, a pending wake,
/// cap counts).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wake_routing_calls() {
    use axle::domain::{TurnState, WakeChannel};
    let (store, _db) = common::sqlite_store().await;
    let clock = Arc::new(axle::clock::TestClock::new(T0));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_UI_AUTH" => Some("none".into()),
        // The classic pages' costs (the React board is a static shell).
        "AXL_UI_REACT" => Some("off".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock.clone(), config);
    let (token, _) = state.auth.create("mac").await.unwrap();
    let resolve = |i: usize| {
        let state = state.clone();
        async move {
            IdentityService::resolve(
                &*state.store,
                &*state.clock,
                IdentityInput {
                    project_key: Some("github.com/acme/wake".into()),
                    folder: None,
                    host: format!("host{}", i % 3),
                    harness: "claude-code".into(),
                    session: SessionId::new(),
                    token,
                },
            )
            .await
            .unwrap()
        }
    };
    let first = resolve(0).await;
    let project = first.agent.project_id.unwrap();
    let new = |title: &str| NewTask {
        project_id: project,
        title: title.into(),
        body: "body".into(),
        ..NewTask::default()
    };
    // Three sanctioned tasks created while no session is live: they queue.
    for i in 0..3 {
        state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    start_now: true,
                    ..new(&format!("queued {i}"))
                },
            )
            .await
            .unwrap();
    }
    let mut sessions = vec![first];
    for i in 1..10 {
        sessions.push(resolve(i).await);
    }
    for (i, r) in sessions.iter().enumerate() {
        let idle = i % 2 == 0;
        state
            .store
            .report_turn(
                r.session.id,
                Some(if idle {
                    TurnState::Idle
                } else {
                    TurnState::Busy
                }),
                Some(WakeChannel::ClaudeSocket),
                T0 - time::Duration::seconds(10),
            )
            .await
            .unwrap();
        state.store.touch_heartbeat(r.session.id, T0).await.unwrap();
    }
    let (turn_calls, turn_acq, turn_by) = tallied(async {
        state
            .wake
            .on_turn(sessions[1].session.id, TurnState::Idle)
            .await
            .unwrap();
    })
    .await;
    let (create_calls, create_acq, create_by) = tallied(async {
        state
            .tasks
            .create(Caller::Human, new("announced"))
            .await
            .unwrap();
    })
    .await;
    println!("WAKE idle turn: {turn_calls} calls, {turn_acq} checkouts: {turn_by:?}");
    println!("WAKE task_create: {create_calls} calls, {create_acq} checkouts: {create_by:?}");
    // Before batching: 53 calls for the turn (6 cap counts per route) and 56 for the
    // create (a billing, an account and a wake-log row per session, a pending wake per
    // deferred one). The router's subscription gate adds a billing, an account and a limit
    // read per route (3 routes here): 38 before it. A task the human created adds one
    // read of its external refs per route, for the title's frame (an imported task is
    // framed as from its source): 47 before that. The wake engine adds two attempt reads
    // per route, so a queued task keeps a held new-task announcement's trigger on retry
    // (spec 2026-12-22-wake-engine): 49 before it.
    // Fruitless rounds (`work.fruitless_release_limit`) add one read of the task's newest
    // events per route: 55 before it. The due-continuation poll adds one per route: 58.
    assert!(
        turn_calls <= 61,
        "idle turn: {turn_calls} calls: {turn_by:?}"
    );
    // Task creation checks each of the at most ten candidate sessions for model-specific
    // limit stops: ten bounded reads raise the previous 19-call budget to 35.
    assert!(
        create_calls <= 35,
        "task_create: {create_calls} calls: {create_by:?}"
    );
    for per_session in ["defer_wake", "insert_wake_attempt", "count_wake_attempts"] {
        assert_eq!(create_by.get(per_session), None, "{per_session}");
    }
    assert_eq!(turn_by.get("count_wake_attempts"), None);
}

/// Delivery history `/ui/metrics` reads: `merges` merges of five files each in the last 30
/// days, and `features` done feature trees (a root with a PR and two claimed, completed
/// children, each with its work spans).
async fn add_metrics_history(board: &Board, merges: i64, features: usize) {
    let store = &board.state.store;
    let files: Vec<String> = (0..5).map(|f| format!("src/area/f{f}.rs")).collect();
    let revert = axle::delivery::followups::RevertMarks::default();
    for n in 0..merges {
        let title = format!("feat: history {n}");
        store
            .record_delivery_merge(&axle::store::DeliveryMergeWrite {
                repo: "acme/p0",
                number: 5_000 + n,
                title: &title,
                merge_sha: None,
                merged_at: T0 - time::Duration::hours(1 + n),
                merged_by: None,
                is_release: false,
                revert: &revert,
                body_read: false,
                files: &files,
                hunks: None,
                base_hunks: None,
                observed_at: None,
                additions: Some(n),
                deletions: Some(1),
                opened_at: None,
            })
            .await
            .unwrap();
    }
    let a = board.agents[0].clone();
    let done = Completion {
        summary: "done".into(),
        ..Completion::default()
    };
    for f in 0..features {
        let new = |title: String, parent: Option<TaskId>| NewTask {
            project_id: a.agent.project_id.unwrap(),
            parent_id: parent,
            title,
            body: "body".into(),
            requires_plan: Some(false),
            ..NewTask::default()
        };
        let root = board
            .state
            .tasks
            .create(Caller::Agent(&a), new(format!("feature {f}"), None))
            .await
            .unwrap();
        board.state.tasks.claim(&a, root.id).await.unwrap();
        for c in 0..2 {
            let kid = board
                .state
                .tasks
                .create(
                    Caller::Agent(&a),
                    new(format!("step {f}.{c}"), Some(root.id)),
                )
                .await
                .unwrap();
            board.state.tasks.claim(&a, kid.id).await.unwrap();
            board
                .state
                .tasks
                .complete(&a, kid.id, done.clone())
                .await
                .unwrap();
        }
        board
            .state
            .delivery
            .link_pr(
                Caller::Agent(&a),
                root.id,
                &format!("https://github.com/acme/p0/pull/{}", 9_000 + f),
            )
            .await
            .unwrap();
        board
            .state
            .tasks
            .complete(&a, root.id, done.clone())
            .await
            .unwrap();
        // Delivering with its PR: the human marks it done.
        board.state.delivery.mark_done(root.id).await.unwrap();
        let root = board.state.store.get_task(root.id).await.unwrap().unwrap();
        assert_eq!(root.status, TaskStatus::Done);
    }
}

/// `/ui/metrics` reads a bounded set of statements whatever the history: with 40 more merges
/// with files and 6 more feature trees with spans, the page makes the same calls by method,
/// still 10.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metrics_calls_do_not_grow_with_history() {
    let (board, _db) = seed().await;
    for path in ["/ui/", "/ui/board", "/ui/needs", "/ui/pulse", "/ui/metrics"] {
        board.ui(path).await;
    }
    let before = board.ui("/ui/metrics").await;
    add_metrics_history(&board, 40, 6).await;
    for path in ["/ui/pulse", "/ui/metrics"] {
        board.ui(path).await;
    }
    let after = board.ui("/ui/metrics").await;
    report(&[
        ("GET /ui/metrics", &before),
        ("GET /ui/metrics (history)", &after),
    ]);
    assert_eq!(after.by_method, before.by_method);
    assert!(
        after.calls <= 10,
        "{} calls: {:?}",
        after.calls,
        after.by_method
    );
}

/// Backlog tasks in project 0: `leaves` plain ones, then (when `shapes`) two with a parked
/// child and one blocked by a parked task. Returns the selectable ids, shapes first.
async fn add_backlog(board: &Board, leaves: usize, shapes: bool) -> Vec<TaskId> {
    let a = board.agents[0].clone();
    let new = |title: String, parent: Option<TaskId>, blocked_by: Vec<TaskId>| NewTask {
        project_id: a.agent.project_id.unwrap(),
        parent_id: parent,
        title,
        body: "body".into(),
        requires_plan: Some(false),
        backlog: true,
        blocked_by,
        ..NewTask::default()
    };
    let create = |task: NewTask| {
        let a = &a;
        async move {
            board
                .state
                .tasks
                .create(Caller::Agent(a), task)
                .await
                .unwrap()
                .id
        }
    };
    let mut ids = Vec::new();
    if shapes {
        for e in 0..2 {
            let epic = create(new(format!("epic {e}"), None, vec![])).await;
            create(new(format!("epic {e} step"), Some(epic), vec![])).await;
            ids.push(epic);
        }
        // Its blocker stays parked and is not selected.
        let blocker = create(new("blocker".into(), None, vec![])).await;
        ids.push(create(new("blocked".into(), None, vec![blocker])).await);
    }
    for n in 0..leaves {
        ids.push(create(new(format!("leaf {n}"), None, vec![])).await);
    }
    ids
}

fn bulk_query(action: &str, ids: &[TaskId]) -> String {
    let mut q = vec![("action".to_string(), action.to_string())];
    q.extend(ids.iter().map(|i| ("id".to_string(), i.to_string())));
    serde_urlencoded::to_string(&q).unwrap()
}

/// The bulk Start review reads its selection's trees a level at a time and their blockers
/// once: 4 and 8 selected backlog tasks (two with a parked child, one blocked by a parked
/// task) cost the same calls, at most 8.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bulk_review_calls_do_not_grow_per_task() {
    let (board, _db) = seed().await;
    let ids = add_backlog(&board, 5, true).await;
    let (cookie, _) = board.session().await;
    let mut costs = Vec::new();
    for n in [4, 8] {
        let path = format!("/ui/backlog/bulk?{}", bulk_query("start", &ids[..n]));
        // Warm the top bar's counts, as an open tab keeps them.
        board.in_session("GET", &path, &cookie, &[], None).await;
        let (cost, html) = board.in_session("GET", &path, &cookie, &[], None).await;
        assert!(html.contains("Starts 2 tasks"), "{html}");
        assert!(
            html.contains("blocked by tasks still in the backlog"),
            "{html}"
        );
        costs.push(cost);
    }
    report(&[
        ("GET /ui/backlog/bulk (4)", &costs[0]),
        ("GET /ui/backlog/bulk (8)", &costs[1]),
    ]);
    assert_eq!(costs[0].by_method, costs[1].by_method);
    assert!(
        costs[1].calls <= 8,
        "{} calls: {:?}",
        costs[1].calls,
        costs[1].by_method
    );
}

/// Bulk Start applies each task in its own guarded change, so its cost is linear: on two
/// fresh boards, starting 8 leaves costs `PER_TASK` calls a task more than starting 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bulk_apply_calls_are_linear() {
    // Per started leaf: `get_task` (Start's existence check), `start_backlog` (the one
    // guarded transaction), and the change notice's `task_projects` (who to tell) and
    // `insert_outbox` (the event).
    const PER_TASK: u64 = 4;
    let mut costs = Vec::new();
    for n in [4usize, 8] {
        let (board, _db) = seed().await;
        let ids = add_backlog(&board, n, false).await;
        let (cookie, csrf) = board.session().await;
        let back = format!("/ui/backlog/bulk?{}", bulk_query("start", &ids));
        board.in_session("GET", &back, &cookie, &[], None).await;
        let form = format!(
            "csrf={csrf}&back=%2Fui%2Fbacklog&{}",
            bulk_query("start", &ids)
        );
        let (cost, html) = board
            .in_session("POST", "/ui/backlog/bulk", &cookie, &[], Some(form))
            .await;
        assert!(html.contains(&format!("{n} started")), "{html}");
        costs.push(cost);
    }
    report(&[
        ("POST /ui/backlog/bulk (4)", &costs[0]),
        ("POST /ui/backlog/bulk (8)", &costs[1]),
    ]);
    let grew = costs[1].calls - costs[0].calls;
    assert_eq!(
        (grew % 4, grew / 4),
        (0, PER_TASK),
        "4 more tasks cost {grew} more calls: {:?} vs {:?}",
        costs[0].by_method,
        costs[1].by_method
    );
}
