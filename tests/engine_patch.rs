//! Webhook patches end to end: a `pull_request` payload patches the stored snapshot with no
//! forge read, the rules act on it, a later full read keeps or judges it, and the drift
//! counters count it.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::delivery::engine::github::webhook::parse;
use axle::delivery::engine::model::{CrState, ForgeKind, ForgeRepo, PrSnapshot, SnapField};
use axle::delivery::engine::patch::{WebhookPatch, apply_facts};
use axle::delivery::engine::project::Projector;
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::runner::Engine;
use axle::domain::{DeliveryStage, SessionId, TaskId};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask};
use axle::store::{PatchDriftWrite, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::{date, datetime};

const T0: time::OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const RESET: &str = "2026-12-09T10:00:00Z";

struct Fx {
    stub: GithubStub,
    store: Arc<dyn Store>,
    _db: common::TempDb,
    clock: Arc<TestClock>,
    state: AppState,
    task: TaskId,
}

async fn fx() -> Fx {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("ghp_t".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let (tok, _) = state.auth.create("test").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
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
    state.tasks.claim(&owner, t.id).await.unwrap();
    state
        .delivery
        .link_pr(
            Caller::Agent(&owner),
            t.id,
            "https://github.com/acme/web/pull/7",
        )
        .await
        .unwrap();
    Fx {
        stub,
        store,
        _db: db,
        clock,
        state,
        task: t.id,
    }
}

fn gql_pr(updated: &str) -> Value {
    json!({
        "id": "PR_7", "number": 7, "title": "t", "state": "OPEN",
        "isDraft": false, "author": {"__typename": "User", "login": "octo"},
        "headRefName": "feat", "headRefOid": "aaa", "baseRefName": "main", "baseRefOid": "bbb",
        "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "updatedAt": updated
    })
}

fn page(prs: Vec<Value>) -> StubResponse {
    StubResponse::ok(json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4999, "resetAt": RESET},
        "repository": {"defaultBranchRef": {"name": "main"},
            "pullRequests": {"pageInfo": {"hasNextPage": false, "endCursor": "c"}, "nodes": prs}}}}))
}

/// The stubs one repository pass reads, with PR #7 open at `updated`.
fn stub_repo_pass(f: &Fx, updated: &str) {
    f.stub
        .on("POST", "/graphql", vec![page(vec![gql_pr(updated)])]);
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
}

fn repo(f: &Fx) -> ForgeRepo {
    ForgeRepo {
        forge: ForgeKind::Github,
        host: format!("127.0.0.1:{}", f.stub.url.rsplit(':').next().unwrap()),
        path: "acme/web".into(),
    }
}

fn pr_event(action: &str, merged: bool, updated: &str, head: &str) -> Value {
    json!({
        "action": action, "number": 7,
        "repository": {"full_name": "acme/web"},
        "pull_request": {
            "number": 7, "state": if action == "closed" { "closed" } else { "open" },
            "merged": merged, "merged_at": if merged { json!(updated) } else { Value::Null },
            "merge_commit_sha": "m1", "draft": false, "updated_at": updated,
            "head": {"ref": "feat", "sha": head}, "base": {"ref": "main", "sha": "bbb"}
        }
    })
}

/// Parses `body` as a `pull_request` delivery and applies its facts, as the webhook handler
/// does after the delivery claim. The PRs it settled.
async fn deliver(f: &Fx, id: &str, body: &Value) -> Vec<i64> {
    let r = repo(f);
    let d = parse("pull_request", &serde_json::to_vec(body).unwrap(), &r.host).unwrap();
    let projector = Projector::new(f.state.delivery.clone(), Arc::new(Codex));
    let report = apply_facts(
        &*f.store,
        Some(&projector),
        &WebhookPatch {
            repo: &r,
            event: &d.event,
            delivery: Some(id),
            received_at: f.clock.now(),
        },
        &d.facts,
    )
    .await
    .unwrap();
    report.settled.into_iter().collect()
}

async fn stored(f: &Fx) -> PrSnapshot {
    let row = f.store.pr_snapshot(&repo(f).key(7)).await.unwrap().unwrap();
    PrSnapshot::from_stored(&row).unwrap()
}

#[tokio::test]
async fn a_merged_webhook_moves_the_stage_with_no_forge_request() {
    let f = fx().await;
    stub_repo_pass(&f, "2026-12-09T08:00:00Z");
    let engine = Engine::from_state(&f.state).expect("engine on");
    let r = engine.tick_once(true).await;
    assert_eq!((r.finished, r.failed), (1, 0));
    let before = f.stub.requests().len();

    f.clock.advance(time::Duration::minutes(1));
    let settled = deliver(
        &f,
        "d1",
        &pr_event("closed", true, "2026-12-09T09:00:30Z", "aaa"),
    )
    .await;
    assert_eq!(settled, vec![7], "a merge needs no read");
    let s = stored(&f).await;
    assert_eq!(s.change.state, CrState::Merged);
    assert!(s.stale.is_empty());
    assert_eq!(s.patches.len(), 1);

    f.clock.advance(time::Duration::seconds(5));
    engine.tick_once(false).await;
    let task = f.store.get_task(f.task).await.unwrap().unwrap();
    assert_eq!(task.delivery_stage, Some(DeliveryStage::Merged));
    assert_eq!(f.stub.requests().len(), before, "no forge request");
    // The decision says it ran on a webhook patch.
    let actions = f
        .store
        .list_engine_actions(&axle::store::EngineActionFilter {
            number: Some(7),
            rule: Some("stage_merged".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let src = actions[0].source.as_ref().expect("a source");
    assert_eq!(src.origin.as_str(), "webhook");
    assert!(src.reads.contains(&axle::store::ReadPath::Patch));

    // The same delivery again (a redelivery after a failure) changes nothing, but keeps its
    // read: the first attempt may not have finished its side effects.
    let rev = f
        .store
        .pr_snapshot(&repo(&f).key(7))
        .await
        .unwrap()
        .unwrap()
        .revision;
    assert!(
        deliver(
            &f,
            "d1",
            &pr_event("closed", true, "2026-12-09T09:00:30Z", "aaa")
        )
        .await
        .is_empty()
    );
    // Another delivery saying the same is settled.
    assert_eq!(
        deliver(
            &f,
            "d9",
            &pr_event("closed", true, "2026-12-09T09:00:30Z", "aaa")
        )
        .await,
        vec![7]
    );
    assert_eq!(
        f.store
            .pr_snapshot(&repo(&f).key(7))
            .await
            .unwrap()
            .unwrap()
            .revision,
        rev
    );
    // Drift: one State patch from pull_request today.
    let drift = f.store.patch_drift(date!(2026 - 12 - 09)).await.unwrap();
    assert_eq!(drift.len(), 1);
    assert_eq!((drift[0].field.as_str(), drift[0].patched), ("state", 1));
}

#[tokio::test]
async fn out_of_order_tie_and_other_head() {
    let f = fx().await;
    stub_repo_pass(&f, "2026-12-09T08:00:00Z");
    let engine = Engine::from_state(&f.state).expect("engine on");
    engine.tick_once(true).await;

    // Older than the snapshot: ignored, and settled (the snapshot already knows better).
    assert_eq!(
        deliver(
            &f,
            "old",
            &pr_event("closed", false, "2026-12-09T07:00:00Z", "aaa")
        )
        .await,
        vec![7]
    );
    assert_eq!(stored(&f).await.change.state, CrState::Open);
    // Same second, another value: stale, and the hint reads it.
    assert!(
        deliver(
            &f,
            "tie",
            &pr_event("closed", false, "2026-12-09T08:00:00Z", "aaa")
        )
        .await
        .is_empty()
    );
    let s = stored(&f).await;
    assert_eq!(s.change.state, CrState::Open);
    assert!(s.stale.contains(SnapField::State));
    // A new head: written, and what it makes unknown is stale; the hint reads it.
    assert!(
        deliver(
            &f,
            "push",
            &pr_event("synchronize", false, "2026-12-09T08:30:00Z", "ccc")
        )
        .await
        .is_empty()
    );
    let s = stored(&f).await;
    assert_eq!(s.change.head_sha, "ccc");
    assert!(s.stale.contains(SnapField::Checks) && s.stale.contains(SnapField::Commits));
    // The projector left the row at its old head: the full read restacks from it.
    let row = f
        .store
        .delivery_in_flight()
        .await
        .unwrap()
        .into_iter()
        .find(|x| x.pr.number == Some(7))
        .unwrap();
    assert_eq!(row.pr.head_sha.as_deref(), Some("aaa"));
}

#[tokio::test]
async fn a_read_started_before_a_patch_keeps_it_and_a_later_one_judges_it() {
    let f = fx().await;
    stub_repo_pass(&f, "2026-12-09T08:00:00Z");
    let engine = Engine::from_state(&f.state).expect("engine on");
    engine.tick_once(true).await;
    f.clock.advance(time::Duration::minutes(1));
    deliver(
        &f,
        "d1",
        &pr_event("closed", true, "2026-12-09T09:00:30Z", "aaa"),
    )
    .await;

    // A full read that started before the patch lands after it: it saw the PR open.
    let mut read = stored(&f).await;
    read.change.state = CrState::Open;
    read.change.merged_at = None;
    read.change.merge_commit_sha = None;
    read.change.updated_at = Some(datetime!(2026-12-09 8:00 UTC));
    read.read_started_at = Some(T0);
    read.taken_at = f.clock.now() + time::Duration::seconds(10);
    read.mark_full_read(T0);
    let mut stored_row = f
        .store
        .pr_snapshot(&repo(&f).key(7))
        .await
        .unwrap()
        .unwrap();
    let old = PrSnapshot::from_stored(&stored_row).unwrap();
    let judged = axle::delivery::engine::patch::rebase(&mut read, &old);
    assert!(judged.is_empty());
    assert_eq!(read.change.state, CrState::Merged, "the patch is kept");

    // A read that started after it confirms it, and drops it.
    let mut later = read.clone();
    later.read_started_at = Some(f.clock.now() + time::Duration::minutes(1));
    later.taken_at = f.clock.now() + time::Duration::minutes(1);
    later.mark_full_read(f.clock.now() + time::Duration::minutes(1));
    stored_row.snapshot = read.to_json();
    let judged = axle::delivery::engine::patch::rebase(
        &mut later,
        &PrSnapshot::from_stored(&stored_row).unwrap(),
    );
    assert_eq!(judged.len(), 1);
    assert!(judged[0].confirmed);
    assert!(later.patches.is_empty());
}

store_matrix!(
    patch_drift_counts_and_prunes,
    |store: Arc<dyn Store>| async move {
        let w = |day, patched, confirmed, corrected| PatchDriftWrite {
            day,
            field: "state",
            event: "pull_request",
            patched,
            confirmed,
            corrected,
        };
        store
            .record_patch_drift(&[w(date!(2026 - 12 - 08), 1, 0, 0)])
            .await
            .unwrap();
        store
            .record_patch_drift(&[
                w(date!(2026 - 12 - 09), 2, 0, 0),
                w(date!(2026 - 12 - 09), 0, 1, 1),
            ])
            .await
            .unwrap();
        store.record_patch_drift(&[]).await.unwrap();
        let rows = store.patch_drift(date!(2026 - 12 - 08)).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].day, date!(2026 - 12 - 09));
        assert_eq!(
            (rows[1].patched, rows[1].confirmed, rows[1].corrected),
            (2, 1, 1)
        );
        assert_eq!(
            store
                .patch_drift(date!(2026 - 12 - 09))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .prune_patch_drift(date!(2026 - 12 - 09))
                .await
                .unwrap(),
            1
        );
        let rows = store.patch_drift(date!(2026 - 12 - 01)).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].day, date!(2026 - 12 - 09));
    }
);

store_matrix!(
    insert_never_writes_over_a_row,
    |store: Arc<dyn Store>| async move {
        let key = ForgeRepo {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            path: "acme/web".into(),
        }
        .key(7);
        let write = |head: &'static str, snap: &'static Value, at| axle::store::SnapshotWrite {
            key: &key,
            head_sha: head,
            base_sha: "b",
            state: "open",
            draft: false,
            ci: "passing",
            merge_state: "clean",
            patch_hash: None,
            snapshot: snap,
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: at,
        };
        let a: &'static Value = Box::leak(Box::new(json!({ "n": 1 })));
        let b: &'static Value = Box::leak(Box::new(json!({ "n": 2 })));
        assert!(
            store
                .insert_pr_snapshot(&write("aaa", a, T0))
                .await
                .unwrap()
        );
        // A later read finds the row there: nothing written, the first row kept.
        assert!(
            !store
                .insert_pr_snapshot(&write("bbb", b, T0 + time::Duration::minutes(1)))
                .await
                .unwrap()
        );
        let row = store.pr_snapshot(&key).await.unwrap().unwrap();
        assert_eq!((row.head_sha.as_str(), row.revision), ("aaa", 0));
        assert_eq!(row.snapshot, json!({ "n": 1 }));
    }
);

/// A `check_run` for PR #7 at head `aaa`: check `name` in `status` / `conclusion`.
fn check_run(name: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({
        "repository": {"full_name": "acme/web"},
        "check_run": { "head_sha": "aaa", "name": name, "status": status,
            "conclusion": conclusion, "app": {"slug": "github-actions"},
            "pull_requests": [{ "number": 7 }] }
    })
}

/// `deliver` for any event, followed by the hints the handler enqueues for what it did not
/// settle.
async fn deliver_event(f: &Fx, event: &str, id: &str, body: &Value) {
    use axle::delivery::engine::hints::enqueue_hints;
    use axle::delivery::engine::webhook::{WebhookHint, WebhookKind};
    let r = repo(f);
    let d = parse(event, &serde_json::to_vec(body).unwrap(), &r.host).unwrap();
    let report = apply_facts(
        &*f.store,
        None,
        &WebhookPatch {
            repo: &r,
            event,
            delivery: Some(id),
            received_at: f.clock.now(),
        },
        &d.facts,
    )
    .await
    .unwrap();
    let WebhookKind::Hints { hints, .. } = d.kind else {
        panic!()
    };
    let hints: Vec<WebhookHint> = hints
        .into_iter()
        .filter(|h| !matches!(h, WebhookHint::Pr(n) if report.settled.contains(n)))
        .collect();
    enqueue_hints(&*f.store, &r, &hints, Some(id), f.clock.now())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_burst_of_check_runs_patches_each_and_reads_at_most_twice() {
    let f = fx().await;
    stub_repo_pass(&f, "2026-12-09T08:00:00Z");
    let engine = Engine::from_state(&f.state).expect("engine on");
    engine.tick_once(true).await;
    let graphql = |f: &Fx| {
        f.stub
            .requests()
            .iter()
            .filter(|r| r.path_and_query == "/graphql")
            .count()
    };
    let before = graphql(&f);
    f.clock.advance(time::Duration::minutes(1));
    for i in 0..20 {
        let (status, conclusion) = if i % 2 == 0 {
            ("in_progress", None)
        } else {
            ("completed", Some("success"))
        };
        deliver_event(
            &f,
            "check_run",
            &format!("c{i}"),
            &check_run(&format!("job{}", i / 2), status, conclusion),
        )
        .await;
    }
    let s = stored(&f).await;
    assert_eq!(s.checks.items.len(), 10, "one item per check");
    assert!(
        s.stale.contains(SnapField::Checks),
        "the rollup waits for a read"
    );
    let drift = f.store.patch_drift(date!(2026 - 12 - 09)).await.unwrap();
    let rollup = drift.iter().find(|d| d.field == "rollup").unwrap();
    assert_eq!((rollup.event.as_str(), rollup.patched), ("check_run", 20));
    f.clock.advance(time::Duration::seconds(5));
    engine.tick_once(false).await;
    f.clock.advance(time::Duration::minutes(1));
    engine.tick_once(false).await;
    let reads = graphql(&f) - before;
    assert!((1..=2).contains(&reads), "{reads} reads for 20 check runs");
}

#[tokio::test]
async fn a_check_patched_during_a_read_survives_it_and_the_rollup_is_judged_on_it() {
    use axle::delivery::engine::model::{CheckRollup, CheckState};
    use axle::delivery::engine::patch::{ReadStored, store_read};
    let f = fx().await;
    stub_repo_pass(&f, "2026-12-09T08:00:00Z");
    let engine = Engine::from_state(&f.state).expect("engine on");
    engine.tick_once(true).await;
    let base = stored(&f).await;
    assert!(base.checks.items.is_empty());
    let read_at = |s: &mut PrSnapshot, start: time::OffsetDateTime, end| {
        s.read_started_at = Some(start);
        s.taken_at = end;
        s.mark_full_read(start);
    };
    // A read starts, then `ci` passes (patched), then the read lands without it.
    let start = f.clock.now() + time::Duration::seconds(30);
    f.clock.advance(time::Duration::minutes(1));
    deliver_event(
        &f,
        "check_run",
        "c1",
        &check_run("ci", "completed", Some("success")),
    )
    .await;
    let mut early = base.clone();
    read_at(
        &mut early,
        start,
        f.clock.now() + time::Duration::minutes(1),
    );
    assert_eq!(
        store_read(&*f.store, &early, None, f.clock.now())
            .await
            .unwrap(),
        ReadStored::Stored
    );
    let s = stored(&f).await;
    assert_eq!(
        s.checks.items.len(),
        1,
        "the patched check survives the read"
    );
    assert_eq!(s.checks.items[0].state, CheckState::Passing);
    assert!(s.stale.contains(SnapField::Checks));
    // A later read finds `ci` passing: the rollup the patch implied is confirmed.
    let mut later = base.clone();
    later.checks.items = s.checks.items.clone();
    later.checks.rollup = CheckRollup::Passing;
    let at = f.clock.now() + time::Duration::minutes(3);
    read_at(&mut later, at, at);
    store_read(&*f.store, &later, None, at).await.unwrap();
    let drift = f.store.patch_drift(date!(2026 - 12 - 09)).await.unwrap();
    let rollup = drift.iter().find(|d| d.field == "rollup").unwrap();
    assert_eq!(
        (rollup.patched, rollup.confirmed, rollup.corrected),
        (1, 1, 0)
    );
    assert!(stored(&f).await.stale.is_empty());
}

#[tokio::test]
async fn a_check_patched_before_a_new_head_is_not_replayed_onto_it() {
    use axle::delivery::engine::patch::store_read;
    let f = fx().await;
    stub_repo_pass(&f, "2026-12-09T08:00:00Z");
    let engine = Engine::from_state(&f.state).expect("engine on");
    engine.tick_once(true).await;
    let base = stored(&f).await;
    // A read starts at head `aaa`; `ci` passes at `aaa`; a push moves the head to `ccc`.
    let start = f.clock.now() + time::Duration::seconds(30);
    f.clock.advance(time::Duration::minutes(1));
    deliver_event(
        &f,
        "check_run",
        "c1",
        &check_run("ci", "completed", Some("success")),
    )
    .await;
    f.clock.advance(time::Duration::seconds(10));
    deliver(
        &f,
        "push",
        &pr_event("synchronize", false, "2026-12-09T09:01:05Z", "ccc"),
    )
    .await;
    // The read lands, as it saw `aaa`.
    let mut early = base.clone();
    early.read_started_at = Some(start);
    early.taken_at = f.clock.now() + time::Duration::minutes(1);
    early.mark_full_read(start);
    store_read(&*f.store, &early, None, f.clock.now())
        .await
        .unwrap();
    let s = stored(&f).await;
    assert_eq!(s.change.head_sha, "ccc", "the push is kept");
    assert!(
        s.checks.items.is_empty(),
        "`aaa`'s check is not written onto `ccc`: {:?}",
        s.checks.items
    );
    assert!(s.stale.contains(SnapField::Checks));
}

#[tokio::test]
async fn checks_folded_out_of_the_history_stay_stale_and_the_rollup_is_not_judged() {
    use axle::delivery::engine::model::CheckRollup;
    use axle::delivery::engine::patch::store_read;
    let f = fx().await;
    stub_repo_pass(&f, "2026-12-09T08:00:00Z");
    let engine = Engine::from_state(&f.state).expect("engine on");
    engine.tick_once(true).await;
    let base = stored(&f).await;
    // A read starts; 25 checks pass while it runs: more than the history keeps.
    let start = f.clock.now() + time::Duration::seconds(30);
    f.clock.advance(time::Duration::minutes(1));
    for i in 0..25 {
        deliver_event(
            &f,
            "check_run",
            &format!("c{i}"),
            &check_run(&format!("job{i}"), "completed", Some("success")),
        )
        .await;
    }
    let s = stored(&f).await;
    assert_eq!(s.patches.len(), 20);
    assert!(s.patches.iter().any(|p| p.folded), "the fold is recorded");
    let mut early = base.clone();
    early.read_started_at = Some(start);
    early.taken_at = f.clock.now() + time::Duration::minutes(1);
    early.mark_full_read(start);
    store_read(&*f.store, &early, None, f.clock.now())
        .await
        .unwrap();
    let s = stored(&f).await;
    assert!(
        s.stale.contains(SnapField::Checks),
        "the replay is incomplete"
    );
    assert!(s.checks.items.len() < 25);
    // The next full read: the rollup is not judged on the incomplete set, and the
    // checks are fresh again.
    let mut later = base.clone();
    later.checks.rollup = CheckRollup::Passing;
    let at = f.clock.now() + time::Duration::minutes(3);
    later.read_started_at = Some(at);
    later.taken_at = at;
    later.mark_full_read(at);
    store_read(&*f.store, &later, None, at).await.unwrap();
    let drift = f.store.patch_drift(date!(2026 - 12 - 09)).await.unwrap();
    let rollup = drift.iter().find(|d| d.field == "rollup").unwrap();
    assert_eq!(
        (rollup.patched, rollup.confirmed, rollup.corrected),
        (25, 0, 0)
    );
    // The folded entry's checks are not judged (whose they are is lost); the other 19 are.
    let checks = drift.iter().find(|d| d.field == "checks").unwrap();
    assert_eq!(checks.confirmed + checks.corrected, 19);
    let s = stored(&f).await;
    assert!(s.stale.is_empty() && s.patches.is_empty());
}
