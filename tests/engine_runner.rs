//! The delivery engine's loop against the GitHub stub: it runs whenever a GitHub credential
//! is configured, observes, projects into Axle's rows and runs the rules.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::engine::model::{ForgeKind, ForgeRepo};
use axle::delivery::engine::runner::{Engine, MIN_WAKE};
use axle::delivery::links::RepoRef;
use axle::domain::{Actor, DeliveryStage, SessionId, TaskId};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask};
use axle::store::{REPO_WORK, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::Duration;
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const RESET: &str = "2026-12-09T10:00:00Z";

struct Fx {
    stub: GithubStub,
    store: Arc<dyn Store>,
    _db: common::TempDb,
    raw: common::RawDb,
    clock: Arc<TestClock>,
    state: AppState,
    task_id: Option<TaskId>,
}

fn config(url: &str, env: &[(&str, &str)]) -> ServerConfig {
    let url = url.to_string();
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("ghp_t".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        other => env.iter().find(|(n, _)| n == other).map(|(_, v)| v.clone()),
    })
    .unwrap()
}

async fn fx(env: &[(&str, &str)], repos: &[&str]) -> Fx {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let raw = common::RawDb::sqlite(&db).await;
    let clock = Arc::new(TestClock::new(T0));
    let state = AppState::new(store.clone(), clock.clone(), config(&stub.url, env));
    let (tok, _) = state.auth.create("test").await.unwrap();
    let mut task_id = None;
    for (i, repo) in repos.iter().enumerate() {
        let key = format!("github.com/{repo}");
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some(key),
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
            .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
            .await
            .unwrap();
        if i == 0 {
            let t = state
                .tasks
                .create(
                    Caller::Agent(&owner),
                    NewTask {
                        project_id: project.id,
                        title: "t".into(),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
            task_id = Some(t.id);
            state.tasks.claim(&owner, t.id).await.unwrap();
            state
                .delivery
                .link_pr(
                    Caller::Agent(&owner),
                    t.id,
                    &format!("https://github.com/{repo}/pull/7"),
                )
                .await
                .unwrap();
        }
    }
    Fx {
        stub,
        store,
        _db: db,
        raw,
        clock,
        state,
        task_id,
    }
}

fn gql_pr(number: i64) -> Value {
    json!({
        "id": format!("PR_{number}"), "number": number, "title": "t", "state": "OPEN",
        "isDraft": false, "author": {"__typename": "User", "login": "octo"},
        "headRefName": "feat", "headRefOid": "aaa", "baseRefName": "main", "baseRefOid": "bbb",
        "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN"
    })
}

fn page(prs: Vec<Value>, remaining: i64) -> StubResponse {
    StubResponse::ok(json!({"data": {
        "rateLimit": {"cost": 1, "remaining": remaining, "resetAt": RESET},
        "repository": {"defaultBranchRef": {"name": "main"},
            "pullRequests": {"pageInfo": {"hasNextPage": false, "endCursor": "c"}, "nodes": prs}}}}))
}

fn key7(host: &str) -> axle::store::PrKey {
    ForgeRepo {
        forge: ForgeKind::Github,
        host: host.into(),
        path: "acme/web".into(),
    }
    .key(7)
}

fn host_of(f: &Fx) -> String {
    format!("127.0.0.1:{}", f.stub.url.rsplit(':').next().unwrap())
}

const TABLES: [&str; 3] = ["task_events", "messages", "engine_marks"];

async fn counts(raw: &common::RawDb) -> Vec<i64> {
    let mut v = vec![];
    for t in TABLES {
        v.push(raw.count(&format!("SELECT count(*) FROM {t}")).await);
    }
    v
}

#[tokio::test]
async fn engine_runs_whenever_github_is_configured() {
    let f = fx(&[], &["acme/web"]).await;
    assert!(Engine::from_state(&f.state).is_some());
    let mut off = f.state.clone();
    off.github = None;
    assert!(Engine::from_state(&off).is_none());
}

#[tokio::test]
async fn engine_tick_observes_projects_and_decides() {
    let f = fx(&[], &["acme/web"]).await;
    f.stub
        .on("POST", "/graphql", vec![page(vec![gql_pr(7)], 4999)]);
    f.stub.get(
        "/repos/acme/web/pulls/7/files?per_page=100&page=1",
        vec![StubResponse::ok(
            json!([{"filename": "a.rs", "status": "modified", "patch": "@@ x"}]),
        )],
    );
    f.stub.get(
        "/repos/acme/web/pulls/7",
        vec![StubResponse::ok(
            json!({"head": {"sha": "aaa"}, "base": {"ref": "main"}}),
        )],
    );
    f.stub.get(
        "/repos/acme/web/pulls?state=all&sort=updated&direction=desc&per_page=50",
        vec![StubResponse::ok(json!([]))],
    );
    let engine = Engine::from_state(&f.state).expect("engine on");
    let before = counts(&f.raw).await;
    assert_eq!(f.store.last_engine_pass().await.unwrap(), None);
    let r = engine.tick_once(true).await;
    assert_eq!((r.enqueued, r.finished, r.failed), (1, 1, 0));
    // The reconcile pass is stored, so other replicas' Health tabs see it.
    assert!(f.store.last_engine_pass().await.unwrap().is_some());
    // The linked PR #7 went through the rules: one decision per rule.
    assert_eq!(r.decided, 1);
    assert_eq!(
        f.raw.count("SELECT count(*) FROM engine_actions").await,
        // This fixture ends at Merged, so Released and Deployed are inapplicable.
        (axle::delivery::engine::owners::BUILTIN_RULES.len() - 2) as i64
    );
    assert!(
        f.store
            .pr_snapshot(&key7(&host_of(&f)))
            .await
            .unwrap()
            .is_some()
    );
    let reqs = f.stub.requests();
    for r in &reqs {
        let ok = (r.method == "POST" && r.path_and_query.starts_with("/graphql"))
            || (r.method == "GET"
                && (r.path_and_query.contains("/pulls/7/files")
                    || r.path_and_query == "/repos/acme/web/pulls/7"
                    || r.path_and_query.contains("/pulls?state=all")
                    // The repository pass's one stack list read.
                    || r.path_and_query == "/repos/acme/web/stacks?per_page=100&page=1"));
        assert!(ok, "unexpected request {} {}", r.method, r.path_and_query);
    }
    // The projector wrote the PR row from the snapshot.
    let row = f
        .store
        .delivery_in_flight()
        .await
        .unwrap()
        .into_iter()
        .find(|x| x.pr.number == Some(7))
        .unwrap();
    assert_eq!(row.pr.head_sha.as_deref(), Some("aaa"));
    assert_eq!(row.pr.mergeable.as_deref(), Some("clean"));
    // Nothing was due on a clean open PR: no note, and the only mark is the head's patch
    // hash (`review_round.patch`, what a later rebase-only head is compared with); the only
    // event is the projector's record of the PR's changed files.
    let after = counts(&f.raw).await;
    assert_eq!((after[1], after[2]), (before[1], before[2] + 1));
    assert_eq!(
        f.raw
            .count("SELECT count(*) FROM engine_marks WHERE rule LIKE 'review_round.patch%'")
            .await,
        1
    );
    let kinds = f
        .raw
        .count("SELECT count(*) FROM task_events WHERE kind <> 'pr_paths'")
        .await;
    assert_eq!(kinds, before[0], "only a pr_paths event is new");
    let work = f
        .store
        .engine_work(
            &ForgeRepo {
                forge: ForgeKind::Github,
                host: host_of(&f),
                path: "acme/web".into(),
            }
            .key(REPO_WORK),
        )
        .await
        .unwrap();
    assert!(work.is_none());
}

#[tokio::test]
async fn nudge_enqueues_without_reconcile() {
    let f = fx(&[], &["acme/web"]).await;
    // PR 7 is open, so no one-by-one read of the linked PR follows the repo read.
    f.stub
        .on("POST", "/graphql", vec![page(vec![gql_pr(7)], 4999)]);
    f.stub.get(
        "/repos/acme/web/pulls/7/files?per_page=100&page=1",
        vec![StubResponse::ok(json!([]))],
    );
    f.stub.get(
        "/repos/acme/web/pulls/7",
        vec![StubResponse::ok(
            json!({"head": {"sha": "aaa"}, "base": {"ref": "main"}}),
        )],
    );
    let engine = Engine::from_state(&f.state).unwrap();
    let posts = |f: &Fx| {
        f.stub
            .requests()
            .iter()
            .filter(|r| r.method == "POST")
            .count()
    };
    f.state
        .engine_handle
        .as_ref()
        .unwrap()
        .nudge(RepoRef::parse("acme/web").unwrap());
    engine.tick_once(false).await;
    assert_eq!(posts(&f), 1);
    engine.tick_once(false).await;
    assert_eq!(posts(&f), 1);
    // Only a reconcile records a pass.
    assert_eq!(f.store.last_engine_pass().await.unwrap(), None);
}

#[tokio::test]
async fn engine_respects_budget_share() {
    let f = fx(&[], &["acme/web", "acme/api", "acme/cli"]).await;
    f.stub.on("POST", "/graphql", vec![page(vec![], 10)]);
    // `delivery.github_budget_percent` at 20: 2 of the 10 left in the window.
    axle::service::settings::set(
        &*f.state.store,
        T0,
        axle::settings::SettingScope::User,
        "delivery.github_budget_percent",
        &json!(20),
    )
    .await
    .unwrap();
    let engine = Engine::from_state(&f.state).unwrap();
    let r = engine.tick_once(true).await;
    // Reconcile work stops at 75 % of the share of 2; the linked PR's queued item (a rule's
    // read) may use the rest, so which of them gets capped depends on the order of reads.
    assert_eq!(r.enqueued, 3);
    assert!(r.failed >= 1 && r.finished >= 1, "{r:?}");
    let mut capped = 0;
    for p in ["acme/web", "acme/api", "acme/cli"] {
        let key = ForgeRepo {
            forge: ForgeKind::Github,
            host: host_of(&f),
            path: p.into(),
        }
        .key(REPO_WORK);
        if let Some(w) = f.store.engine_work(&key).await.unwrap() {
            assert_eq!(w.last_error_class.as_deref(), Some("budget_capped"));
            assert_eq!(
                w.not_before,
                datetime!(2026-12-09 10:00 UTC),
                "not_before is resetAt"
            );
            capped += 1;
        }
    }
    assert_eq!(capped, r.failed);
}

#[tokio::test]
async fn a_budget_share_change_applies_mid_run() {
    let f = fx(&[], &["acme/web", "acme/api", "acme/cli"]).await;
    f.stub.on("POST", "/graphql", vec![page(vec![], 10)]);
    let engine = Engine::from_state(&f.state).unwrap();
    let r = engine.tick_once(true).await;
    assert_eq!((r.enqueued, r.finished, r.failed), (3, 3, 0));
    let v = f.state.engine.view().unwrap();
    let setting = v.budgets[0].setting.clone().unwrap();
    assert_eq!(
        (setting.percent, setting.source),
        (60, axle::delivery::engine::budget::PercentSource::Default)
    );
    axle::service::settings::set(
        &*f.state.store,
        T0,
        axle::settings::SettingScope::User,
        "delivery.github_budget_percent",
        &json!(20),
    )
    .await
    .unwrap();
    let r = engine.tick_once(true).await;
    assert_eq!(
        (r.enqueued, r.finished, r.failed),
        (3, 0, 3),
        "20 % of 10 is already spent"
    );
    let v = f.state.engine.view().unwrap();
    let setting = v.budgets[0].setting.clone().unwrap();
    assert_eq!(
        (setting.percent, setting.source),
        (20, axle::delivery::engine::budget::PercentSource::Workspace)
    );
}

#[tokio::test]
async fn prune_once_uses_retention() {
    let f = fx(&[], &["acme/web"]).await;
    f.stub
        .on("POST", "/graphql", vec![page(vec![gql_pr(7)], 4999)]);
    f.stub.get(
        "/repos/acme/web/pulls/7/files?per_page=100&page=1",
        vec![StubResponse::ok(json!([]))],
    );
    f.stub.get(
        "/repos/acme/web/pulls/7",
        vec![StubResponse::ok(
            json!({"head": {"sha": "aaa"}, "base": {"ref": "main"}}),
        )],
    );
    let engine = Engine::from_state(&f.state).unwrap();
    engine.tick_once(true).await;
    assert_eq!(engine.prune_once().await.unwrap().snapshots, 0);
    f.clock.advance(Duration::days(40));
    let pruned = engine.prune_once().await.unwrap();
    assert_eq!(pruned.snapshots, 1);
    assert_eq!(
        pruned.observations, 1,
        "the observe log ages out with the rest"
    );

    let g = fx(&[("AXL_ENGINE_LOG_RETENTION_DAYS", "0")], &["acme/web"]).await;
    g.stub
        .on("POST", "/graphql", vec![page(vec![gql_pr(7)], 4999)]);
    g.stub.get(
        "/repos/acme/web/pulls/7/files?per_page=100&page=1",
        vec![StubResponse::ok(json!([]))],
    );
    g.stub.get(
        "/repos/acme/web/pulls/7",
        vec![StubResponse::ok(
            json!({"head": {"sha": "aaa"}, "base": {"ref": "main"}}),
        )],
    );
    let e = Engine::from_state(&g.state).unwrap();
    e.tick_once(true).await;
    g.clock.advance(Duration::days(400));
    assert_eq!(e.prune_once().await.unwrap().snapshots, 0);
}

#[tokio::test]
async fn a_queued_retry_wakes_the_loop_before_the_reconcile() {
    let f = fx(&[], &["acme/web"]).await;
    let engine = Engine::from_state(&f.state).unwrap();
    let interval = std::time::Duration::from_secs(600);
    let key = ForgeRepo {
        forge: ForgeKind::Github,
        host: host_of(&f),
        path: "acme/web".into(),
    }
    .key(REPO_WORK);

    // The fixture's claim and PR link nudged the engine for the repo (due now); run that
    // nudge so the queue starts empty.
    assert!(f.store.engine_work(&key).await.unwrap().is_some());
    assert_eq!(engine.next_wake_in(interval).await, MIN_WAKE);
    f.stub.on("POST", "/graphql", vec![page(vec![], 4999)]);
    let r = engine.tick_once(false).await;
    assert_eq!((r.finished, r.failed), (1, 0));
    assert_eq!(
        engine.next_wake_in(interval).await,
        interval,
        "an empty queue waits for the reconcile"
    );

    // The read fails: the repo item is queued again with a backoff.
    f.stub
        .on("POST", "/graphql", vec![StubResponse::json(502, json!({}))]);
    let r = engine.tick_once(true).await;
    assert_eq!((r.enqueued, r.failed), (1, 1));
    let retry_at = f.store.engine_work(&key).await.unwrap().unwrap().not_before;
    let backoff = std::time::Duration::try_from(retry_at - T0).unwrap();
    assert!(backoff < interval, "backoff {backoff:?}");
    assert_eq!(engine.next_wake_in(interval).await, backoff.max(MIN_WAKE));

    // Once due, the wait is the floor, and the next tick runs the retry.
    f.clock.advance(retry_at - T0);
    assert_eq!(engine.next_wake_in(interval).await, MIN_WAKE);
    f.stub.on("POST", "/graphql", vec![page(vec![], 4999)]);
    let r = engine.tick_once(false).await;
    assert_eq!((r.finished, r.failed), (1, 0));
    assert_eq!(f.store.engine_work(&key).await.unwrap(), None);
    assert_eq!(engine.next_wake_in(interval).await, interval);
}

#[tokio::test]
async fn engine_reconciles_fast_without_webhooks() {
    let f = fx(&[("AXL_ENGINE_RECONCILE_SECS", "600")], &["acme/web"]).await;
    let engine = Engine::from_state(&f.state).unwrap();
    // AXL_GITHUB_POLL_SECS defaults to 90.
    assert_eq!(
        engine.reconcile_every().await,
        std::time::Duration::from_secs(90)
    );
}

#[tokio::test]
async fn bus_nudge_reaches_the_delivery_engine() {
    let f = fx(&[("AXL_ENGINE_RECONCILE_SECS", "3600")], &["acme/web"]).await;
    let engine = Arc::new(Engine::from_state(&f.state).unwrap());
    let shutdown = axle::http::Shutdown::new();
    let runner = tokio::spawn(engine.clone().run(shutdown.clone()));

    f.state
        .bus
        .nudge_engine(
            &host_of(&f),
            &RepoRef::parse("acme/web").unwrap(),
            axle::store::WorkOrigin::Manual,
        )
        .await
        .unwrap();

    let key = ForgeRepo {
        forge: ForgeKind::Github,
        host: host_of(&f),
        path: "acme/web".into(),
    }
    .key(REPO_WORK);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if f.store.engine_work(&key).await.unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the bus nudge enqueues work on this engine replica");

    shutdown.trigger();
    runner.await.unwrap();
}

#[tokio::test]
async fn untracked_project_nudges_nothing() {
    let f = fx(&[], &[]).await;
    let mut events = f.state.bus.subscribe();
    f.state
        .bus
        .nudge_engine(
            &host_of(&f),
            &RepoRef::parse("other/repo").unwrap(),
            axle::store::WorkOrigin::Manual,
        )
        .await
        .unwrap();

    let key = ForgeRepo {
        forge: ForgeKind::Github,
        host: host_of(&f),
        path: "other/repo".into(),
    }
    .key(REPO_WORK);
    assert!(f.store.engine_work(&key).await.unwrap().is_none());
    assert!(!matches!(
        events.try_recv(),
        Ok(axle::events::Event::EngineNudge { .. })
    ));
}

#[tokio::test]
async fn unlink_nudges_remaining_repo() {
    use axle::domain::PrLinkedBy;
    use axle::store::{LinkPrRequest, NewTaskPr};

    let f = fx(&[], &["acme/web"]).await;
    let task = f
        .task_id
        .expect("fixture creates a task for its first repo");
    let configured_host = host_of(&f);
    assert_ne!(configured_host, "github.com");
    let key = ForgeRepo {
        forge: ForgeKind::Github,
        host: configured_host,
        path: "acme/web".into(),
    }
    .key(REPO_WORK);
    // Linking the fixture's first PR already nudges its repo. A later unlink must refresh
    // that existing queue row so it rechecks the remaining PR immediately.
    let linked_work = f.store.engine_work(&key).await.unwrap().unwrap();
    f.store
        .link_pr(&LinkPrRequest {
            task,
            pr: NewTaskPr {
                repo: "acme/web".into(),
                number: Some(8),
                url: "https://github.com/acme/web/pull/8".into(),
                linked_by: PrLinkedBy::Human,
                project_id: None,
            },
            actor: Actor::Human,
            token: None,
            now: T0,
        })
        .await
        .unwrap();
    let linked_again = f.store.engine_work(&key).await.unwrap().unwrap();
    f.clock.advance(Duration::seconds(1));
    f.state
        .delivery
        .unlink_pr(
            task,
            Some("https://github.com/acme/web/pull/8"),
            Actor::Human,
            None,
        )
        .await
        .unwrap();
    assert_eq!(f.store.task_prs(&[task]).await.unwrap().len(), 1);
    let unlinked_work = f.store.engine_work(&key).await.unwrap().unwrap();
    assert_eq!(unlinked_work.reason, axle::store::WorkReason::Nudge);
    assert!(unlinked_work.updated_at > linked_again.updated_at);
    assert!(linked_again.updated_at >= linked_work.updated_at);
    assert!(
        f.store
            .engine_work(&key7("github.com"))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn engine_slows_once_webhooks_healthy() {
    use axle::store::{WebhookOutcome, WebhookRecord};
    let f = fx(&[("AXL_ENGINE_RECONCILE_SECS", "600")], &["acme/web"]).await;
    let engine = Engine::from_state(&f.state).unwrap();
    let record = |outcome, now| {
        let store = f.store.clone();
        async move {
            store
                .record_webhook(&WebhookRecord {
                    forge: "github",
                    host: "github.com",
                    source: "1",
                    event: Some("ping"),
                    outcome,
                    now,
                })
                .await
                .unwrap()
        }
    };
    record(WebhookOutcome::Ignored, T0).await;
    assert_eq!(
        engine.reconcile_every().await,
        std::time::Duration::from_secs(600)
    );
    // A bad signature after the last good delivery: not healthy, fast again.
    record(WebhookOutcome::BadSignature, T0 + Duration::minutes(1)).await;
    f.clock.advance(Duration::minutes(2));
    assert_eq!(
        engine.reconcile_every().await,
        std::time::Duration::from_secs(90)
    );
    // A good delivery, then a day of silence: not healthy.
    record(WebhookOutcome::Accepted, T0 + Duration::minutes(3)).await;
    assert_eq!(
        engine.reconcile_every().await,
        std::time::Duration::from_secs(600)
    );
    f.clock.advance(Duration::hours(25));
    assert_eq!(
        engine.reconcile_every().await,
        std::time::Duration::from_secs(90)
    );
}

#[tokio::test]
async fn prune_once_drops_old_webhook_rows() {
    use axle::service::forge_webhooks::prune_once;
    use axle::store::{WebhookOutcome, WebhookRecord};
    let f = fx(&[], &["acme/web"]).await;
    f.store
        .claim_webhook_delivery("github", "github.com", "d", T0)
        .await
        .unwrap();
    f.store
        .record_webhook(&WebhookRecord {
            forge: "github",
            host: "github.com",
            source: "1",
            event: None,
            outcome: WebhookOutcome::Accepted,
            now: T0,
        })
        .await
        .unwrap();
    assert_eq!(
        prune_once(&*f.store, T0 + Duration::days(29), 30)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        prune_once(&*f.store, T0 + Duration::days(400), 0)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        prune_once(&*f.store, T0 + Duration::days(32), 30)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn engine_attaches_runtime_and_notes_reconcile() {
    use axle::delivery::engine::status::ReconcileMark;
    let f = fx(&[], &["acme/web"]).await;
    assert!(f.state.engine.view().is_none());
    f.stub
        .on("POST", "/graphql", vec![page(vec![gql_pr(7)], 1000)]);
    f.stub.get(
        "/repos/acme/web/pulls/7/files?per_page=100&page=1",
        vec![StubResponse::ok(json!([]))],
    );
    f.stub.get(
        "/repos/acme/web/pulls/7",
        vec![StubResponse::ok(
            json!({"head": {"sha": "aaa"}, "base": {"ref": "main"}}),
        )],
    );
    let engine = Engine::from_state(&f.state).unwrap();
    let v = f.state.engine.view().expect("attached");
    assert_eq!(v.started_at, T0);
    assert_eq!(v.last_reconcile, None);
    assert!(v.budgets.is_empty(), "no lane before the first request");
    engine.tick_once(true).await;
    let v = f.state.engine.view().unwrap();
    assert_eq!(v.last_reconcile, Some(ReconcileMark { at: T0, repos: 1 }));
    assert_eq!(v.budgets.len(), 1);
    let b = &v.budgets[0];
    assert_eq!(b.credential, "env:AXL_GITHUB_TOKEN");
    assert!(!format!("{b:?}").contains("ghp_t"), "never token text");
    let g = b.shares.iter().find(|s| s.api == "graphql").unwrap();
    assert_eq!(
        (g.window_start, g.share, g.reserved),
        (Some(1000), Some(600), 0),
        "the default 60 % share"
    );
    // The window starts from the remaining GitHub reported after the first answer, so
    // that answer's cost is already outside it.
    assert!(g.spent < 600);
    assert_eq!(b.backoff, None);
}

#[tokio::test]
async fn no_credential_leaves_runtime_detached() {
    let f = fx(&[], &["acme/web"]).await;
    let mut off = f.state.clone();
    off.github = None;
    assert!(Engine::from_state(&off).is_none());
    assert!(f.state.engine.view().is_none());
}

#[tokio::test]
async fn engine_tick_emits_one_activity_event() {
    let f = fx(&[], &["acme/web"]).await;
    f.stub
        .on("POST", "/graphql", vec![page(vec![gql_pr(7)], 4999)]);
    f.stub.get(
        "/repos/acme/web/pulls/7/files?per_page=100&page=1",
        vec![StubResponse::ok(json!([]))],
    );
    f.stub.get(
        "/repos/acme/web/pulls/7",
        vec![StubResponse::ok(
            json!({"head": {"sha": "aaa"}, "base": {"ref": "main"}}),
        )],
    );
    let engine = Engine::from_state(&f.state).unwrap();
    let mut rx = f.state.bus.subscribe();
    engine.tick_once(true).await;
    let mut seen = vec![];
    while let Ok(e) = rx.try_recv() {
        if let axle::events::Event::EngineActivity { .. } = e {
            seen.push(e);
        }
    }
    assert_eq!(
        seen,
        vec![axle::events::Event::EngineActivity {
            enqueued: 1,
            finished: 1,
            failed: 0
        }]
    );
    engine.tick_once(false).await;
    assert!(rx.try_recv().is_err(), "an idle tick sends nothing");
}

/// Under a capped share, reconcile work stops at its 75 % while a webhook's item still runs
/// on the rest: the webhook item finishes, the reconcile items wait for the reset.
#[tokio::test]
async fn a_webhook_item_runs_on_the_reserve_reconcile_cannot_use() {
    use axle::store::{ObserveOutcome, WorkOrigin};
    let f = fx(&[], &["acme/web", "acme/api", "acme/cli"]).await;
    f.stub.on("POST", "/graphql", vec![page(vec![], 10)]);
    let engine = Engine::from_state(&f.state).unwrap();
    let web = ForgeRepo {
        forge: ForgeKind::Github,
        host: host_of(&f),
        path: "acme/web".into(),
    };
    // Linking PR 7 queued acme/web (a task change: rule): its read opens the window, and
    // the linked PR's one-by-one read spends one unit, on the whole share.
    let r = engine.tick_once(false).await;
    assert_eq!((r.finished, r.failed), (1, 0));
    let spent = |f: &Fx| f.state.engine.view().unwrap().budgets[0].shares[0].clone();
    assert_eq!((spent(&f).spent, spent(&f).spent_background), (1, 0));
    // A reconcile item alone spends one more, in the background.
    f.store
        .enqueue_engine_work(&axle::store::NewEngineWork {
            key: &ForgeRepo {
                path: "acme/api".into(),
                ..web.clone()
            }
            .key(REPO_WORK),
            reason: axle::store::WorkReason::Reconcile,
            origin: WorkOrigin::Reconcile,
            origin_detail: None,
            not_before: T0,
            now: T0,
        })
        .await
        .unwrap();
    let r = engine.tick_once(false).await;
    assert_eq!((r.finished, r.failed), (1, 0));
    assert_eq!((spent(&f).spent, spent(&f).spent_background), (2, 1));
    // 30 % of 10 is a share of 3: reconcile stops at the 2 already spent.
    axle::service::settings::set(
        &*f.state.store,
        T0,
        axle::settings::SettingScope::User,
        "delivery.github_budget_percent",
        &json!(30),
    )
    .await
    .unwrap();
    f.clock.advance(Duration::minutes(1));
    axle::delivery::engine::hints::enqueue_hints(
        &*f.store,
        &web,
        &[axle::delivery::engine::webhook::WebhookHint::Pr(7)],
        Some("pull_request delivery d1"),
        axle::clock::Clock::now(&*f.clock),
    )
    .await
    .unwrap();
    // The webhook's PR item and the three repositories' reconcile items are due.
    let r = engine.tick_once(true).await;
    assert_eq!((r.finished, r.failed), (1, 3));
    assert_eq!(spent(&f).spent, 3, "the webhook item spent the reserve");
    assert!(
        f.store.engine_work(&web.key(7)).await.unwrap().is_none(),
        "finished"
    );
    for o in f.store.latest_engine_observations().await.unwrap() {
        let src = o.source.expect("recorded");
        assert_eq!(o.outcome, ObserveOutcome::Failed);
        assert_eq!(o.error_class.as_deref(), Some("budget_capped"));
        assert_eq!(src.origin, WorkOrigin::Reconcile);
    }
    assert_eq!(
        f.raw
            .count(
                "SELECT count(*) FROM engine_observations WHERE number = 7 AND outcome = 'ok' \
                 AND origin = 'webhook' AND origin_detail = 'pull_request delivery d1' \
                 AND reads = 'graphql'"
            )
            .await,
        1
    );
}

/// Every tick runs the auto-merge follow-up guard before the rules: one whose every
/// observation job fails (a failed job keeps what it read before the error, which may be
/// the follow-up that crosses the threshold), and one with nothing to observe after the
/// owner switches the guard from `warn` to `pause`.
#[tokio::test]
async fn every_tick_runs_the_merge_guard() {
    use axle::delivery::followups::revert_marks;
    use axle::service::delivery::merge_guard::STATE_KEY;
    use axle::settings::{Effective, SettingScope};
    use axle::store::DeliveryMergeWrite;

    let f = fx(&[], &["acme/web"]).await;
    let mut d = f.store.list_project_delivery().await.unwrap().remove(0);
    d.repo = Some("acme/web".into());
    f.store.set_project_delivery(&d, None, None).await.unwrap();
    let scope = SettingScope::Project(d.project_id);
    for (key, value) in [
        ("delivery.auto_merge", json!("on")),
        ("delivery.auto_merge_guard", json!("warn")),
    ] {
        f.store
            .put_setting(scope, key, Some(&value), "human", T0)
            .await
            .unwrap();
    }
    // 20 merges, 5 of them fixed forward: 250 per 1,000, over the default threshold.
    for n in 1..=20i64 {
        let (title, file, at) = match n {
            1..=15 => (format!("feat: {n}"), format!("f{n}.rs"), Duration::days(20)),
            _ => (
                format!("fix: {n}"),
                format!("f{}.rs", n - 15),
                Duration::days(18),
            ),
        };
        // Each fix names the merge it fixes, so it is a linked fix-forward.
        let body = (n > 15).then(|| format!("Fixes #{}", n - 15));
        let revert = revert_marks(&title, body.as_deref(), "acme/web");
        f.store
            .record_delivery_merge(&DeliveryMergeWrite {
                repo: "acme/web",
                number: n,
                title: &title,
                merge_sha: Some(&format!("{n:0>8}deadbeef")),
                merged_at: T0 - at + Duration::hours(n),
                merged_by: None,
                is_release: false,
                revert: &revert,
                body_read: body.is_some(),
                files: &[file],
                hunks: None,
                base_hunks: None,
                observed_at: None,
                additions: None,
                deletions: None,
                opened_at: None,
            })
            .await
            .unwrap();
    }

    // The fixture's nudge is due; its repo read fails.
    f.stub
        .on("POST", "/graphql", vec![StubResponse::json(502, json!({}))]);
    let engine = Engine::from_state(&f.state).unwrap();
    let r = engine.tick_once(false).await;
    assert_eq!((r.finished, r.failed), (0, 1));
    let rows = f.store.list_settings(scope).await.unwrap();
    assert!(
        rows.iter().any(|r| r.key == STATE_KEY),
        "the guard ran and warned"
    );
    let paused = || async {
        let user = f.store.list_settings(SettingScope::User).await.unwrap();
        Effective::resolve(&user, None).auto_merge_paused()
    };
    assert!(!paused().await);

    // The owner switches it to pause; the retry is not due, so nothing is drained.
    f.store
        .put_setting(
            scope,
            "delivery.auto_merge_guard",
            Some(&json!("pause")),
            "human",
            T0,
        )
        .await
        .unwrap();
    let r = engine.tick_once(false).await;
    assert_eq!((r.finished, r.failed), (0, 0));
    assert!(paused().await, "the guard ran and paused auto-merge");
}
