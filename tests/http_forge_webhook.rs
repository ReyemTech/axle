//! `POST /v1/forge/{forge}/webhook` and `GET /v1/forge/{forge}/install/callback`, end to end
//! through the router, with the GitHub stub standing in for the App API.

use crate::common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::engine::github::github_host;
use axle::delivery::engine::github::webhook::sign;
use axle::delivery::engine::model::{ForgeKind, ForgeRepo};
use axle::delivery::github::resolver::Binding;
use axle::delivery::seal::SecretKey;
use axle::domain::{DeliveryStage, Project, ScopeId, SessionId};
use axle::events::Event;
use axle::http::forge::ForgeScopes;
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::store::{
    AccountBinding, AccountStatus, ForgeAccountWrite, REPO_WORK, RepoSelection, Store,
    WebhookHealthRow, webhook_day,
};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::app_key::test_pem;
use common::github_stub::{GithubStub, StubResponse};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::macros::datetime;
use tower::ServiceExt;

const T0: time::OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const SECRET: &str = "whsec_test";
const SECRET_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const URL: &str = "/v1/forge/github/webhook";

struct App {
    state: AppState,
    /// The store under `state`, counting calls (`record_webhook`, `add_webhook_health`).
    counted: Arc<common::pausing_store::PausingStore>,
    clock: Arc<TestClock>,
    store: Arc<dyn Store>,
    stub: GithubStub,
    project: Project,
    host: String,
    _db: common::TempDb,
}

async fn app_on(stub: GithubStub, env: &[(&str, &str)], repo: &str) -> App {
    let (inner, db) = common::sqlite_store().await;
    let counted = common::pausing_store::PausingStore::new(inner);
    let store: Arc<dyn Store> = counted.clone();
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_PUBLIC_URL" => Some("https://axle.example.com".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        other => env.iter().find(|(n, _)| n == other).map(|(_, v)| v.clone()),
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let (tok, _) = state.auth.create("test").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some(format!("github.com/{repo}")),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: tok,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    state
        .delivery
        .set_stages(&project, vec![DeliveryStage::InPr])
        .await
        .unwrap();
    let host = github_host(&url);
    App {
        state,
        counted,
        clock,
        store,
        stub,
        project,
        host,
        _db: db,
    }
}

/// The full App setup: env App and webhook secret, `AXL_SECRET_KEY`, the engine listening.
fn app_env() -> Vec<(&'static str, String)> {
    vec![
        ("AXL_GITHUB_APP_ID", "123".into()),
        ("AXL_GITHUB_APP_PRIVATE_KEY", test_pem()),
        ("AXL_GITHUB_WEBHOOK_SECRET", SECRET.into()),
        ("AXL_SECRET_KEY", SECRET_KEY.into()),
        ("AXL_GITHUB_APP_CLIENT_ID", "Iv1.client".into()),
        ("AXL_GITHUB_APP_CLIENT_SECRET", "client-secret".into()),
    ]
}

/// GitHub's OAuth side: `good-code` buys the user token `ghu_user`, whose installations are
/// 55 and 77 (over two pages); any other code is refused the way GitHub refuses it.
fn oauth(stub: &GithubStub) {
    stub.on(
        "POST",
        "/login/oauth/access_token",
        vec![StubResponse::ok(
            json!({ "error": "bad_verification_code" }),
        )],
    );
    stub.on_body(
        "POST",
        "/login/oauth/access_token",
        "good-code",
        vec![StubResponse::ok(
            json!({ "access_token": "ghu_user", "token_type": "bearer" }),
        )],
    );
    stub.on_as(
        "GET",
        "/user/installations?per_page=100&page=1",
        "Bearer ghu_user",
        vec![
            StubResponse::ok(json!({ "total_count": 2, "installations": [{ "id": 55 }] })).header(
                "link",
                "<https://api.github.com/user/installations?per_page=100&page=2>; rel=\"next\"",
            ),
        ],
    );
    stub.on_as(
        "GET",
        "/user/installations?per_page=100&page=2",
        "Bearer ghu_user",
        vec![StubResponse::ok(
            json!({ "total_count": 2, "installations": [{ "id": 77 }] }),
        )],
    );
}

async fn app() -> App {
    let env = app_env();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = app_on(GithubStub::start().await, &env, "acme/web").await;
    a.listen();
    a
}

fn pr_body(number: i64, installation: Option<i64>) -> Value {
    let mut v = json!({ "action": "synchronize", "number": number,
                        "repository": { "full_name": "acme/web" } });
    if let Some(i) = installation {
        v["installation"] = json!({ "id": i });
    }
    v
}

struct Sent {
    status: StatusCode,
    body: Value,
}

impl App {
    fn router(&self) -> Router {
        router(self.state.clone())
    }

    fn listen(&self) {
        self.state
            .engine_handle
            .as_ref()
            .expect("engine")
            .set_running(true);
    }

    fn auto(&self) {
        self.state
            .credentials
            .as_ref()
            .unwrap()
            .set_binding(Binding::Auto);
    }

    fn repo(&self) -> ForgeRepo {
        ForgeRepo {
            forge: ForgeKind::Github,
            host: self.host.clone(),
            path: "acme/web".into(),
        }
    }

    /// Works the queued deliveries (the `webhook-deliveries` job's pass); how many it took.
    async fn drain(&self) -> usize {
        axle::http::forge::drain_webhook_deliveries(&self.state)
            .await
            .unwrap()
    }

    /// `(state, attempts, last_error, has a body)` of delivery `id`'s row, read raw.
    async fn row(&self, id: &str) -> (String, i64, Option<String>, bool) {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", self._db.path().display()))
            .await
            .unwrap();
        let row: (String, i64, Option<String>, bool) = sqlx::query_as(
            "SELECT state, attempts, last_error, body IS NOT NULL
               FROM forge_webhook_deliveries WHERE delivery_id = ?1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        row
    }

    async fn queued(&self, number: i64) -> bool {
        self.store
            .engine_work(&self.repo().key(number))
            .await
            .unwrap()
            .is_some()
    }

    /// The health buckets, after writing the buffered counts (the job does every 5 s).
    async fn health(&self) -> Vec<WebhookHealthRow> {
        self.state.webhook_health.flush(&*self.store).await.unwrap();
        self.store
            .webhook_health("github", webhook_day(T0))
            .await
            .unwrap()
    }

    async fn count(&self, pick: fn(&WebhookHealthRow) -> i64) -> i64 {
        self.health().await.iter().map(pick).sum()
    }

    async fn bind(&self, id: &str, status: AccountStatus) {
        self.store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: "github",
                host: &self.host,
                external_id: id,
                account_login: "acme",
                account_kind: "organization",
                app_id: "123",
                selection: RepoSelection::All,
                repositories: &[],
                permissions: &json!({}),
                events: &[],
                status,
                binding: AccountBinding::State,
                now: T0,
            })
            .await
            .unwrap();
    }
}

async fn send_to(
    router: Router,
    uri: &str,
    event: &str,
    delivery: Option<&str>,
    body: &[u8],
    signature: Option<String>,
) -> Sent {
    let mut req = Request::post(uri)
        .header("content-type", "application/json")
        .header("x-github-event", event);
    if let Some(d) = delivery {
        req = req.header("x-github-delivery", d);
    }
    if let Some(s) = signature {
        req = req.header("x-hub-signature-256", s);
    }
    let res = router
        .oneshot(req.body(Body::from(body.to_vec())).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Sent { status, body }
}

async fn send(a: &App, event: &str, delivery: Option<&str>, body: &Value) -> Sent {
    let bytes = serde_json::to_vec(body).unwrap();
    let sig = sign(SECRET.as_bytes(), &bytes);
    send_to(a.router(), URL, event, delivery, &bytes, Some(sig)).await
}

#[tokio::test]
async fn unknown_forge_is_404() {
    let a = app().await;
    let r = send_to(
        a.router(),
        "/v1/forge/gitlab/webhook",
        "push",
        None,
        b"{}",
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn no_secret_is_404() {
    // No App, no webhook secret, no key: nothing to verify with.
    let a = app_on(
        GithubStub::start().await,
        &[("AXL_GITHUB_TOKEN", "ghp_x")],
        "acme/web",
    )
    .await;
    let body = serde_json::to_vec(&pr_body(1, None)).unwrap();
    let sig = sign(SECRET.as_bytes(), &body);
    let r = send_to(
        a.router(),
        URL,
        "pull_request",
        None,
        &body,
        Some(sig.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // An unknown hook is 404 too.
    let b = app().await;
    let r = send_to(
        b.router(),
        &format!("{URL}?hook=0123456789abcdef0123456789abcdef"),
        "pull_request",
        None,
        &body,
        Some(sig),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn oversize_is_413() {
    let a = app().await;
    let big = vec![b' '; axle::http::forge::FORGE_HOOK_BODY_MAX + 1];
    let r = send_to(a.router(), URL, "push", None, &big, None).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        a.health().await.is_empty(),
        "nothing recorded before the signature"
    );
}

#[tokio::test]
async fn bad_signature_is_401_and_counted() {
    let a = app().await;
    let body = serde_json::to_vec(&pr_body(7, Some(77))).unwrap();
    let wrong = sign(b"not-the-secret", &body);
    let r = send_to(
        a.router(),
        URL,
        "pull_request",
        Some("d1"),
        &body,
        Some(wrong),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = send_to(a.router(), URL, "pull_request", Some("d1"), &body, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let rows = a.health().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].source, "",
        "the claimed installation is not trusted"
    );
    assert_eq!(rows[0].bad_signature, 2);
    assert!(!a.queued(7).await);
}

#[tokio::test]
async fn parse_error_is_400_and_counted() {
    let a = app().await;
    let r = send(
        &a,
        "pull_request",
        Some("d1"),
        &json!({ "repository": { "full_name": "acme/web" } }),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = send(&a, "", Some("d2"), &json!({})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(a.count(|r| r.parse).await, 2);
}

#[tokio::test]
async fn pr_event_enqueues_the_pr() {
    let a = app().await;
    a.auto();
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(r.body, json!({ "outcome": "queued" }));
    assert!(!a.queued(7).await, "worked by the job, not the request");
    assert_eq!(a.drain().await, 1);
    assert!(a.queued(7).await);
    let rows = a.health().await;
    assert_eq!(rows[0].source, "77");
    assert_eq!(rows[0].accepted, 1);
    assert_eq!(rows[0].last_event.as_deref(), Some("pull_request"));
}

#[tokio::test]
async fn a_merge_the_payload_states_is_patched_not_queued() {
    let a = app().await;
    a.auto();
    let key = a.repo().key(7);
    let snap = json!({
        "repo": { "forge": "github", "host": a.host, "path": "acme/web" },
        "change": { "number": 7, "state": "open", "draft": false, "title": "t",
            "author": null, "source_branch": "feat", "target_branch": "main",
            "default_branch": "main", "head_sha": "aaa", "base_sha": "bbb",
            "mergeable": true, "merge_state": "clean", "commits": [],
            "commits_complete": true, "files": [], "files_complete": true,
            "patch_hash": null, "merge_commit_sha": null, "merge_method": null,
            "updated_at": "2026-12-09T08:00:00Z" },
        "checks": { "rollup": "passing", "items": [], "complete": true },
        "reviews": { "items": [], "complete": true },
        "threads": { "items": [], "complete": true },
        "conversation": { "comments": [], "complete": true },
        "taken_at": "2026-12-09T08:00:00Z", "observed_with": "env:AXL_GITHUB_TOKEN"
    });
    a.store
        .upsert_pr_snapshot(&axle::store::SnapshotWrite {
            key: &key,
            head_sha: "aaa",
            base_sha: "bbb",
            state: "open",
            draft: false,
            ci: "passing",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &snap,
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: datetime!(2026-12-09 8:00 UTC),
        })
        .await
        .unwrap();
    let mut body = pr_body(7, Some(77));
    body["action"] = json!("closed");
    body["pull_request"] = json!({ "number": 7, "state": "closed", "merged": true,
        "merged_at": "2026-12-09T08:59:00Z", "merge_commit_sha": "m1", "draft": false,
        "updated_at": "2026-12-09T08:59:00Z",
        "head": { "ref": "feat", "sha": "aaa" }, "base": { "ref": "main", "sha": "bbb" } });
    let r = send(&a, "pull_request", Some("d1"), &body).await;
    assert_eq!(r.body, json!({ "outcome": "queued" }));
    a.drain().await;
    assert!(!a.queued(7).await, "the payload said it all: no read");
    let row = a.store.pr_snapshot(&key).await.unwrap().unwrap();
    assert_eq!(row.state, "merged");
    assert_eq!(row.snapshot["source"]["reads"], json!(["patch"]));
    // A payload for a PR with no snapshot stays a hint.
    let r = send(&a, "pull_request", Some("d2"), &{
        let mut b = body.clone();
        b["number"] = json!(8);
        b["pull_request"]["number"] = json!(8);
        b
    })
    .await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    assert!(a.queued(8).await);
}

#[tokio::test]
async fn engine_off_still_queues_webhook_work_for_the_worker() {
    let env = app_env();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = app_on(GithubStub::start().await, &env, "acme/web").await;
    a.auto();
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.body, json!({ "outcome": "queued" }));
    a.drain().await;
    assert!(a.queued(7).await);
}

#[tokio::test]
async fn duplicate_delivery_is_200_duplicate() {
    let a = app().await;
    a.auto();
    send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["outcome"], "duplicate");
    assert_eq!(a.count(|r| r.duplicate).await, 1);
    // No delivery id: no dedupe.
    let r = send(&a, "pull_request", None, &pr_body(7, Some(77))).await;
    assert_eq!(r.body["outcome"], "accepted");
}

#[tokio::test]
async fn forged_delivery_does_not_claim_the_id() {
    let a = app().await;
    a.auto();
    let body = serde_json::to_vec(&pr_body(7, Some(77))).unwrap();
    let forged = sign(b"attacker", &body);
    let r = send_to(
        a.router(),
        URL,
        "pull_request",
        Some("real-id"),
        &body,
        Some(forged),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = send(&a, "pull_request", Some("real-id"), &pr_body(7, Some(77))).await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    assert!(a.queued(7).await);
}

#[tokio::test]
async fn unknown_event_is_ignored() {
    let a = app().await;
    a.auto();
    let r = send(
        &a,
        "ping",
        Some("d1"),
        &json!({ "zen": "hi", "hook_id": 1 }),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(r.body["outcome"], "ignored");
    let rows = a.health().await;
    assert_eq!(rows[0].source, "app");
    assert_eq!(rows[0].ignored, 1);
    assert!(
        rows[0].last_ok_at.is_some(),
        "a ping proves the webhook works"
    );
}

#[tokio::test]
async fn untracked_repo_delivery_is_ignored() {
    let a = app().await;
    a.auto();
    let body = json!({ "number": 3, "installation": { "id": 77 },
                       "repository": { "full_name": "acme/other" } });
    let r = send(&a, "pull_request", Some("d1"), &body).await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    assert_eq!(a.count(|r| r.ignored).await, 1, "the job counts it ignored");
    assert_eq!(a.count(|r| r.accepted).await, 0);
}

#[tokio::test]
async fn unbound_installation_is_dropped_and_counted() {
    let a = app().await; // SignedState: AppState's default.
    a.bind("88", AccountStatus::Active).await;
    a.bind("99", AccountStatus::Removed).await;
    for inst in [77, 99] {
        let r = send(
            &a,
            "pull_request",
            Some(&format!("d{inst}")),
            &pr_body(7, Some(inst)),
        )
        .await;
        assert_eq!(r.status, StatusCode::ACCEPTED);
        assert_eq!(r.body["outcome"], "unbound", "{inst}");
    }
    assert!(!a.queued(7).await);
    assert_eq!(a.count(|r| r.unbound).await, 2);
}

#[tokio::test]
async fn redelivery_after_binding_is_accepted() {
    let a = app().await;
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.body["outcome"], "unbound");
    a.bind("77", AccountStatus::Active).await;
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    assert!(a.queued(7).await);
}

#[tokio::test]
async fn auto_binding_takes_any_installation() {
    let a = app().await;
    a.auto();
    let r = send(
        &a,
        "check_run",
        Some("d1"),
        &json!({
            "check_run": { "head_sha": "abc", "pull_requests": [] },
            "installation": { "id": 4242 },
            "repository": { "full_name": "Acme/Web" }
        }),
    )
    .await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    // No snapshot has head abc: the repo item reads every open PR.
    assert!(a.queued(REPO_WORK).await);
}

#[tokio::test]
async fn installation_event_syncs() {
    let a = app().await;
    a.auto();
    a.stub.on(
        "GET",
        "/app/installations?per_page=100&page=1",
        vec![StubResponse::ok(json!([{
            "id": 77, "account": { "login": "acme", "type": "Organization" },
            "repository_selection": "all", "permissions": {}, "events": []
        }]))],
    );
    let r = send(
        &a,
        "installation",
        Some("d1"),
        &json!({
            "action": "created", "installation": { "id": 77 }
        }),
    )
    .await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    let accounts = a
        .store
        .list_forge_accounts("github", &a.host)
        .await
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].external_id, "77");
    assert!(
        a.stub
            .requests()
            .iter()
            .any(|r| r.path_and_query.starts_with("/app/installations"))
    );
}

#[tokio::test]
async fn hook_secret_feeds_its_project_only() {
    let a = app().await;
    let (url, secret) = a.state.delivery.create_hook(&a.project).await.unwrap();
    let hook = url.rsplit('/').next().unwrap().to_string();
    let uri = format!("{URL}?hook={hook}");
    let body = serde_json::to_vec(&pr_body(5, None)).unwrap();
    // The App's secret does not open a hook URL.
    let r = send_to(
        a.router(),
        &uri,
        "pull_request",
        Some("h1"),
        &body,
        Some(sign(SECRET.as_bytes(), &body)),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = send_to(
        a.router(),
        &uri,
        "pull_request",
        Some("h1"),
        &body,
        Some(sign(secret.as_bytes(), &body)),
    )
    .await;
    assert_eq!(
        r.body["outcome"], "queued",
        "no installation needed: the hook is this scope's"
    );
    a.drain().await;
    assert!(a.queued(5).await);
    let other =
        serde_json::to_vec(&json!({ "number": 6, "repository": { "full_name": "acme/else" } }))
            .unwrap();
    let r = send_to(
        a.router(),
        &uri,
        "pull_request",
        Some("h2"),
        &other,
        Some(sign(secret.as_bytes(), &other)),
    )
    .await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    assert!(!a.queued(6).await, "another repository: ignored");
    let sources: Vec<String> = a.health().await.into_iter().map(|r| r.source).collect();
    assert!(
        sources.contains(&format!("hook:{}", a.project.id)),
        "{sources:?}"
    );
}

#[tokio::test]
async fn accepted_delivery_emits_engine_nudge_without_rechecking_the_repo() {
    let a = app().await;
    a.auto();
    let engine = a.state.engine_handle.clone().unwrap();
    let mut events = a.state.bus.subscribe();
    let response = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(response.status, StatusCode::ACCEPTED);
    assert_eq!(response.body["outcome"], "queued");
    a.drain().await;
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .expect("engine nudge emitted")
        .expect("event bus open");
    assert!(
        matches!(&event, Event::EngineNudge { repo } if repo == "acme/web"),
        "{event:?}"
    );
    // The webhook queues targeted PR work and emits a cross-replica hint; it does not
    // record a whole-repo read through the process-local nudge handle.
    assert!(engine.take_nudges().is_empty());
}

struct Scopes(Mutex<Vec<AppState>>);

#[async_trait]
impl ForgeScopes for Scopes {
    async fn for_installation(&self, _: &str, _: &str, _: &str) -> Vec<AppState> {
        self.0.lock().unwrap().clone()
    }
    async fn scope(&self, scope: ScopeId) -> Option<AppState> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.scope_id == Some(scope))
            .cloned()
    }
}

#[tokio::test]
async fn router_fans_out_to_bound_scope() {
    let env = app_env();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let stub = GithubStub::start().await;
    let a = app_on(stub, &env, "acme/web").await;
    let b = app_on(GithubStub::start().await, &env, "acme/web").await;
    a.listen();
    b.listen();
    // Same host for both (the stub port differs); bind 77 in B only, under A's host words.
    b.store
        .upsert_forge_account(&ForgeAccountWrite {
            forge: "github",
            host: &a.host,
            external_id: "77",
            account_login: "acme",
            account_kind: "organization",
            app_id: "123",
            selection: RepoSelection::All,
            repositories: &[],
            permissions: &json!({}),
            events: &[],
            status: AccountStatus::Active,
            binding: AccountBinding::State,
            now: T0,
        })
        .await
        .unwrap();
    let scopes = Arc::new(Scopes(Mutex::new(vec![a.state.clone(), b.state.clone()])));
    let receiving = a.state.clone().with_forge_scopes(scopes);
    let bytes = serde_json::to_vec(&pr_body(7, Some(77))).unwrap();
    let r = send_to(
        router(receiving),
        URL,
        "pull_request",
        Some("d1"),
        &bytes,
        Some(sign(SECRET.as_bytes(), &bytes)),
    )
    .await;
    assert_eq!(r.body, json!({ "outcome": "queued" }));
    assert_eq!(a.drain().await, 0, "A queued nothing");
    assert_eq!(b.drain().await, 1);
    let key = a.repo().key(7);
    assert!(
        b.store.engine_work(&key).await.unwrap().is_some(),
        "B holds it"
    );
    assert!(
        a.store.engine_work(&key).await.unwrap().is_none(),
        "A does not"
    );
    assert_eq!(a.count(|r| r.unbound).await, 1);
}

/// A receives App deliveries and fans them out to A and B; installation 77 is bound in B
/// only. Returns (A, B, A's receiving state).
async fn fan_out_pair() -> (App, App, AppState) {
    let env = app_env();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = app_on(GithubStub::start().await, &env, "acme/web").await;
    let b = app_on(GithubStub::start().await, &env, "acme/web").await;
    a.listen();
    b.listen();
    b.store
        .upsert_forge_account(&ForgeAccountWrite {
            forge: "github",
            host: &a.host,
            external_id: "77",
            account_login: "acme",
            account_kind: "organization",
            app_id: "123",
            selection: RepoSelection::All,
            repositories: &[],
            permissions: &json!({}),
            events: &[],
            status: AccountStatus::Active,
            binding: AccountBinding::State,
            now: T0,
        })
        .await
        .unwrap();
    let scopes = Arc::new(Scopes(Mutex::new(vec![a.state.clone(), b.state.clone()])));
    let receiving = a.state.clone().with_forge_scopes(scopes);
    (a, b, receiving)
}

/// Posts an App delivery with no delivery id, so B counts it at once (no queue).
async fn post_unqueued(receiving: &AppState, n: i64) {
    let bytes = serde_json::to_vec(&pr_body(n, Some(77))).unwrap();
    let r = send_to(
        router(receiving.clone()),
        URL,
        "pull_request",
        None,
        &bytes,
        Some(sign(SECRET.as_bytes(), &bytes)),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.body);
}

async fn stored_total(app: &App) -> i64 {
    app.store
        .webhook_health("github", webhook_day(T0))
        .await
        .unwrap()
        .iter()
        .map(|r| r.accepted + r.ignored + r.duplicate + r.unbound + r.parse)
        .sum()
}

// B's buffer belongs to a state no job of A's server flushes: A's flush writes it.
#[tokio::test]
async fn shutdown_flushes_every_forge_scope() {
    let (a, b, receiving) = fan_out_pair().await;
    post_unqueued(&receiving, 7).await;
    assert_eq!(stored_total(&b).await, 0, "buffered, not written");
    a.state.flush_webhook_health().await;
    assert_eq!(stored_total(&b).await, 1, "written by A's flush");
    assert_eq!(a.count(|r| r.unbound).await, 1);
}

#[tokio::test]
async fn a_forge_target_is_registered_once() {
    let (a, b, receiving) = fan_out_pair().await;
    for n in 1..=3 {
        post_unqueued(&receiving, n).await;
    }
    {
        let targets = a.state.forge_health_targets.lock().unwrap();
        assert_eq!(
            targets.len(),
            1,
            "B only, once; A's own buffer is not listed"
        );
        assert!(Arc::ptr_eq(&targets[0].0, &b.state.webhook_health));
    }
    a.state.flush_webhook_health().await;
    assert_eq!(b.counted.calls("add_webhook_health"), 1);
    assert_eq!(stored_total(&b).await, 3);
    post_unqueued(&receiving, 4).await;
    a.state.flush_webhook_health().await;
    assert_eq!(b.counted.calls("add_webhook_health"), 2);
    assert_eq!(a.state.forge_health_targets.lock().unwrap().len(), 1);
}

fn key() -> SecretKey {
    SecretKey::from_base64(SECRET_KEY).unwrap()
}

async fn get(router: Router, uri: &str) -> (StatusCode, String) {
    let res = router
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

const CB: &str = "/v1/forge/github/install/callback";

fn one_installation(stub: &GithubStub, id: i64) {
    stub.on(
        "GET",
        &format!("/app/installations/{id}"),
        vec![StubResponse::ok(json!({
            "id": id, "account": { "login": "acme", "type": "Organization" },
            "repository_selection": "all", "permissions": {}, "events": []
        }))],
    );
}

#[tokio::test]
async fn callback_auto_syncs() {
    let a = app().await;
    a.auto();
    a.stub.on(
        "GET",
        "/app/installations?per_page=100&page=1",
        vec![StubResponse::ok(json!([{
            "id": 77, "account": { "login": "acme", "type": "Organization" },
            "repository_selection": "all", "permissions": {}, "events": []
        }]))],
    );
    let (status, text) = get(
        a.router(),
        &format!("{CB}?installation_id=77&setup_action=install"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("installation 77"), "{text}");
    let accounts = a
        .store
        .list_forge_accounts("github", &a.host)
        .await
        .unwrap();
    assert_eq!(accounts[0].binding, AccountBinding::Auto);
}

#[tokio::test]
async fn callback_signed_binds_named_scope() {
    let scope = ScopeId::new();
    let a = app().await;
    let state = a.state.clone().with_scope_id(scope);
    one_installation(&a.stub, 77);
    oauth(&a.stub);
    let signed = axle::delivery::install_state::sign(&key(), scope, T0);
    let (status, text) = get(
        router(state),
        &format!("{CB}?installation_id=77&state={signed}&code=good-code&setup_action=install"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        !text.contains("good-code") && !text.contains("ghu_user"),
        "{text}"
    );
    let accounts = a
        .store
        .list_forge_accounts("github", &a.host)
        .await
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].external_id, "77");
    assert_eq!(accounts[0].binding, AccountBinding::State);
}

#[tokio::test]
async fn callback_refuses_an_installation_the_user_cannot_access() {
    let scope = ScopeId::new();
    let a = app().await;
    let state = a.state.clone().with_scope_id(scope);
    one_installation(&a.stub, 88);
    oauth(&a.stub);
    let signed = axle::delivery::install_state::sign(&key(), scope, T0);
    let (status, text) = get(
        router(state),
        &format!("{CB}?installation_id=88&state={signed}&code=good-code"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(text.contains("cannot access installation 88"), "{text}");
    assert!(
        a.store
            .list_forge_accounts("github", &a.host)
            .await
            .unwrap()
            .is_empty()
    );
    // Installation 88 was never even read: the proof comes first.
    assert!(
        !a.stub
            .requests()
            .iter()
            .any(|r| r.path_and_query == "/app/installations/88")
    );
}

#[tokio::test]
async fn callback_refuses_a_missing_or_bad_code() {
    let scope = ScopeId::new();
    let a = app().await;
    let state = a.state.clone().with_scope_id(scope);
    one_installation(&a.stub, 77);
    oauth(&a.stub);
    let signed = axle::delivery::install_state::sign(&key(), scope, T0);
    for tail in ["", "&code=", "&code=bad-code"] {
        let (status, text) = get(
            router(state.clone()),
            &format!("{CB}?installation_id=77&state={signed}{tail}"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{tail}: {text}");
        assert!(!text.contains("bad-code"), "{text}");
    }
    assert!(
        a.store
            .list_forge_accounts("github", &a.host)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn callback_without_an_oauth_client_is_403() {
    let scope = ScopeId::new();
    let env: Vec<(&str, String)> = app_env()
        .into_iter()
        .filter(|(k, _)| !k.starts_with("AXL_GITHUB_APP_CLIENT"))
        .collect();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = app_on(GithubStub::start().await, &env, "acme/web").await;
    let state = a.state.clone().with_scope_id(scope);
    one_installation(&a.stub, 77);
    oauth(&a.stub);
    let signed = axle::delivery::install_state::sign(&key(), scope, T0);
    let (status, text) = get(
        router(state),
        &format!("{CB}?installation_id=77&state={signed}&code=good-code"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(text.contains("AXL_GITHUB_APP_CLIENT_ID"), "{text}");
    assert!(
        a.store
            .list_forge_accounts("github", &a.host)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn callback_bad_state_is_400() {
    let scope = ScopeId::new();
    let a = app().await;
    let state = a.state.clone().with_scope_id(scope);
    one_installation(&a.stub, 77);
    let good = axle::delivery::install_state::sign(&key(), scope, T0);
    let expired = axle::delivery::install_state::sign(&key(), scope, T0 - time::Duration::hours(2));
    let mut tampered = good.clone().into_bytes();
    tampered[2] = if tampered[2] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(tampered).unwrap();
    for s in [expired, tampered, "garbage".to_string()] {
        let (status, text) = get(
            router(state.clone()),
            &format!("{CB}?installation_id=77&state={s}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(!text.contains(&s), "the state is not echoed");
    }
    // No state at all in signed mode.
    let (status, _) = get(router(state.clone()), &format!("{CB}?installation_id=77")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        a.store
            .list_forge_accounts("github", &a.host)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn callback_other_scope_without_router_is_400() {
    let a = app().await;
    let state = a.state.clone().with_scope_id(ScopeId::new());
    one_installation(&a.stub, 77);
    let signed = axle::delivery::install_state::sign(&key(), ScopeId::new(), T0);
    let (status, _) = get(
        router(state),
        &format!("{CB}?installation_id=77&state={signed}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        a.store
            .list_forge_accounts("github", &a.host)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn callback_without_key_in_signed_mode_is_404() {
    let a = app_on(
        GithubStub::start().await,
        &[
            ("AXL_GITHUB_APP_ID", "123"),
            ("AXL_GITHUB_APP_PRIVATE_KEY", &test_pem()),
        ],
        "acme/web",
    )
    .await;
    let (status, _) = get(a.router(), &format!("{CB}?installation_id=77&state=x.y")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn callback_needs_installation_id() {
    let a = app().await;
    let (status, _) = get(a.router(), CB).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = get(a.router(), &format!("{CB}?installation_id=abc")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_claim_left_processing_is_reprocessed_after_the_window() {
    let a = app().await;
    a.auto();
    // A worker claimed d1 and died before queueing anything.
    assert!(
        a.store
            .claim_webhook_delivery("github", &a.host, "d1", T0)
            .await
            .unwrap()
    );
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.body["outcome"], "duplicate", "inside the window");
    assert!(!a.queued(7).await);
    a.clock.advance(time::Duration::minutes(3));
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(
        r.body["outcome"], "queued",
        "the stale legacy claim is taken over"
    );
    a.drain().await;
    assert!(a.queued(7).await);
    // Finished now: a later redelivery is a duplicate for good.
    a.clock.advance(time::Duration::hours(1));
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.body["outcome"], "duplicate");
}

fn merge_group_fixture(name: &str) -> Value {
    let path = format!(
        "{}/tests/fixtures/github/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A signed `merge_group` delivery (recorded payload) re-reads the PR it names; a forged one
/// is refused before anything runs; a redelivery of the same id is a duplicate and enqueues
/// nothing more.
#[tokio::test]
async fn merge_group_is_verified_and_idempotent() {
    let a = app().await;
    a.auto();
    let mut body = merge_group_fixture("merge_group_destroyed.json");
    body["repository"]["full_name"] = json!("acme/web");
    let bytes = serde_json::to_vec(&body).unwrap();
    let forged = send_to(
        a.router(),
        URL,
        "merge_group",
        Some("mg-1"),
        &bytes,
        Some(sign(b"attacker", &bytes)),
    )
    .await;
    assert_eq!(forged.status, StatusCode::UNAUTHORIZED);
    assert!(!a.queued(7).await);

    let r = send(&a, "merge_group", Some("mg-1"), &body).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(r.body, json!({ "outcome": "queued" }));
    a.drain().await;
    assert!(a.queued(7).await);
    let rows = a.health().await;
    let row = rows
        .iter()
        .find(|r| r.source == "77")
        .expect("the App's row");
    assert_eq!(row.last_event.as_deref(), Some("merge_group"));
    assert_eq!(a.count(|r| r.bad_signature).await, 1);

    let again = send(&a, "merge_group", Some("mg-1"), &body).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.body["outcome"], "duplicate");
}

/// Waits (up to 5 s) until `check` holds: the webhook reconciles repositories in the
/// background.
async fn eventually<F, Fut>(mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..100 {
        if check().await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("condition not reached");
}

#[tokio::test]
async fn installation_repositories_event_imports_and_retires_projects() {
    let a = app().await;
    a.auto();
    a.stub.on(
        "GET",
        "/app/installations?per_page=100&page=1",
        vec![StubResponse::ok(json!([{
            "id": 77, "account": { "login": "acme", "type": "Organization" },
            "repository_selection": "all", "permissions": {}, "events": []
        }]))],
    );
    a.stub.on(
        "POST",
        "/app/installations/77/access_tokens",
        vec![StubResponse::json(
            201,
            json!({ "token": "ghs_77", "expires_at": "2099-01-01T00:00:00Z" }),
        )],
    );
    a.stub.on(
        "GET",
        "/installation/repositories?per_page=100&page=1",
        vec![
            StubResponse::ok(json!({ "repositories": [
                { "id": 1, "full_name": "Acme/Web" }, { "id": 2, "full_name": "acme/api" }
            ]})),
            StubResponse::ok(json!({ "repositories": [ { "id": 1, "full_name": "Acme/Web" } ]})),
        ],
    );
    let added = json!({
        "action": "added", "installation": { "id": 77 },
        "repositories_added": [ { "id": 2, "full_name": "acme/api" } ]
    });
    let r = send(&a, "installation_repositories", Some("d1"), &added).await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    let api = format!("{}/acme/api", a.host);
    eventually(|| async { a.store.get_project_by_key(&api).await.unwrap().is_some() }).await;
    let web = a
        .store
        .get_project_by_key(&format!("{}/acme/web", a.host))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(web.app_visible, Some(true));
    let before = a.store.list_projects().await.unwrap().len();

    // The removal re-lists (the payload is only a hint): api is no longer visible, kept.
    a.clock.advance(time::Duration::minutes(1));
    let removed = json!({
        "action": "removed", "installation": { "id": 77 },
        "repositories_removed": [ { "id": 2, "full_name": "acme/api" } ]
    });
    let r = send(&a, "installation_repositories", Some("d2"), &removed).await;
    assert_eq!(r.body["outcome"], "queued");
    a.drain().await;
    eventually(|| async {
        a.store
            .get_project_by_key(&api)
            .await
            .unwrap()
            .is_some_and(|p| p.app_visible == Some(false))
    })
    .await;
    assert_eq!(a.store.list_projects().await.unwrap().len(), before);
}

/// `a` with read and merge tokens and an `any`-trigger GitHub task source on acme/web that
/// feeds a standing job pinned to host `mini`.
async fn issue_intake(a: &mut App) {
    use axle::delivery::github::credentials::{PurposeTokens, SecretToken};
    use axle::store::{StandingJobDraft, StandingJobWrite, TaskSourceConfig};

    let creds = Arc::new(PurposeTokens {
        read: Some(SecretToken::new("ghp_read".into())),
        merge: Some(SecretToken::new("ghp_merge".into())),
    });
    a.state = a.state.clone().with_github(creds.clone(), Some(creds));
    a.listen();
    let StandingJobWrite::Saved(job) = a
        .store
        .create_standing_job(&StandingJobDraft {
            id: axle::domain::StandingJobId::new(),
            project: a.project.id,
            name: "Issue intake",
            instructions: "Triage within the hour.",
            pin_host: Some("mini"),
            pin_harness: None,
            sources: None,
            close_issue_on_cancel: false,
            now: T0,
        })
        .await
        .unwrap()
    else {
        panic!("job not saved");
    };
    a.store
        .set_task_source_config(&TaskSourceConfig {
            project_id: a.project.id,
            source: "github".into(),
            host: a.host.clone(),
            external_project_id: String::new(),
            enabled: true,
            trigger: "any".into(),
            config_json: r#"{"repo":"acme/web"}"#.into(),
            updated_at: T0,
            standing_job_id: Some(job.id),
        })
        .await
        .unwrap();
}

fn issue_5() -> StubResponse {
    StubResponse::ok(json!({
        "number": 5, "node_id": "I_5", "title": "Crash on save", "body": "Steps",
        "labels": [], "state": "open", "created_at": "2026-12-09T09:01:00Z",
        "html_url": "https://github.com/acme/web/issues/5"
    }))
}

fn issue_5_opened() -> Value {
    json!({
        "action": "opened", "installation": { "id": 77 },
        "issue": { "number": 5 }, "repository": { "full_name": "acme/web" }
    })
}

#[tokio::test]
async fn issues_opened_with_the_any_trigger_imports_to_the_standing_job() {
    let mut a = app().await;
    a.auto();
    issue_intake(&mut a).await;
    a.stub.get("/repos/acme/web/issues/5", vec![issue_5()]);
    let r = send(&a, "issues", Some("d1"), &issue_5_opened()).await;
    assert_eq!(r.body["outcome"], "queued", "{:?}", r.body);
    a.drain().await;
    let reference = a
        .store
        .get_external_ref("github", &a.host, "I_5")
        .await
        .unwrap()
        .expect("the opened issue is imported");
    let task = a.store.get_task(reference.task_id).await.unwrap().unwrap();
    assert_eq!(task.project_id, a.project.id);
    assert_eq!(task.eligibility.host.as_deref(), Some("mini"));
    assert!(task.body.contains("Triage within the hour."));
}

/// The request stores the delivery and answers before any GitHub call; the job's drain
/// does the reads and the import, and counts it accepted once.
#[tokio::test]
async fn delivery_is_answered_before_any_github_call() {
    let mut a = app().await;
    a.auto();
    issue_intake(&mut a).await;
    a.stub.get("/repos/acme/web/issues/5", vec![issue_5()]);
    a.stub.clear();
    let r = send(&a, "issues", Some("d1"), &issue_5_opened()).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(r.body, json!({ "outcome": "queued" }));
    assert!(a.stub.requests().is_empty(), "{:?}", a.stub.paths());
    assert_eq!(a.count(|r| r.accepted).await, 0, "counted by the job");

    assert_eq!(a.drain().await, 1);
    assert!(!a.stub.requests().is_empty(), "the job read the issue");
    assert!(
        a.store
            .get_external_ref("github", &a.host, "I_5")
            .await
            .unwrap()
            .is_some(),
        "the issue is imported"
    );
    let (state, attempts, error, body) = a.row("d1").await;
    assert_eq!(
        (state.as_str(), attempts, error, body),
        ("done", 1, None, false)
    );
    assert_eq!(a.count(|r| r.accepted).await, 1);
    assert_eq!(a.drain().await, 0, "nothing left");
}

/// A redelivery while the first is still queued is a duplicate (even after the legacy
/// claim window), and so is one after the job worked it: the PR is enqueued once.
#[tokio::test]
async fn redelivery_of_a_queued_delivery_is_a_duplicate() {
    let a = app().await;
    a.auto();
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.body["outcome"], "queued");
    a.clock.advance(time::Duration::minutes(3));
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.body["outcome"], "duplicate",
        "a queued body is never taken over"
    );
    assert_eq!(a.drain().await, 1, "one row, worked once");
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["outcome"], "duplicate");
    assert_eq!(a.drain().await, 0);
    let key = a.repo().key(7);
    let work = a.store.list_engine_work(100).await.unwrap();
    assert_eq!(work.iter().filter(|w| w.key == key).count(), 1, "{work:?}");
    assert_eq!(a.count(|r| r.duplicate).await, 2);
    assert_eq!(a.count(|r| r.accepted).await, 1);
}

/// A drain claims only the deliveries it works at once: one behind a running batch holds no
/// lease, so it is never left waiting out a lease another replica would take it over on.
#[tokio::test]
async fn a_drain_leases_only_the_deliveries_it_is_working() {
    use axle::http::forge::DRAIN_PARALLEL;
    let a = app().await;
    a.auto();
    let total = DRAIN_PARALLEL + 1;
    for n in 1..=total {
        let r = send(
            &a,
            "pull_request",
            Some(&format!("d{n}")),
            &pr_body(n as i64, Some(77)),
        )
        .await;
        assert_eq!(r.body["outcome"], "queued");
    }
    let mut held = a.counted.pause_at("settle_webhook_delivery");
    let state = a.state.clone();
    let drain =
        tokio::spawn(async move { axle::http::forge::drain_webhook_deliveries(&state).await });
    held.reached().await;
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", a._db.path().display()))
        .await
        .unwrap();
    let (lease, attempts): (Option<String>, i64) = sqlx::query_as(
        "SELECT lease_until, attempts FROM forge_webhook_deliveries WHERE delivery_id = ?1",
    )
    .bind(format!("d{total}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    assert_eq!(
        (lease, attempts),
        (None, 0),
        "not claimed while the batch runs"
    );
    held.resume();
    assert_eq!(drain.await.unwrap().unwrap(), total);
    for n in 1..=total {
        let (state, attempts, _, _) = a.row(&format!("d{n}")).await;
        assert_eq!((state.as_str(), attempts), ("done", 1), "d{n}");
    }
}

/// The App with a short lease-renew beat and one queued PR delivery `d1`, held inside its
/// work by a running drain; returns the drain and the held call.
async fn held_delivery() -> (
    App,
    common::pausing_store::Paused,
    tokio::task::JoinHandle<Result<usize, axle::store::StoreError>>,
) {
    let mut a = app().await;
    a.auto();
    a.state = a.state.clone().with_timing(axle::http::Timing {
        webhook_renew_every: std::time::Duration::from_millis(10),
        ..a.state.timing
    });
    let r = send(&a, "pull_request", Some("d1"), &pr_body(7, Some(77))).await;
    assert_eq!(r.body["outcome"], "queued");
    let mut held = a.counted.pause_at("enqueue_engine_work");
    let state = a.state.clone();
    let drain =
        tokio::spawn(async move { axle::http::forge::drain_webhook_deliveries(&state).await });
    held.reached().await;
    (a, held, drain)
}

/// Renew calls that read the clock after the caller's last change: the second call after
/// `base` started only once the first returned.
async fn renewed_since(a: &App, base: u32) {
    eventually(|| async { a.counted.calls("renew_webhook_delivery") >= base + 2 }).await;
}

/// A delivery worked past its original lease keeps it while the worker renews: no other
/// drain takes it over, and the worker settles it once.
#[tokio::test]
async fn a_slow_delivery_keeps_its_lease() {
    let (a, held, drain) = held_delivery().await;
    a.clock.advance(time::Duration::seconds(90));
    renewed_since(&a, a.counted.calls("renew_webhook_delivery")).await;
    let past = axle::store::WEBHOOK_LEASE + time::Duration::seconds(1);
    a.clock.advance(past - time::Duration::seconds(90));
    assert!(
        a.store
            .claim_webhook_deliveries(T0 + past, 10)
            .await
            .unwrap()
            .is_empty(),
        "the renewed lease is not taken over"
    );
    held.resume();
    assert_eq!(drain.await.unwrap().unwrap(), 1);
    let (state, attempts, _, _) = a.row("d1").await;
    assert_eq!((state.as_str(), attempts), ("done", 1));
    assert!(a.queued(7).await);
}

/// A worker whose lease lapsed and was taken over stops at its next renew, without
/// settling: the row stays with its new holder.
#[tokio::test]
async fn a_lost_lease_stops_the_worker() {
    let (a, held, drain) = held_delivery().await;
    a.clock.advance(axle::store::WEBHOOK_LEASE);
    let taken = a
        .store
        .claim_webhook_deliveries(T0 + axle::store::WEBHOOK_LEASE, 10)
        .await
        .unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].attempts, 2, "another worker holds it now");
    // Never resumed: the drain ends only because the worker stopped.
    assert_eq!(drain.await.unwrap().unwrap(), 1);
    drop(held);
    assert_eq!(a.counted.calls("settle_webhook_delivery"), 0);
    let (state, attempts, _, body) = a.row("d1").await;
    assert_eq!((state.as_str(), attempts, body), ("processing", 2, true));
}

/// A GitHub failure while working a queued delivery leaves it queued with its error, and a
/// drain after the backoff works it.
#[tokio::test]
async fn a_failed_delivery_is_retried_until_it_succeeds() {
    let mut a = app().await;
    a.auto();
    issue_intake(&mut a).await;
    a.stub
        .get("/repos/acme/web/issues/5", vec![StubResponse::status(500)]);
    let r = send(&a, "issues", Some("d1"), &issue_5_opened()).await;
    assert_eq!(r.body["outcome"], "queued");
    assert_eq!(a.drain().await, 1);
    let (state, attempts, error, body) = a.row("d1").await;
    assert_eq!((state.as_str(), attempts, body), ("processing", 1, true));
    assert!(error.is_some(), "the failure is kept");
    assert!(
        a.store
            .get_external_ref("github", &a.host, "I_5")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(a.drain().await, 0, "not before its backoff");

    a.stub.get("/repos/acme/web/issues/5", vec![issue_5()]);
    a.clock
        .advance(axle::service::effects::EffectsService::backoff(1));
    assert_eq!(a.drain().await, 1);
    assert!(
        a.store
            .get_external_ref("github", &a.host, "I_5")
            .await
            .unwrap()
            .is_some(),
        "imported on the retry"
    );
    let (state, attempts, _, body) = a.row("d1").await;
    assert_eq!((state.as_str(), attempts, body), ("done", 2, false));
}

#[tokio::test]
async fn a_push_to_the_bound_config_branch_queues_its_sync() {
    let a = app().await;
    a.auto();
    a.store
        .put_config_binding(&axle::store::ConfigBindingWrite {
            repo_id: 9,
            repo: "acme/workspace".into(),
            branch: "main".into(),
            trust_merges: false,
            now: datetime!(2026-12-09 8:00 UTC),
        })
        .await
        .unwrap();
    let push = |r: &str, after: &str| {
        json!({ "ref": r, "after": after, "installation": { "id": 77 },
                "repository": { "full_name": "Acme/Workspace", "default_branch": "main" } })
    };
    let pending = || async {
        a.store
            .get_config_binding()
            .await
            .unwrap()
            .unwrap()
            .pending_commit
    };
    // A tag or another branch does not queue it.
    send(
        &a,
        "push",
        Some("p1"),
        &push("refs/tags/v1", &"c".repeat(40)),
    )
    .await;
    send(
        &a,
        "push",
        Some("p2"),
        &push("refs/heads/dev", &"d".repeat(40)),
    )
    .await;
    a.drain().await;
    assert_eq!(pending().await, None);
    let r = send(
        &a,
        "push",
        Some("p3"),
        &push("refs/heads/main", &"e".repeat(40)),
    )
    .await;
    assert_eq!(r.body["outcome"], json!("queued"));
    a.drain().await;
    assert_eq!(pending().await, Some("e".repeat(40)));
}

// A delivery makes no health write of its own: the counts are buffered and written in one
// transaction by the next flush. A failed flush keeps them for the one after.
#[tokio::test]
async fn deliveries_are_counted_in_one_write_per_flush() {
    let a = app().await;
    a.auto();
    for n in 1..=3 {
        let id = format!("d{n}");
        let r = send(&a, "pull_request", Some(&id), &pr_body(n, Some(77))).await;
        assert_eq!(r.status, StatusCode::ACCEPTED);
    }
    assert_eq!(a.drain().await, 3);
    let body = serde_json::to_vec(&pr_body(9, Some(77))).unwrap();
    let r = send_to(a.router(), URL, "pull_request", Some("d9"), &body, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.counted.calls("record_webhook"), 0);
    assert_eq!(a.counted.calls("add_webhook_health"), 0);

    a.counted.fail_once("add_webhook_health");
    assert!(a.state.webhook_health.flush(&*a.store).await.is_err());
    assert_eq!(a.count(|r| r.accepted).await, 3, "kept for the next flush");
    assert_eq!(a.count(|r| r.bad_signature).await, 1);
    assert_eq!(a.counted.calls("add_webhook_health"), 2);
    // Nothing left: the next flush writes nothing.
    a.state.webhook_health.flush(&*a.store).await.unwrap();
    assert_eq!(a.counted.calls("add_webhook_health"), 2);
}

// The limit is per replica, in memory, and still answers before the signature check.
#[tokio::test]
async fn the_limit_answers_429_before_the_signature() {
    let a = app().await;
    let body = serde_json::to_vec(&pr_body(7, Some(77))).unwrap();
    // One router for every request: building one per request was most of this test's time.
    let router = a.router();
    for _ in 0..axle::http::forge::FORGE_HOOK_PER_MINUTE {
        let r = send_to(router.clone(), URL, "pull_request", None, &body, None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    let r = send_to(router.clone(), URL, "pull_request", None, &body, None).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.counted.calls("take_rate_token"), 0, "no database bucket");
    a.clock.advance(time::Duration::seconds(1));
    let r = send_to(a.router(), URL, "pull_request", None, &body, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "refilled");
}
