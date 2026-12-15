//! "Main is red": a live rule pass holds a CI-failing note and wake while every failing
//! check on the PR also fails on its repository's default branch, wakes as usual for a
//! failure main does not have, and nudges a held PR once when main is green again. One
//! repository's red main never holds another's PR.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::perform::ServicePerformer;
use axle::delivery::engine::registry::ActionHandlers;
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::domain::{DeliveryStage, MessageKind, SessionId, TaskId};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{PrKey, Store};
use serde_json::json;
use time::Duration;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const HEAD: &str = "aaaaaaaa1";

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    delivery: Arc<DeliveryService>,
}

/// One project per repository, each with a claimed task linked to `repo`'s PR #9 at `HEAD`.
async fn project(f: &Fx, repo: &str) -> TaskId {
    let tasks = TaskService::new(
        f.store.clone(),
        f.clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let owner = IdentityService::resolve(
        &*f.store,
        &*f.clock,
        IdentityInput {
            project_key: Some(format!("github.com/{repo}")),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*f.store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let p = owner.project.clone().unwrap();
    f.delivery
        .set_stages(&p, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: format!("work in {repo}"),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, t.id).await.unwrap();
    f.delivery
        .link_pr(
            Caller::Human,
            t.id,
            &format!("https://github.com/{repo}/pull/9"),
        )
        .await
        .unwrap();
    f.store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: repo.into(),
                number: 9,
                state: axle::domain::PrState::Open,
                title: "t".into(),
                head_ref: "feat".into(),
                head_sha: HEAD.into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            T0,
        )
        .await
        .unwrap();
    t.id
}

fn fx(store: Arc<dyn Store>) -> Fx {
    let clock = Arc::new(TestClock::new(T0));
    let delivery = Arc::new(DeliveryService::new(store.clone(), clock.clone()));
    Fx {
        store,
        clock,
        delivery,
    }
}

impl Fx {
    async fn notes(&self, task: TaskId, subject: &str) -> usize {
        self.store
            .task_thread(task)
            .await
            .unwrap()
            .iter()
            .filter(|m| m.kind == MessageKind::System && m.subject.as_deref() == Some(subject))
            .count()
    }

    fn pass(&self) -> RulePass {
        let performer = Arc::new(ServicePerformer::new(
            self.delivery.clone(),
            None,
            Arc::new(ActionHandlers::new()),
        ));
        let log: axle::delivery::engine::log::LogSink = Arc::new(|_| {});
        RulePass::new(
            self.store.clone(),
            self.clock.clone(),
            "github.com".into(),
            None,
            Arc::new(Codex),
            log,
        )
        .with_live(performer)
    }

    /// Stores `snap` as the engine's snapshot, taken now.
    async fn observe(&self, snap: &PrSnapshot) {
        let k = snap.key();
        let json = snap.to_json();
        self.store
            .upsert_pr_snapshot(&axle::store::SnapshotWrite {
                key: &k,
                head_sha: &snap.change.head_sha,
                base_sha: "base",
                state: "open",
                draft: false,
                ci: snap.checks.rollup.as_str(),
                merge_state: "clean",
                patch_hash: None,
                snapshot: &json,
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: self.clock.now(),
            })
            .await
            .unwrap();
    }

    async fn hold_marks(&self, repo: &str) -> usize {
        self.store
            .engine_marks(&PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: repo.into(),
                number: 9,
            })
            .await
            .unwrap()
            .iter()
            .filter(|m| m.detail.get("main_red").is_some())
            .count()
    }
}

/// A check list as the snapshot JSON writes it: `(name, state)`.
fn checks(rollup: &str, items: &[(&str, &str)]) -> serde_json::Value {
    let items: Vec<_> = items
        .iter()
        .map(
            |(n, s)| json!({"name": n, "source": null, "state": s, "required": false, "url": null}),
        )
        .collect();
    json!({"rollup": rollup, "complete": true, "items": items})
}

/// `repo`'s PR #9 at `HEAD`, failing `failing`, with main at `main_sha` showing `main`.
fn snapshot(repo: &str, failing: &[&str], main_sha: &str, main: serde_json::Value) -> PrSnapshot {
    let pr_checks: Vec<(&str, &str)> = failing.iter().map(|n| (*n, "failing")).collect();
    serde_json::from_value(json!({
        "repo": {"forge": "github", "host": "github.com", "path": repo},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat", "target_branch": "main", "default_branch": "main",
            "head_sha": HEAD, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": checks("failing", &pr_checks),
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN",
        "main": {"branch": "main", "sha": main_sha, "checks": main}
    }))
    .unwrap()
}

fn red() -> serde_json::Value {
    checks("failing", &[("test", "failing"), ("lint", "passing")])
}

fn green() -> serde_json::Value {
    checks("passing", &[("test", "passing"), ("lint", "passing")])
}

const CI_FAILING: &str = "CI failing on PR #9";
const MAIN_FIXED: &str = "Main is fixed: update PR #9";

store_matrix!(
    main_red_holds_the_shared_failure_then_nudges_once,
    |store: Arc<dyn Store>| async move {
        let f = fx(store);
        let web = project(&f, "acme/web").await;
        let pass = f.pass();
        // Main is red on `test`, and so is the PR: held, no note, no wake.
        f.observe(&snapshot("acme/web", &["test"], "mmmmmmmm1", red()))
            .await;
        pass.run().await;
        assert_eq!(f.notes(web, CI_FAILING).await, 0);
        assert_eq!(f.notes(web, MAIN_FIXED).await, 0);
        assert_eq!(f.hold_marks("acme/web").await, 1);
        // Another red main commit: still held, one mark.
        f.clock.advance(Duration::minutes(1));
        f.observe(&snapshot("acme/web", &["test"], "mmmmmmmm2", red()))
            .await;
        pass.run().await;
        assert_eq!(f.notes(web, CI_FAILING).await, 0);
        assert_eq!(f.hold_marks("acme/web").await, 1);
        // Main's fix landed but its CI has not reported yet (no rollup, no checks): that is
        // no evidence main is fixed, so no nudge yet (and none used up for later).
        f.clock.advance(Duration::minutes(1));
        f.observe(&snapshot(
            "acme/web",
            &["test"],
            "mmmmmmmm3",
            checks("none", &[]),
        ))
        .await;
        pass.run().await;
        assert_eq!(f.notes(web, CI_FAILING).await, 0);
        assert_eq!(f.notes(web, MAIN_FIXED).await, 0);
        // Main's fix is still running: still held.
        f.clock.advance(Duration::minutes(1));
        let running = checks("pending", &[("test", "pending"), ("lint", "passing")]);
        f.observe(&snapshot("acme/web", &["test"], "mmmmmmmm3", running))
            .await;
        pass.run().await;
        assert_eq!(f.notes(web, CI_FAILING).await, 0);
        assert_eq!(f.notes(web, MAIN_FIXED).await, 0);
        // Main is green: one nudge to update and re-run, however many passes see it.
        for i in 0..3 {
            f.clock.advance(Duration::minutes(1));
            let sha = format!("mmmmmmmm{}", 4 + i);
            f.observe(&snapshot("acme/web", &["test"], &sha, green()))
                .await;
            pass.run().await;
            assert_eq!(f.notes(web, MAIN_FIXED).await, 1, "pass {i}");
        }
        assert_eq!(f.notes(web, CI_FAILING).await, 0);
        let note = f
            .store
            .task_thread(web)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.subject.as_deref() == Some(MAIN_FIXED))
            .unwrap();
        assert!(
            note.body.contains("Rebase the branch onto main"),
            "{}",
            note.body
        );
        assert!(note.body.contains("failed on test"), "{}", note.body);
    }
);

store_matrix!(
    main_red_still_wakes_for_a_check_main_passes,
    |store: Arc<dyn Store>| async move {
        let f = fx(store);
        let web = project(&f, "acme/web").await;
        // Main is red on `test`; the PR fails `lint`, which main passes: its own failure.
        f.observe(&snapshot("acme/web", &["lint"], "mmmmmmmm1", red()))
            .await;
        f.pass().run().await;
        assert_eq!(f.notes(web, CI_FAILING).await, 1);
        assert_eq!(f.hold_marks("acme/web").await, 0);
    }
);

store_matrix!(one_projects_red_main_never_holds_anothers, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store);
    let web = project(&f, "acme/web").await;
    let api = project(&f, "acme/api").await;
    // acme/web's main is red on `test`; acme/api's main is green. Both PRs fail `test`.
    f.observe(&snapshot("acme/web", &["test"], "mmmmmmmm1", red()))
        .await;
    f.observe(&snapshot("acme/api", &["test"], "nnnnnnnn1", green()))
        .await;
    f.pass().run().await;
    assert_eq!(f.notes(web, CI_FAILING).await, 0, "web is held");
    assert_eq!(f.notes(api, CI_FAILING).await, 1, "api wakes as usual");
    assert_eq!(f.hold_marks("acme/web").await, 1);
    assert_eq!(f.hold_marks("acme/api").await, 0);
    assert_eq!(f.notes(api, MAIN_FIXED).await, 0);
});

store_matrix!(a_failure_main_passes_gets_through_a_hold, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store);
    let web = project(&f, "acme/web").await;
    let pass = f.pass();
    f.observe(&snapshot("acme/web", &["test"], "mmmmmmmm1", red()))
        .await;
    pass.run().await;
    assert_eq!(f.hold_marks("acme/web").await, 1);
    // A rerun on the held head adds `lint`, which main passes while its `test` runs.
    f.clock.advance(Duration::minutes(1));
    let running = checks("pending", &[("test", "pending"), ("lint", "passing")]);
    f.observe(&snapshot(
        "acme/web",
        &["test", "lint"],
        "mmmmmmmm2",
        running,
    ))
    .await;
    pass.run().await;
    assert_eq!(f.notes(web, CI_FAILING).await, 1, "lint is the PR's own");
    assert_eq!(f.notes(web, MAIN_FIXED).await, 0);
});

store_matrix!(a_newly_shared_failure_joins_the_hold, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store);
    let web = project(&f, "acme/web").await;
    let pass = f.pass();
    f.observe(&snapshot("acme/web", &["test"], "mmmmmmmm1", red()))
        .await;
    pass.run().await;
    assert_eq!(f.hold_marks("acme/web").await, 1);
    // A rerun on the held head also fails `lint`, which main now fails too.
    f.clock.advance(Duration::minutes(1));
    let both_red = checks("failing", &[("test", "failing"), ("lint", "failing")]);
    f.observe(&snapshot(
        "acme/web",
        &["test", "lint"],
        "mmmmmmmm2",
        both_red,
    ))
    .await;
    pass.run().await;
    assert_eq!(f.notes(web, CI_FAILING).await, 0);
    assert_eq!(f.hold_marks("acme/web").await, 1, "the same mark, grown");
    // Main passes `test`, `lint` still runs: no nudge yet.
    f.clock.advance(Duration::minutes(1));
    let half = checks("pending", &[("test", "passing"), ("lint", "pending")]);
    f.observe(&snapshot("acme/web", &["test", "lint"], "mmmmmmmm3", half))
        .await;
    pass.run().await;
    assert_eq!(f.notes(web, MAIN_FIXED).await, 0);
    assert_eq!(f.notes(web, CI_FAILING).await, 0);
    // Both pass on main: one nudge.
    f.clock.advance(Duration::minutes(1));
    let both_green = checks("passing", &[("test", "passing"), ("lint", "passing")]);
    f.observe(&snapshot(
        "acme/web",
        &["test", "lint"],
        "mmmmmmmm3",
        both_green,
    ))
    .await;
    pass.run().await;
    assert_eq!(f.notes(web, MAIN_FIXED).await, 1);
    assert_eq!(f.notes(web, CI_FAILING).await, 0);
});
