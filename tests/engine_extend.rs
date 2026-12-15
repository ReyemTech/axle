//! An embedder extends the delivery engine through the public API only: it registers its
//! own rule and action handler on `AppState`, the rule pass records the rule's decisions in
//! `engine_actions`, the Activity tab lists them under the rule's label, and a duplicate rule
//! id is refused. The same registrations through `embed::ServerBuilder` reach the Engine
//! page, and `build()` runs the registry's checks.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use async_trait::async_trait;
use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::engine::decide::{Action, ActionKind, Decision, RuleContext, RuleId};
use axle::delivery::engine::extend::ObserverExtensions;
use axle::delivery::engine::forge::{Capabilities, KnownHead, KnownHeads, RepoObservation};
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::model::{ForgeKind, ForgeRepo};
use axle::delivery::engine::observe::Observer;
use axle::delivery::engine::queue::enqueue_nudge;
use axle::delivery::engine::registry::{
    ActionHandler, ActionHandlers, ActionTarget, HandlerOutcome, RegistryError, Rule, RuleRegistry,
};
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::delivery::engine::{ExtensionError, Forge, ObserveError, ObserverExtension};
use axle::delivery::links::RepoRef;
use axle::domain::{DeliveryStage, SessionId};
use axle::http::{AppState, router};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::sqlite::SqliteStore;
use axle::store::{
    ActionOutcome, EngineActionFilter, EngineMark, ShadowDiffFilter, ShadowVerdict, SnapshotWrite,
    Store,
};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use time::OffsetDateTime;
use time::macros::datetime;
use tower::ServiceExt;

const SECRET: &str = "test-secret-0123456789";
const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

/// Pings every open PR with the embedder's own action kind.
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
        s: &PrSnapshot,
        _: &[EngineMark],
        ctx: &RuleContext,
        _: OffsetDateTime,
    ) -> Decision {
        let greeting = ctx
            .extensions
            .get("greeting")
            .and_then(|v| v.as_str())
            .unwrap_or("hello");
        Decision::Act(Action {
            rule: RuleId("acme.ping"),
            kind: ActionKind::Custom {
                kind: "acme.ping".into(),
                payload: serde_json::json!({ "say": greeting }),
            },
            idempotency_key: format!("acme.ping:{}@{}", s.change.number, s.change.head_sha),
            reason: format!("{greeting} from acme to PR #{}", s.change.number),
        })
    }
}

struct PingHandler;

#[async_trait]
impl ActionHandler for PingHandler {
    fn kind(&self) -> &str {
        "acme.ping"
    }
    async fn execute(&self, _: &Action, _: &ActionTarget<'_>) -> HandlerOutcome {
        HandlerOutcome::Done
    }
}

async fn state(rules: RuleRegistry, handlers: ActionHandlers) -> (AppState, Arc<TestClock>) {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    let store: Arc<dyn Store> = Arc::new(SqliteStore::from_pool(pool).await.unwrap());
    let clock = Arc::new(TestClock::new(T0));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock.clone(), config)
        .with_engine_rules(rules)
        .with_action_handlers(handlers);
    (state, clock)
}

/// A claimed task in `acme/web` (stages on) with PR #9 linked.
async fn link_task(store: &Arc<dyn Store>, clock: &Arc<TestClock>) {
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        time::Duration::minutes(15),
        time::Duration::hours(2),
        time::Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &**store,
        &**clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let p = owner.project.clone().unwrap();
    delivery
        .set_stages(&p, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: "t".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, t.id).await.unwrap();
    delivery
        .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/9")
        .await
        .unwrap();
}

/// Open PR #9 of `acme/web`.
fn pr9() -> PrSnapshot {
    serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat", "target_branch": "main", "default_branch": "main",
            "head_sha": "aaaaaaaa1", "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "complete": true, "items": []},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap()
}

/// A claimed task in `acme/web` with PR #9 linked and an open snapshot of it.
async fn linked_open_pr(store: &Arc<dyn Store>, clock: &Arc<TestClock>) {
    link_task(store, clock).await;
    let s = pr9();
    let k = s.key();
    let json = s.to_json();
    store
        .upsert_pr_snapshot(&SnapshotWrite {
            key: &k,
            head_sha: &s.change.head_sha,
            base_sha: &s.change.base_sha,
            state: s.change.state.as_str(),
            draft: false,
            ci: "passing",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &json,
            credential: &s.observed_with,
            taken_at: s.taken_at,
        })
        .await
        .unwrap();
}

/// The rule pass the shadow engine builds from `state`.
fn pass(state: &AppState) -> RulePass {
    let log: LogSink = Arc::new(|_| {});
    RulePass::new(
        state.store.clone(),
        state.clock.clone(),
        "github.com".into(),
        None,
        Arc::new(Codex),
        log,
    )
    .with_rules(state.engine_rules.clone())
    .with_handlers(state.action_handlers.clone())
    .with_extensions(Arc::new(
        [("greeting".to_string(), serde_json::json!("hi"))].into(),
    ))
}

async fn ping_rows(store: &Arc<dyn Store>) -> Vec<axle::store::EngineAction> {
    store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("acme.ping".into()),
            ..EngineActionFilter::default()
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn custom_rule_and_handler_through_public_api() {
    let rules = RuleRegistry::builtin().with(Arc::new(Ping)).unwrap();
    let handlers = ActionHandlers::new().with(Arc::new(PingHandler)).unwrap();
    let (state, clock) = state(rules, handlers).await;
    linked_open_pr(&state.store, &clock).await;

    let report = pass(&state).run().await;
    // The fixture ends at Merged, so Released and Deployed are inapplicable.
    assert_eq!(report.decisions, RuleRegistry::builtin().len() - 2 + 1);
    let rows = ping_rows(&state.store).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].action_kind.as_deref(), Some("acme.ping"));
    assert_eq!(rows[0].outcome, ActionOutcome::Pending);
    assert_eq!(rows[0].reason, "hi from acme to PR #9");
    assert_eq!(rows[0].detail, serde_json::json!({ "say": "hi" }));
    // The old poller has no such rule: engine-only at once, saying so.
    let diffs = state
        .store
        .list_shadow_diffs(&ShadowDiffFilter {
            rule: Some("acme.ping".into()),
            ..ShadowDiffFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].verdict, ShadowVerdict::EngineOnly);
    assert_eq!(diffs[0].old_reason, "no legacy rule");

    // The Activity tab lists it under the rule's label, and filters by its id.
    let app = router(state.clone());
    let login = app
        .clone()
        .oneshot(
            Request::post("/ui/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("secret={SECRET}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let res = app
        .oneshot(
            Request::get("/ui/engine/activity?rule=acme.ping")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body =
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(body.contains("Acme ping"), "{body}");
    assert!(body.contains("hi from acme to PR #9"), "{body}");
    assert!(body.contains("Action: acme.ping"), "{body}");
}

#[tokio::test]
async fn custom_action_without_handler_is_skipped() {
    let rules = RuleRegistry::builtin().with(Arc::new(Ping)).unwrap();
    let (state, clock) = state(rules, ActionHandlers::new()).await;
    linked_open_pr(&state.store, &clock).await;
    pass(&state).run().await;
    let rows = ping_rows(&state.store).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, ActionOutcome::Skipped);
    assert_eq!(rows[0].reason, "no handler for action kind `acme.ping`");
}

#[test]
fn duplicate_rule_id_is_refused() {
    let rules = RuleRegistry::builtin().with(Arc::new(Ping)).unwrap();
    assert_eq!(
        rules.with(Arc::new(Ping)).err(),
        Some(RegistryError::DuplicateRule("acme.ping".into()))
    );
}

// ---------------------------------------------------------------- observer extensions

/// A forge whose only repository has PR #9 open.
struct OnePr;

#[async_trait]
impl Forge for OnePr {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Github
    }
    fn host(&self) -> &str {
        "github.com"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            batch_observe: true,
            required_checks: true,
            review_threads: true,
            exact_merge_method: false,
        }
    }
    async fn observe_repo(
        &self,
        _: &ForgeRepo,
        _: &KnownHeads,
    ) -> Result<RepoObservation, ObserveError> {
        Ok(RepoObservation {
            snapshots: vec![pr9()],
            truncated: false,
            stopped: None,
        })
    }
    async fn observe_one(
        &self,
        _: &ForgeRepo,
        _: i64,
        _: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError> {
        Ok(Some(pr9()))
    }
}

/// Attaches the account's plan.
struct PlanFact;

#[async_trait]
impl ObserverExtension for PlanFact {
    fn key(&self) -> &'static str {
        "acme.plan"
    }
    async fn extend(
        &self,
        repo: &RepoRef,
        s: &PrSnapshot,
    ) -> Result<serde_json::Value, ExtensionError> {
        assert_eq!(repo.to_string(), "acme/web");
        assert_eq!(s.change.number, 9);
        Ok(serde_json::json!({ "plan": "pro" }))
    }
}

struct Broken;

#[async_trait]
impl ObserverExtension for Broken {
    fn key(&self) -> &'static str {
        "acme.broken"
    }
    async fn extend(
        &self,
        _: &RepoRef,
        _: &PrSnapshot,
    ) -> Result<serde_json::Value, ExtensionError> {
        Err(ExtensionError::new("unavailable", "billing is down"))
    }
}

struct Slow;

#[async_trait]
impl ObserverExtension for Slow {
    fn key(&self) -> &'static str {
        "acme.slow"
    }
    async fn extend(
        &self,
        _: &RepoRef,
        _: &PrSnapshot,
    ) -> Result<serde_json::Value, ExtensionError> {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        Ok(serde_json::json!(true))
    }
}

#[derive(serde::Deserialize)]
struct Plan {
    plan: String,
}

/// Acts only on a PR whose account is on the pro plan.
struct ProOnly;

impl Rule for ProOnly {
    fn id(&self) -> &'static str {
        "acme.pro_only"
    }
    fn label(&self) -> &'static str {
        "Pro only"
    }
    fn decide(
        &self,
        s: &PrSnapshot,
        _: &[EngineMark],
        _: &RuleContext,
        _: OffsetDateTime,
    ) -> Decision {
        match s.extra::<Plan>("acme.plan") {
            Some(p) if p.plan == "pro" => Decision::Act(Action {
                rule: RuleId("acme.pro_only"),
                kind: ActionKind::Custom {
                    kind: "acme.ping".into(),
                    payload: serde_json::json!({}),
                },
                idempotency_key: format!("acme.pro_only:{}", s.change.head_sha),
                reason: "the account is on pro".into(),
            }),
            _ => Decision::skip(RuleId("acme.pro_only"), "no plan fact"),
        }
    }
}

async fn observe(state: &AppState, extensions: ObserverExtensions) -> (usize, usize) {
    let log: LogSink = Arc::new(|_| {});
    let obs = Observer::new(
        state.store.clone(),
        state.clock.clone(),
        Arc::new(OnePr),
        log,
    )
    .with_extensions(extensions)
    .with_extension_timeout(std::time::Duration::from_millis(100));
    let repo = ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: "acme/web".into(),
    };
    enqueue_nudge(&*state.store, &repo, axle::store::WorkOrigin::Manual, T0)
        .await
        .unwrap();
    obs.drain(2, time::Duration::minutes(10)).await
}

async fn stored(state: &AppState) -> PrSnapshot {
    let k = pr9().key();
    PrSnapshot::from_stored(&state.store.pr_snapshot(&k).await.unwrap().unwrap()).unwrap()
}

#[tokio::test]
async fn extension_fact_reaches_a_pure_rule() {
    let rules = RuleRegistry::builtin().with(Arc::new(ProOnly)).unwrap();
    let handlers = ActionHandlers::new().with(Arc::new(PingHandler)).unwrap();
    let (state, clock) = state(rules, handlers).await;
    let state = state.with_observer_extensions(vec![Arc::new(PlanFact)]);
    link_task(&state.store, &clock).await;
    assert_eq!(
        observe(&state, state.observer_extensions.clone()).await,
        (1, 0)
    );
    let s = stored(&state).await;
    assert_eq!(s.extra["acme.plan"], serde_json::json!({ "plan": "pro" }));
    pass(&state).run().await;
    let rows = state
        .store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("acme.pro_only".into()),
            ..EngineActionFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason, "the account is on pro");
}

#[tokio::test]
async fn failing_extensions_leave_keys_absent_and_observe_succeeds() {
    let rules = RuleRegistry::builtin().with(Arc::new(ProOnly)).unwrap();
    let (state, clock) = state(rules, ActionHandlers::new()).await;
    link_task(&state.store, &clock).await;
    let started = std::time::Instant::now();
    let got = observe(
        &state,
        vec![Arc::new(Broken), Arc::new(Slow), Arc::new(PlanFact)],
    )
    .await;
    assert_eq!(got, (1, 0), "the observe finished");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "the slow call was cut off"
    );
    let s = stored(&state).await;
    assert!(!s.extra.contains_key("acme.broken"));
    assert!(!s.extra.contains_key("acme.slow"));
    assert_eq!(s.extra_errors["acme.broken"], "unavailable");
    assert_eq!(s.extra_errors["acme.slow"], "timeout");
    assert!(
        s.extra.contains_key("acme.plan"),
        "the healthy one still wrote"
    );
    // Without the fact the rule skips.
    let (state, clock) = self::state(
        RuleRegistry::builtin().with(Arc::new(ProOnly)).unwrap(),
        ActionHandlers::new(),
    )
    .await;
    link_task(&state.store, &clock).await;
    observe(&state, vec![Arc::new(Broken)]).await;
    pass(&state).run().await;
    let rows = state
        .store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("acme.pro_only".into()),
            ..EngineActionFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(rows[0].reason, "no plan fact");
}

#[test]
fn old_snapshot_without_extra_decodes() {
    let mut json = pr9().to_json();
    let obj = json.as_object_mut().unwrap();
    obj.remove("extra");
    obj.remove("extra_errors");
    obj.remove("delivery");
    let s: PrSnapshot = serde_json::from_value(json).unwrap();
    assert!(s.extra.is_empty() && s.extra_errors.is_empty() && s.delivery.is_none());
    assert_eq!(s.extra::<Plan>("acme.plan").map(|p| p.plan), None);
}

// ---------------------------------------------------------------- through the builder

use axle::embed::{BuildError, ServerBuilder};

fn builder_config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap()
}

async fn builder() -> ServerBuilder {
    let store: Arc<dyn Store> = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    ServerBuilder::new(builder_config(), store)
}

/// Signs in to `app`'s UI and GETs `path`: the status and body.
async fn ui_get(app: &axum::Router, path: &str) -> (StatusCode, String) {
    let login = app
        .clone()
        .oneshot(
            Request::post("/ui/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("secret={SECRET}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let res = app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let body =
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    (status, body)
}

/// The Rule owners row of `rule` on the Health tab.
fn owner_row(body: &str, rule: &str) -> String {
    let doc = scraper::Html::parse_document(body);
    let sel = scraper::Selector::parse(&format!("tr[data-rule=\"{rule}\"]")).unwrap();
    doc.select(&sel)
        .next()
        .unwrap_or_else(|| panic!("no owner row for {rule}: {body}"))
        .text()
        .collect::<Vec<_>>()
        .join(" ")
}

#[tokio::test]
async fn builder_rule_shows_on_the_engine_page_as_shadow_until_set_to_engine() {
    let server = builder()
        .await
        .with_engine_rule(Arc::new(Ping))
        .with_action_handler(Arc::new(PingHandler))
        .with_observer_extension(Arc::new(PlanFact))
        .build()
        .unwrap();
    let app = server.router();
    let (status, body) = ui_get(&app, "/ui/engine/health").await;
    assert_eq!(status, StatusCode::OK);
    let row = owner_row(&body, "acme.ping");
    assert!(row.contains("Acme ping"), "{row}");
    assert!(row.contains("Engine records only"), "{row}");
    assert!(row.contains("not set (the default)"), "{row}");
    // The built-in rules are still there, and still act.
    assert!(owner_row(&body, "ci_note").contains("Engine acts"));
    // The Activity tab filters by it (an unknown rule is a 400).
    assert_eq!(
        ui_get(&app, "/ui/engine/activity?rule=acme.ping").await.0,
        StatusCode::OK
    );
    assert_eq!(
        ui_get(&app, "/ui/engine/activity?rule=acme.nope").await.0,
        StatusCode::BAD_REQUEST
    );

    // The owner sets it to `engine` in the defaults.
    let ctx = server.context();
    let store = ctx.scopes()[0].store().clone();
    axle::service::settings::set(
        &*store,
        T0,
        axle::settings::SettingScope::User,
        "delivery.engine_rules",
        &serde_json::json!({ "acme.ping": "engine" }),
    )
    .await
    .unwrap();
    let (_, body) = ui_get(&app, "/ui/engine/health").await;
    let row = owner_row(&body, "acme.ping");
    assert!(row.contains("Engine acts"), "{row}");
}

#[tokio::test]
async fn builder_runs_the_registry_checks() {
    struct Builtin;
    #[async_trait]
    impl ActionHandler for Builtin {
        fn kind(&self) -> &str {
            "note_ci_failing"
        }
        async fn execute(&self, _: &Action, _: &ActionTarget<'_>) -> HandlerOutcome {
            HandlerOutcome::Done
        }
    }
    struct Shadowing;
    impl Rule for Shadowing {
        fn id(&self) -> &'static str {
            "ci_note"
        }
        fn label(&self) -> &'static str {
            "Mine"
        }
        fn decide(
            &self,
            _: &PrSnapshot,
            _: &[EngineMark],
            _: &RuleContext,
            _: OffsetDateTime,
        ) -> Decision {
            Decision::skip(RuleId("ci_note"), "never")
        }
    }
    struct Shouting;
    impl Rule for Shouting {
        fn id(&self) -> &'static str {
            "Acme.Ping"
        }
        fn label(&self) -> &'static str {
            "Shouting"
        }
        fn decide(
            &self,
            _: &PrSnapshot,
            _: &[EngineMark],
            _: &RuleContext,
            _: OffsetDateTime,
        ) -> Decision {
            Decision::skip(RuleId("Acme.Ping"), "never")
        }
    }
    let cases: Vec<(ServerBuilder, BuildError)> = vec![
        (
            builder().await.with_engine_rule(Arc::new(Shouting)),
            BuildError::InvalidName {
                kind: "engine rule",
                name: "Acme.Ping".into(),
            },
        ),
        (
            builder()
                .await
                .with_engine_rule(Arc::new(Ping))
                .with_engine_rule(Arc::new(Ping)),
            BuildError::Registry(RegistryError::DuplicateRule("acme.ping".into())),
        ),
        (
            builder().await.with_engine_rule(Arc::new(Shadowing)),
            BuildError::Registry(RegistryError::DuplicateRule("ci_note".into())),
        ),
        (
            builder()
                .await
                .with_action_handler(Arc::new(PingHandler))
                .with_action_handler(Arc::new(PingHandler)),
            BuildError::Registry(RegistryError::DuplicateHandler("acme.ping".into())),
        ),
        (
            builder().await.with_action_handler(Arc::new(Builtin)),
            BuildError::Registry(RegistryError::BuiltinKind("note_ci_failing".into())),
        ),
        (
            builder()
                .await
                .with_observer_extension(Arc::new(PlanFact))
                .with_observer_extension(Arc::new(PlanFact)),
            BuildError::DuplicateName {
                kind: "observer extension",
                name: "acme.plan".into(),
            },
        ),
    ];
    for (builder, want) in cases {
        assert_eq!(builder.build().err(), Some(want));
    }
}
