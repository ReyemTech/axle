//! `/v1/engine/*` (`service::engine_api` over `RouteAuth::Principal`): every route, its
//! role, the activity cursor, setting a rule's owner (and the refusals), and a manual
//! action that acts once per `Idempotency-Key`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axle::config::ServerConfig;
use axle::delivery::engine::decide::{Action, ActionKind, Decision, RuleContext, RuleId};
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::registry::{ActionHandler, ActionTarget, HandlerOutcome, Rule};
use axle::domain::{WakeAttempt, WakeKind, WakeOutcome, WakeTrigger};
use axle::embed::{AuthError, Authenticator, Grant, Principal, Role, ScopeId, ServerBuilder};
use axle::settings::SettingScope;
use axle::store::sqlite::SqliteStore;
use axle::store::{
    ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, EngineMark, PrKey, Store,
};
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;
use tower::ServiceExt;

const SCOPE: &str = "0190f5a0-0000-7000-8000-000000000001";
const SECRET: &str = "test-secret-0123456789";
const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn scope() -> ScopeId {
    SCOPE.parse().unwrap()
}

/// `Authorization: Bearer <viewer|human|owner>`: that role in `SCOPE`.
struct FakeHost;

#[async_trait]
impl Authenticator for FakeHost {
    async fn authenticate(&self, parts: &Parts) -> Result<Option<Principal>, AuthError> {
        let Some(subject) = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        else {
            return Ok(None);
        };
        let role = match subject {
            "viewer" => Role::Viewer,
            "human" => Role::Human,
            "owner" => Role::Owner,
            _ => return Ok(None),
        };
        Ok(Some(Principal::bearer(
            subject,
            vec![Grant::new(scope(), role)],
        )))
    }
}

/// An embedder's rule (recorded only until set to `engine`).
struct Ping;

impl Rule for Ping {
    fn id(&self) -> &'static str {
        "acme.ping"
    }
    fn label(&self) -> &'static str {
        "Acme ping"
    }
    fn decide(
        &self,
        _: &PrSnapshot,
        _: &[EngineMark],
        _: &RuleContext,
        _: OffsetDateTime,
    ) -> Decision {
        Decision::skip(RuleId("acme.ping"), "never acts")
    }
}

/// Counts its calls; fails when `params.fail` is true.
struct PingHandler(Arc<AtomicUsize>);

#[async_trait]
impl ActionHandler for PingHandler {
    fn kind(&self) -> &str {
        "acme.ping"
    }
    async fn execute(&self, action: &Action, t: &ActionTarget<'_>) -> HandlerOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(t.key.repo_path, "acme/web");
        let ActionKind::Custom { payload, .. } = &action.kind else {
            panic!("a custom kind");
        };
        if payload.get("fail") == Some(&json!(true)) {
            HandlerOutcome::Failed {
                class: "acme_down".into(),
                message: "acme is down".into(),
            }
        } else {
            HandlerOutcome::Done
        }
    }
}

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap()
}

struct App {
    router: axum::Router,
    store: Arc<dyn Store>,
    calls: Arc<AtomicUsize>,
}

async fn app(with_host: bool) -> App {
    app_on(
        SqliteStore::from_pool(crate::common::sqlite_pool().await)
            .await
            .unwrap(),
        with_host,
    )
}

fn app_on(store: SqliteStore, with_host: bool) -> App {
    let store: Arc<dyn Store> = Arc::new(store);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut b = ServerBuilder::new(config(), store.clone())
        .with_scope_id(scope())
        .with_engine_rule(Arc::new(Ping))
        .with_action_handler(Arc::new(PingHandler(calls.clone())));
    if with_host {
        b = b.with_auth(Arc::new(FakeHost));
    }
    App {
        router: b.build().unwrap().router(),
        store,
        calls,
    }
}

async fn call(
    app: &App,
    method: &str,
    path: &str,
    who: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(who) = who {
        req = req.header("authorization", format!("Bearer {who}"));
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(app: &App, path: &str, who: &str) -> (StatusCode, Value) {
    call(app, "GET", path, Some(who), &[], None).await
}

async fn record(store: &Arc<dyn Store>, number: i64, at: OffsetDateTime) {
    let key = PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number,
    };
    store
        .record_engine_action(&EngineActionWrite {
            key: &key,
            head_sha: "aaa",
            rule: "ci_note",
            task_id: None,
            decision: DecisionKind::Skip,
            action_kind: None,
            idempotency_key: None,
            reason: "CI is passing",
            mode: ActionMode::Shadow,
            outcome: ActionOutcome::Skipped,
            error_class: None,
            credential: None,
            detail: &json!({}),
            source: None,
            now: at,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn reads_need_a_principal_and_serve_the_engine_page() {
    let app = app(true).await;
    let (status, _) = call(&app, "GET", "/v1/engine/health", None, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, health) = get(&app, "/v1/engine/health?window=1h", "viewer").await;
    assert_eq!(status, StatusCode::OK, "{health}");
    assert_eq!(health["window"], "1h");
    assert_eq!(health["mode"]["state"], "off", "no GitHub credential");
    assert!(health["queue"]["counts"].is_object(), "{health}");
    let (status, _) = get(&app, "/v1/engine/health?window=2d", "viewer").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, shadow) = get(&app, "/v1/engine/shadow", "viewer").await;
    assert_eq!(status, StatusCode::OK, "{shadow}");
    assert_eq!(shadow["rows"], json!([]));
    assert_eq!(shadow["next_cursor"], Value::Null);

    let (status, rules) = get(&app, "/v1/engine/rules", "viewer").await;
    assert_eq!(status, StatusCode::OK, "{rules}");
    let rules = rules["rules"].as_array().unwrap();
    let rule = |id: &str| rules.iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(rule("ci_note")["owner"], "engine");
    assert_eq!(rule("ci_note")["builtin"], true);
    assert!(
        rule("ci_note")["description"]
            .as_str()
            .unwrap()
            .contains("CI")
    );
    assert_eq!(rule("ci_note")["settings"], json!([]));
    assert!(
        rule("findings_note")["description"]
            .as_str()
            .unwrap()
            .contains("review threads")
    );
    assert_eq!(rule("findings_note")["settings"], json!([]));
    assert_eq!(rule("stage_merged")["settings"], json!([]));
    assert_eq!(
        rule("stage_merged")["configuration"],
        "Project delivery stages"
    );
    for builtin in rules.iter().filter(|r| r["builtin"] == true) {
        assert_ne!(
            builtin["description"], "An embedder supplied rule.",
            "{} needs built-in metadata",
            builtin["id"]
        );
        assert!(builtin["settings"].is_array(), "{}", builtin["id"]);
        assert!(builtin["configuration"].is_string(), "{}", builtin["id"]);
    }
    assert_eq!(rule("acme.ping")["owner"], "shadow");
    assert_eq!(
        rule("acme.ping")["description"],
        "An embedder supplied rule."
    );
    assert_eq!(rule("acme.ping")["settings"], json!([]));
    let (status, _) = get(&app, "/v1/engine/rules?project=nope", "viewer").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn activity_pages_with_a_cursor_and_filters() {
    let app = app(true).await;
    for n in 1..=3 {
        record(&app.store, n, T0 + time::Duration::minutes(n)).await;
    }
    let (status, first) = get(&app, "/v1/engine/activity?limit=2", "viewer").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let numbers = |page: &Value| -> Vec<i64> {
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["pr"]["number"].as_i64().unwrap())
            .collect()
    };
    assert_eq!(numbers(&first), [3, 2]);
    let cursor = first["next_cursor"].as_str().unwrap().to_string();
    let (_, second) = get(
        &app,
        &format!("/v1/engine/activity?limit=2&cursor={cursor}"),
        "viewer",
    )
    .await;
    assert_eq!(numbers(&second), [1]);
    assert_eq!(second["next_cursor"], Value::Null);

    let (_, one) = get(&app, "/v1/engine/activity?repo=ACME/web&pr=%232", "viewer").await;
    assert_eq!(numbers(&one), [2]);
    for bad in [
        "outcome=nope",
        "rule=nope",
        "pr=x",
        "cursor=nope",
        "task=nope",
    ] {
        let (status, body) = get(&app, &format!("/v1/engine/activity?{bad}"), "viewer").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
}

#[tokio::test]
async fn wake_explain_is_viewer_read_only_and_requires_a_target() {
    let app = app(true).await;
    let (status, body) = get(&app, "/v1/engine/wake/explain", "viewer").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let project = axle::service::identity::IdentityService::resolve(
        &*app.store,
        &axle::clock::TestClock::new(T0),
        axle::service::identity::IdentityInput {
            project_key: Some("github.com/acme/wake-explain".into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: axle::domain::SessionId::new(),
            token: {
                let id = axle::domain::TokenId::new();
                app.store.insert_token(id, "t", "t-hash", T0).await.unwrap();
                id
            },
        },
    )
    .await
    .unwrap()
    .project
    .unwrap()
    .id;
    let task = axle::domain::Task {
        id: axle::domain::TaskId::new(),
        project_id: project,
        parent_id: None,
        title: "Wake explain fixture".into(),
        expected_prs: None,
        body: String::new(),
        status: axle::domain::TaskStatus::Open,
        owner_session_id: None,
        owner_agent_id: None,
        lease_expires_at: None,
        lease_epoch: 0,
        lease_ttl: None,
        eligibility: axle::domain::Eligibility::default(),
        created_by: axle::domain::Actor::Human,
        created_at: T0,
        updated_at: T0,
        done_at: None,
        acked_at: None,
        version: 0,
        requires_plan: false,
        plan_state: axle::domain::PlanState::None,
        block: None,
        delivery_stage: None,
        sanctioned: true,
        request_depth: 0,
        origin_task_id: None,
        request_chain: Vec::new(),
        request_dedupe_key: None,
        priority: axle::domain::Priority::Normal,
        size: axle::store::TaskSize::default(),
        requirements: axle::store::TaskRequirements::default(),
        rank: None,
        plan_only: false,
        docs: Vec::new(),
    };
    let event = axle::domain::TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task.id,
        at: T0,
        actor: task.created_by,
        kind: axle::domain::TaskEventKind::Created,
        note: None,
        payload: None,
    };
    let first = axle::domain::Message {
        id: axle::domain::MessageId::new(),
        project_id: Some(project),
        from: task.created_by,
        to: axle::domain::Address::Task(task.id),
        subject: Some(task.title.clone()),
        body: String::new(),
        importance: axle::domain::Importance::Normal,
        task_id: Some(task.id),
        reply_to: None,
        created_at: T0,
        kind: axle::domain::MessageKind::Message,
        options: Vec::new(),
    };
    app.store
        .insert_task(&task, &[], None, None, &event, &first, &[])
        .await
        .unwrap();
    app.store
        .insert_wake_attempt(&WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger: WakeTrigger::Queue,
            task_id: Some(task.id),
            session_id: None,
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Skipped,
            detail: Some("subscription_limit".into()),
            pr_url: None,
            at: T0,
        })
        .await
        .unwrap();
    let (status, body) = get(
        &app,
        &format!("/v1/engine/wake/explain?task={}", task.id),
        "viewer",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rows"][0]["reason"], "subscription_limit");
    let (status, _) = get(
        &app,
        &format!("/v1/engine/wake/explain?task={}", task.id),
        "human",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn owners_set_rules_and_built_ins_are_refused() {
    let app = app(true).await;
    let put = |who: &'static str, rule: &'static str, body: Value| {
        let app = &app;
        async move {
            call(
                app,
                "PUT",
                &format!("/v1/engine/rules/{rule}"),
                Some(who),
                &[],
                Some(body),
            )
            .await
        }
    };
    for who in ["viewer", "human"] {
        let (status, body) = put(who, "acme.ping", json!({"owner": "engine"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{who}");
        assert_eq!(body["error"], "role_required");
    }
    let (status, body) = put("owner", "acme.ping", json!({"owner": "engine"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    let (_, again) = put("owner", "acme.ping", json!({"owner": "engine"})).await;
    assert_eq!(again["changed"], false);
    let (_, rules) = get(&app, "/v1/engine/rules", "viewer").await;
    let ping = rules["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "acme.ping")
        .unwrap()
        .clone();
    assert_eq!(ping["owner"], "engine");
    // Written to the owner's defaults, through the settings (so recorded in their history).
    let stored = app.store.list_settings(SettingScope::User).await.unwrap();
    let row = stored
        .iter()
        .find(|r| r.key == "delivery.engine_rules")
        .unwrap();
    assert_eq!(row.value, json!({"acme.ping": "engine"}));

    let (status, body) = put("owner", "ci_note", json!({"owner": "shadow"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "builtin_rule");
    let (status, body) = put("owner", "acme.gone", json!({"owner": "engine"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "unknown_rule");
    let (status, _) = put("owner", "acme.ping", json!({"owner": "poller"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = put(
        "owner",
        "acme.ping",
        json!({"owner": "engine", "project": "github.com/acme/nope"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "unknown_project");
}

#[tokio::test]
async fn a_manual_action_acts_once_per_idempotency_key() {
    let app = app(true).await;
    let body = json!({
        "kind": "acme.ping", "repo": "acme/web", "pr": 7, "head_sha": "aaa",
        "params": {"say": "hi", "n": 1},
    });
    let post = |who: &'static str, key: Option<&'static str>, body: Value| {
        let app = &app;
        async move {
            let headers: Vec<(&str, &str)> =
                key.map(|k| ("idempotency-key", k)).into_iter().collect();
            call(
                app,
                "POST",
                "/v1/engine/actions",
                Some(who),
                &headers,
                Some(body),
            )
            .await
        }
    };
    let (status, _) = post("viewer", Some("k1"), body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer cannot act");
    let (status, refused) = post("human", None, body.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["error"], "idempotency_key_required");

    let (status, first) = post("human", Some("k1"), body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["outcome"], "done");
    assert_eq!(first["replayed"], false);
    assert_eq!(app.calls.load(Ordering::SeqCst), 1);

    // The same body again (members reordered): the first result, not a second call.
    let same = json!({
        "params": {"n": 1, "say": "hi"},
        "head_sha": "aaa", "pr": 7, "repo": "acme/web", "kind": "acme.ping",
    });
    let (status, again) = post("human", Some("k1"), same).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["replayed"], true);
    assert_eq!(again["action_id"], first["action_id"]);
    assert_eq!(app.calls.load(Ordering::SeqCst), 1);

    // Another body under the same key.
    let mut other = body.clone();
    other["params"]["say"] = json!("bye");
    let (status, reused) = post("human", Some("k1"), other).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reused["error"], "idempotency_key_reused");
    assert_eq!(app.calls.load(Ordering::SeqCst), 1);

    // Recorded in the decision log with the caller's subject.
    let (_, log) = get(&app, "/v1/engine/activity?rule=manual", "viewer").await;
    let rows = log["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{log}");
    assert_eq!(rows[0]["idempotency_key"], "manual:k1");
    assert_eq!(rows[0]["mode"], "live");
    assert_eq!(rows[0]["detail"]["subject"], "human");
    assert_eq!(rows[0]["source"]["origin"], "manual");

    // A failure is the first result too: never retried under the same key.
    let mut failing = body.clone();
    failing["params"] = json!({"fail": true});
    let (_, failed) = post("human", Some("k2"), failing.clone()).await;
    assert_eq!(failed["outcome"], "failed");
    assert_eq!(failed["error_class"], "acme_down");
    let (_, replay) = post("human", Some("k2"), failing).await;
    assert_eq!(replay["outcome"], "failed");
    assert_eq!(replay["replayed"], true);
    assert_eq!(app.calls.load(Ordering::SeqCst), 2);

    let mut builtin = body.clone();
    builtin["kind"] = json!("note_ci_failing");
    let (status, b) = post("human", Some("k3"), builtin).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(b["error"], "builtin_kind");
    let mut unknown = body.clone();
    unknown["kind"] = json!("acme.nope");
    let (status, u) = post("human", Some("k3"), unknown).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(u["error"], "unknown_kind");
}

/// A failed manual action that v0.3.5's queue migration gave six attempts (it missed the
/// `manual@<digest>` rule): once the fix migration has run, the same request replays the
/// failure instead of running the handler again.
#[tokio::test]
async fn repeat_manual_post_replays() {
    let file = crate::common::sqlite_file();
    let url = format!("sqlite://{}", file.path().display());
    let app = app_on(SqliteStore::connect(&url).await.unwrap(), true);
    let body = json!({
        "kind": "acme.ping", "repo": "acme/web", "pr": 7, "head_sha": "aaa",
        "params": {"fail": true},
    });
    let post = || {
        call(
            &app,
            "POST",
            "/v1/engine/actions",
            Some("human"),
            &[("idempotency-key", "k1")],
            Some(body.clone()),
        )
    };
    let (_, first) = post().await;
    assert_eq!(first["outcome"], "failed", "{first}");
    assert_eq!(app.calls.load(Ordering::SeqCst), 1);

    let raw = sqlx::SqlitePool::connect(&url).await.unwrap();
    let n = sqlx::query(
        "UPDATE effects_queue SET state = 'pending', max_attempts = 6,
             next_attempt_at = created_at
         WHERE kind = 'engine_send' AND effect_key = 'manual:k1'",
    )
    .execute(&raw)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "the queue row as v0.3.5 left it");
    let fix = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/migrations/sqlite/202612310539_manual_send_max_attempts.sql"
    ))
    .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(fix))
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;

    let (status, again) = post().await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["replayed"], true);
    assert_eq!(again["outcome"], "failed");
    assert_eq!(app.calls.load(Ordering::SeqCst), 1, "the handler ran once");
}

#[tokio::test]
async fn checklist_item_action_is_performed_over_http() {
    let app = app(true).await;
    crate::common::checklist_pr(
        &app.store,
        7,
        json!([{"id": "qa", "text": "QA signed off", "check": "extension:acme.qa"}]),
    )
    .await;
    let body = json!({
        "kind": "axle.pr_checklist_item", "repo": "acme/web", "pr": 7, "head_sha": "aaa",
        "params": {"item": "qa", "extension": "acme.qa"},
    });
    let post = |who: &'static str| {
        let (app, body) = (&app, body.clone());
        async move {
            call(
                app,
                "POST",
                "/v1/engine/actions",
                Some(who),
                &[("idempotency-key", "tick-1")],
                Some(body),
            )
            .await
        }
    };
    let (status, _) = post("viewer").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer cannot tick");
    let (status, first) = post("human").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["outcome"], "done");
    assert_eq!(first["replayed"], false);
    let (status, again) = post("human").await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["replayed"], true);
    assert_eq!(again["action_id"], first["action_id"]);

    let key = PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 7,
    };
    let marks = app.store.engine_marks(&key).await.unwrap();
    let mark = marks
        .iter()
        .find(|m| m.rule == "pr_checklist_item:qa")
        .expect("the item's mark");
    assert_eq!(mark.head_sha, "aaa");
    assert_eq!(mark.detail, json!({"extension": "acme.qa", "ticked": true}));
}

#[tokio::test]
async fn the_default_sign_in_reads_with_nothing_and_writes_with_the_admin_secret() {
    let app = app(false).await;
    let (status, _) = call(&app, "GET", "/v1/engine/rules", None, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/engine/rules/acme.ping",
        None,
        &[("x-axl-admin-secret", SECRET)],
        Some(json!({"owner": "engine"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
}

#[tokio::test]
async fn a_projects_first_rule_owner_keeps_the_defaults_other_rules() {
    let app = app(true).await;
    // The defaults set another embedder rule to engine.
    app.store
        .put_setting(
            SettingScope::User,
            "delivery.engine_rules",
            Some(&json!({"acme.other": "engine"})),
            "human",
            T0,
        )
        .await
        .unwrap();
    let project = axle::service::identity::IdentityService::resolve(
        &*app.store,
        &axle::clock::TestClock::new(T0),
        axle::service::identity::IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: axle::domain::SessionId::new(),
            token: {
                let id = axle::domain::TokenId::new();
                app.store.insert_token(id, "t", "t-hash", T0).await.unwrap();
                id
            },
        },
    )
    .await
    .unwrap()
    .project
    .unwrap()
    .id;
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/engine/rules/acme.ping",
        Some("owner"),
        &[],
        Some(json!({"owner": "engine", "project": "github.com/acme/web"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let own = app
        .store
        .list_settings(SettingScope::Project(project))
        .await
        .unwrap();
    assert_eq!(
        own.iter()
            .find(|r| r.key == "delivery.engine_rules")
            .unwrap()
            .value,
        json!({"acme.other": "engine", "acme.ping": "engine"})
    );
}
