//! `auto_merge` through the rule pass, in shadow: two delivering tasks whose PRs stack
//! (#9 onto `main`, #10 onto #9's branch). The bottom records the prefix it would merge,
//! the child is covered by it or waits on it, and nothing is sent.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::{
    Access, ChangedFile, Comment, Person, PrSnapshot, Review, Thread, Verdict,
};
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::domain::{DeliveryStage, ProjectId, SessionId, TaskId};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::settings::SettingScope;
use axle::store::{ActionOutcome, EngineAction, EngineActionFilter, SnapshotWrite, Store};
use serde_json::json;
use time::Duration;
use time::OffsetDateTime;
use time::macros::datetime;

pub(crate) const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

/// Project `acme/web` with two delivering tasks: PR #9 (`feat-a` onto `main`, head
/// `aaaaaaaa1`) and PR #10 (`feat-b` onto `feat-a`, head `bbbbbbbb2`). Returns the project.
async fn two_stacked(
    store: &Arc<dyn Store>,
    raw: &common::RawDb,
    clock: &Arc<TestClock>,
) -> (ProjectId, TaskId, TaskId) {
    let (p, ids) = stacked(store, raw, clock, &[9, 10]).await;
    (p, ids[0], ids[1])
}

/// `two_stacked` with delivering tasks for every PR in `numbers` (9 and 10 are set up as
/// there; a further PR's row is the caller's to set).
pub(crate) async fn stacked(
    store: &Arc<dyn Store>,
    raw: &common::RawDb,
    clock: &Arc<TestClock>,
    numbers: &[i64],
) -> (ProjectId, Vec<TaskId>) {
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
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
    let mut ids = Vec::new();
    for &n in numbers {
        let t = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: p.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        tasks.claim(&owner, t.id).await.unwrap();
        delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        tasks
            .complete(&owner, t.id, Completion::default())
            .await
            .unwrap();
        ids.push(t.id);
    }
    raw.execute(
        "UPDATE task_prs SET head_ref = 'feat-a', base_ref = 'main', head_sha = 'aaaaaaaa1' \
         WHERE number = 9",
    )
    .await;
    raw.execute(
        "UPDATE task_prs SET head_ref = 'feat-b', base_ref = 'feat-a', head_sha = 'bbbbbbbb2' \
         WHERE number = 10",
    )
    .await;
    (p.id, ids)
}

/// Open PR `number` from `source` onto `target` at `head`: CI passing, one low-risk file,
/// a clean Codex review on the head.
pub(crate) fn snapshot(number: i64, source: &str, target: &str, head: &str) -> PrSnapshot {
    let mut s: PrSnapshot = serde_json::from_value(json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": number, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": source, "target_branch": target, "default_branch": "main",
            "head_sha": head, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "complete": true, "items": []},
        "reviews": {"items": [], "complete": true},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    s.change.files = vec![ChangedFile {
        path: "docs/guide.md".into(),
        additions: 1,
        deletions: 0,
        change: "modified".into(),
        previous_path: None,
    }];
    s.reviews.items.push(Review {
        id: None,
        reviewer: Person {
            login: "chatgpt-codex-connector[bot]".into(),
            bot: true,
        },
        access: Access::None,
        verdict: Verdict::Commented,
        head_sha: Some(head.into()),
        submitted_at: Some(T0),
        comments: Some(0),
    });
    s
}

pub(crate) async fn store_snapshot(store: &Arc<dyn Store>, s: &PrSnapshot) {
    let k = s.key();
    let json = s.to_json();
    store
        .upsert_pr_snapshot(&SnapshotWrite {
            key: &k,
            head_sha: &s.change.head_sha,
            base_sha: &s.change.base_sha,
            state: s.change.state.as_str(),
            draft: s.change.draft,
            ci: s.checks.rollup.as_str(),
            merge_state: s.change.merge_state.as_str(),
            patch_hash: s.change.patch_hash.as_deref(),
            snapshot: &json,
            credential: &s.observed_with,
            taken_at: s.taken_at,
        })
        .await
        .unwrap();
}

pub(crate) fn pass(store: &Arc<dyn Store>, clock: &Arc<TestClock>) -> RulePass {
    let log: LogSink = Arc::new(|_| {});
    RulePass::new(
        store.clone(),
        clock.clone(),
        "github.com".into(),
        None,
        Arc::new(Codex),
        log,
    )
}

async fn set(
    store: &Arc<dyn Store>,
    now: OffsetDateTime,
    scope: SettingScope,
    key: &str,
    v: serde_json::Value,
) {
    axle::service::settings::set(&**store, now, scope, key, &v)
        .await
        .unwrap();
}

/// Auto-merge in shadow for the project, with docs low risk.
pub(crate) async fn shadow_on(store: &Arc<dyn Store>, now: OffsetDateTime, project: ProjectId) {
    let scope = SettingScope::Project(project);
    set(store, now, scope, "delivery.auto_merge", json!("shadow")).await;
    set(
        store,
        now,
        scope,
        "delivery.auto_merge_tiers",
        json!({"high": ["src/store/**"], "low": ["docs/**"], "default": "high"}),
    )
    .await;
}

/// The newest `auto_merge` row for PR `number`.
pub(crate) async fn newest(store: &Arc<dyn Store>, number: i64) -> EngineAction {
    let rows = store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("auto_merge".into()),
            number: Some(number),
            ..Default::default()
        })
        .await
        .unwrap();
    rows.into_iter()
        .max_by_key(|r| r.last_seen_at)
        .expect("an auto_merge row")
}

async fn stacked_prs(store: &Arc<dyn Store>, bottom_ci: &str) {
    let mut bottom = snapshot(9, "feat-a", "main", "aaaaaaaa1");
    bottom.checks.rollup = serde_json::from_value(json!(bottom_ci)).unwrap();
    store_snapshot(store, &bottom).await;
    store_snapshot(store, &snapshot(10, "feat-b", "feat-a", "bbbbbbbb2")).await;
}

store_matrix_raw!(
    off_by_default_records_why,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        two_stacked(&store, &raw, &clock).await;
        stacked_prs(&store, "passing").await;
        pass(&store, &clock).run().await;
        for n in [9, 10] {
            let row = newest(&store, n).await;
            assert_eq!(row.reason, "delivery.auto_merge is off", "#{n}");
            assert_eq!(row.action_kind, None);
        }
    }
);

store_matrix_raw!(
    the_bottom_records_the_cleared_prefix_and_sends_nothing,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (project, _, _) = two_stacked(&store, &raw, &clock).await;
        shadow_on(&store, T0, project).await;
        stacked_prs(&store, "passing").await;
        pass(&store, &clock).run().await;
        let bottom = newest(&store, 9).await;
        assert!(
            bottom
                .reason
                .starts_with("shadow: would merge #9, #10 (up to #10)"),
            "{}",
            bottom.reason
        );
        assert_eq!(bottom.action_kind, None, "nothing to send");
        assert_eq!(bottom.outcome, ActionOutcome::Skipped);
        let child = newest(&store, 10).await;
        assert!(
            child.reason.contains("covered by PR #9's decision"),
            "{}",
            child.reason
        );
        assert_eq!(child.action_kind, None);
        // The owner-wide pause stops it everywhere.
        clock.advance(Duration::minutes(1));
        set(
            &store,
            T0 + Duration::minutes(1),
            SettingScope::User,
            "delivery.auto_merge_paused",
            json!(true),
        )
        .await;
        pass(&store, &clock).run().await;
        assert!(
            newest(&store, 9).await.reason.contains("paused everywhere"),
            "the pause wins"
        );
    }
);

store_matrix_raw!(
    a_child_waits_on_a_bottom_that_does_not_clear,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (project, _, _) = two_stacked(&store, &raw, &clock).await;
        shadow_on(&store, T0, project).await;
        stacked_prs(&store, "failing").await;
        pass(&store, &clock).run().await;
        let bottom = newest(&store, 9).await;
        assert!(
            bottom.reason.contains("CI is failing on PR #9"),
            "{}",
            bottom.reason
        );
        let child = newest(&store, 10).await;
        assert!(
            child
                .reason
                .starts_with("ready, waiting on #9 (CI is failing on PR #9"),
            "{}",
            child.reason
        );
    }
);

store_matrix_raw!(
    a_child_beside_a_sibling_is_not_covered,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        // #10 and #11 both target #9's branch: the bottom's walk ends at the fork, so
        // neither is covered by #9's decision.
        let clock = Arc::new(TestClock::new(T0));
        let (project, _) = stacked(&store, &raw, &clock, &[9, 10, 11]).await;
        raw.execute(
            "UPDATE task_prs SET head_ref = 'feat-c', base_ref = 'feat-a', \
             head_sha = 'cccccccc3' WHERE number = 11",
        )
        .await;
        shadow_on(&store, T0, project).await;
        stacked_prs(&store, "passing").await;
        store_snapshot(&store, &snapshot(11, "feat-c", "feat-a", "cccccccc3")).await;
        pass(&store, &clock).run().await;
        let bottom = newest(&store, 9).await;
        assert!(
            bottom
                .reason
                .starts_with("shadow: would merge #9 (up to #9)"),
            "{}",
            bottom.reason
        );
        for n in [10, 11] {
            let child = newest(&store, n).await;
            assert!(
                child.reason.starts_with(
                    "ready, but not in PR #9's merge run: the stack walk from #9 ends at #9: \
                     sibling PRs #10, #11 both target `feat-a`"
                ),
                "#{n}: {}",
                child.reason
            );
        }
    }
);

store_matrix_raw!(
    a_stale_child_ends_the_bottoms_prefix,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (project, _, _) = two_stacked(&store, &raw, &clock).await;
        shadow_on(&store, T0, project).await;
        // #10's snapshot is from T0; an hour later only #9's is fresh.
        stacked_prs(&store, "passing").await;
        clock.advance(Duration::hours(1));
        let mut bottom = snapshot(9, "feat-a", "main", "aaaaaaaa1");
        bottom.taken_at = T0 + Duration::hours(1);
        store_snapshot(&store, &bottom).await;
        pass(&store, &clock)
            .with_max_snapshot_age(Duration::minutes(30))
            .run()
            .await;
        let r = newest(&store, 9).await.reason;
        assert!(r.starts_with("shadow: would merge #9 (up to #9)"), "{r}");
        assert!(
            r.contains("stops below PR #10: PR #10's snapshot is 60m old, older than the 30m"),
            "{r}"
        );
    }
);

/// An unresolved Codex P1 finding raised on an earlier head (outdated now).
fn old_p1(id: &str, title: &str) -> Thread {
    Thread {
        resolved: false,
        outdated: true,
        path: Some("docs/guide.md".into()),
        line: Some(1),
        side: Some("RIGHT".into()),
        first: Some(Comment {
            id: id.into(),
            author: Some(Person {
                login: "chatgpt-codex-connector[bot]".into(),
                bot: true,
            }),
            body: format!("**![P1 Badge](x) {title}**\n\nWhy."),
            created_at: T0 - Duration::hours(8),
            url: None,
            reply: None,
        }),
        number: None,
        repliers: Vec::new(),
        last: None,
        replies: Vec::new(),
    }
}

store_matrix_raw!(
    open_threads_from_an_older_head_block_despite_a_clean_round_on_the_new_one,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        // #453: two P1 threads left open on an earlier head, a push, then a clean Codex
        // round on the new head. Nothing would merge, and the badge says why.
        let clock = Arc::new(TestClock::new(T0));
        let (project, ids) = stacked(&store, &raw, &clock, &[9]).await;
        shadow_on(&store, T0, project).await;
        let mut s = snapshot(9, "feat-a", "main", "aaaaaaaa1");
        let mut old = s.reviews.items[0].clone();
        old.head_sha = Some("0ld000000".into());
        old.comments = Some(2);
        old.submitted_at = Some(T0 - Duration::hours(8));
        s.reviews.items.insert(0, old);
        s.threads.items = vec![
            old_p1("T1", "Land stateless MCP first"),
            old_p1("T2", "Persist owner grants first"),
        ];
        store_snapshot(&store, &s).await;
        pass(&store, &clock).run().await;
        let r = newest(&store, 9).await.reason;
        assert!(r.contains("PR #9 has 2 unresolved review thread(s)"), "{r}");
        assert!(!r.contains("would merge"), "{r}");

        let stack = store.task_prs(&ids).await.unwrap();
        let blockers =
            axle::service::delivery::readiness::snapshot_blockers(&*store, "github.com", &stack)
                .await
                .unwrap();
        match axle::service::delivery::readiness::merge_readiness_with_blockers(&stack, &blockers) {
            axle::service::delivery::readiness::Readiness::NotReady(why) => {
                assert_eq!(why.text(), "2 unresolved review threads")
            }
            other => panic!("expected the threads to block, got {other:?}"),
        }
    }
);

store_matrix_raw!(
    a_rebase_only_push_after_a_dequeue_is_queued_again_without_a_new_round,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (project, _) = stacked(&store, &raw, &clock, &[9]).await;
        shadow_on(&store, T0, project).await;
        // Codex reviewed `aaaaaaaa1` clean (patch `hash-a`), and the queue removed it for a
        // conflict with main.
        let at = |head: &str, hash: &str, now: OffsetDateTime| {
            let mut s = snapshot(9, "feat-a", "main", head);
            s.reviews.items[0].head_sha = Some("aaaaaaaa1".into());
            s.change.patch_hash = Some(hash.into());
            s.merge_queue = serde_json::from_value(json!({"entry": null, "removed": {
                "id": "R1", "at": "2026-12-09T09:01:00Z", "reason": "MERGE_CONFLICT",
                "head_sha": "aaaaaaaa1"}}))
            .unwrap();
            s.taken_at = now;
            s
        };
        store_snapshot(&store, &at("aaaaaaaa1", "hash-a", T0)).await;
        pass(&store, &clock).run().await;
        let row = newest(&store, 9).await;
        assert!(
            row.reason
                .contains("removed from the merge queue at this head"),
            "{}",
            row.reason
        );
        // The author rebases onto main (the same patch) and CI goes green: auto-merge
        // would queue it again, carrying the clean round; no new round is asked for.
        clock.advance(Duration::minutes(10));
        let now = T0 + Duration::minutes(10);
        raw.execute("UPDATE task_prs SET head_sha = 'cccccccc3' WHERE number = 9")
            .await;
        store_snapshot(&store, &at("cccccccc3", "hash-a", now)).await;
        pass(&store, &clock).run().await;
        let row = newest(&store, 9).await;
        assert!(
            row.reason.starts_with("shadow: would merge #9 (up to #9)")
                && row
                    .reason
                    .contains("clean Codex review carried from aaaaaaa (rebase only)"),
            "{}",
            row.reason
        );
        let rounds = store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("review_round".into()),
                head_sha: Some("cccccccc3".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            !rounds.is_empty()
                && rounds
                    .iter()
                    .all(|r| r.action_kind.is_none() && r.reason.contains("carried forward")),
            "{rounds:?}"
        );
        // A push that also changes the patch waits for a new clean round.
        clock.advance(Duration::minutes(10));
        let now = now + Duration::minutes(10);
        raw.execute("UPDATE task_prs SET head_sha = 'dddddddd4' WHERE number = 9")
            .await;
        store_snapshot(&store, &at("dddddddd4", "hash-d", now)).await;
        pass(&store, &clock).run().await;
        let row = newest(&store, 9).await;
        assert!(
            row.reason.contains("review on head ddddddd"),
            "{}",
            row.reason
        );
    }
);
