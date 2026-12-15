//! The rule pass carries a review across a rebase or restack: it records each head's patch
//! hash as it sees it, and a new head with the reviewer's newest reviewed patch gets the
//! review carried forward (a reviewed-head mark) instead of a new round, while a head that
//! changes the patch still gets its round.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::decide::review_round::{CARRY_MARK, PATCH_MARK};
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::{Access, Person, PrSnapshot, Review, Verdict};
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::domain::{DeliveryStage, SessionId};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{DecisionKind, EngineAction, EngineActionFilter, PrKey, SnapshotWrite, Store};
use time::Duration;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn pr9() -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 9,
    }
}

/// A project `acme/web` with stages and a claimed task with PR #9 linked.
async fn linked(store: &Arc<dyn Store>, clock: &Arc<TestClock>) {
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

/// When Codex reviewed `aaaaaaaa1` (with findings).
const REVIEWED_AT: OffsetDateTime = datetime!(2026-12-09 9:05 UTC);

/// Open PR #9 on `head` with patch hash `hash` against `main`, passing CI, and Codex's
/// round with findings on `aaaaaaaa1` at `REVIEWED_AT`, taken at `at`.
fn snapshot(head: &str, hash: Option<&str>, at: OffsetDateTime) -> PrSnapshot {
    snapshot_on(head, "main", hash, true, at)
}

/// `snapshot` against `target`, with Codex's round when `reviewed`.
fn snapshot_on(
    head: &str,
    target: &str,
    hash: Option<&str>,
    reviewed: bool,
    at: OffsetDateTime,
) -> PrSnapshot {
    let mut s: PrSnapshot = serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat", "target_branch": target, "default_branch": "main",
            "head_sha": head, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": hash, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "complete": true, "items": []},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    s.taken_at = at;
    if !reviewed {
        return s;
    }
    s.reviews.items.push(Review {
        id: None,
        reviewer: Person {
            login: "chatgpt-codex-connector[bot]".into(),
            bot: true,
        },
        access: Access::None,
        verdict: Verdict::Commented,
        head_sha: Some("aaaaaaaa1".into()),
        submitted_at: Some(REVIEWED_AT),
        comments: Some(2),
    });
    s
}

async fn store_snapshot(store: &Arc<dyn Store>, s: &PrSnapshot) {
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

/// A shadow pass with a write credential nowhere (the rule then decides a note).
fn pass(store: &Arc<dyn Store>, clock: &Arc<TestClock>) -> RulePass {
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

/// The newest `review_round` decision on `head`.
async fn round_on(store: &Arc<dyn Store>, head: &str) -> EngineAction {
    store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("review_round".into()),
            head_sha: Some(head.into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .max_by_key(|r| r.last_seen_at)
        .unwrap_or_else(|| panic!("no review_round decision on {head}"))
}

/// The engine sees `aaaaaaaa1` (patch `hash-a` against main), Codex reviews it (findings,
/// every thread settled), then the head moves to `head` with patch `hash`; returns the
/// review_round decision on `head`.
async fn after_push(
    store: &Arc<dyn Store>,
    head: &str,
    hash: Option<&str>,
) -> (EngineAction, Arc<TestClock>) {
    let clock = Arc::new(TestClock::new(T0));
    linked(store, &clock).await;
    store_snapshot(
        store,
        &snapshot_on("aaaaaaaa1", "main", Some("hash-a"), false, T0),
    )
    .await;
    pass(store, &clock).run().await;
    clock.advance(Duration::minutes(6));
    store_snapshot(
        store,
        &snapshot("aaaaaaaa1", Some("hash-a"), clock_now(&clock)),
    )
    .await;
    pass(store, &clock).run().await;
    let reviewed = round_on(store, "aaaaaaaa1").await;
    assert_eq!(reviewed.decision, DecisionKind::Skip, "{reviewed:?}");
    clock.advance(Duration::minutes(10));
    store_snapshot(store, &snapshot(head, hash, clock_now(&clock))).await;
    pass(store, &clock).run().await;
    (round_on(store, head).await, clock)
}

fn clock_now(clock: &Arc<TestClock>) -> OffsetDateTime {
    axle::clock::Clock::now(&**clock)
}

store_matrix!(pass_carries_a_review_across_a_pure_rebase, |store: Arc<
    dyn Store,
>| async move {
    let (d, clock) = after_push(&store, "cccccccc3", Some("hash-a")).await;
    assert_eq!(d.decision, DecisionKind::Skip, "{d:?}");
    assert_eq!(
        d.reason,
        "a review was carried forward to head ccccccc from reviewed head aaaaaaa (the \
             same patch)"
    );
    let marks = store.engine_marks(&pr9()).await.unwrap();
    let patch: Vec<_> = marks
        .iter()
        .filter(|m| m.rule.starts_with(PATCH_MARK))
        .collect();
    assert_eq!(patch.len(), 2, "one patch mark per head seen: {marks:?}");
    let carry: Vec<_> = marks
        .iter()
        .filter(|m| m.rule.starts_with(CARRY_MARK))
        .collect();
    assert_eq!(carry.len(), 1, "{marks:?}");
    assert_eq!(carry[0].head_sha, "cccccccc3");
    assert_eq!(carry[0].detail["reviewed_head"], "cccccccc3");
    assert_eq!(carry[0].detail["carried_from"], "aaaaaaaa1");
    assert_eq!(carry[0].detail["carried_at"], "2026-12-09T09:16:00Z");
    assert_eq!(carry[0].detail["carried_target"], "main");
    assert_eq!(carry[0].detail["carried_hash"], "hash-a");
    // A restack on top of the rebase carries from the reviewed head too; passes again
    // write nothing new.
    clock.advance(Duration::minutes(10));
    store_snapshot(
        &store,
        &snapshot("eeeeeeee5", Some("hash-a"), clock_now(&clock)),
    )
    .await;
    pass(&store, &clock).run().await;
    pass(&store, &clock).run().await;
    let d = round_on(&store, "eeeeeeee5").await;
    assert_eq!(d.decision, DecisionKind::Skip, "{d:?}");
    assert!(d.reason.contains("from reviewed head aaaaaaa"), "{d:?}");
    assert_eq!(store.engine_marks(&pr9()).await.unwrap().len(), 5);
    // A later head that changes the patch still gets its round: a review carried to an
    // earlier head never answers for it.
    clock.advance(Duration::minutes(10));
    store_snapshot(
        &store,
        &snapshot("ffffffff6", Some("hash-f"), clock_now(&clock)),
    )
    .await;
    pass(&store, &clock).run().await;
    let d = round_on(&store, "ffffffff6").await;
    assert_eq!(d.decision, DecisionKind::Action, "{d:?}");
});

store_matrix!(pass_spends_a_round_on_a_changed_patch, |store: Arc<
    dyn Store,
>| async move {
    let (d, _) = after_push(&store, "dddddddd4", Some("hash-d")).await;
    assert_eq!(d.decision, DecisionKind::Action, "{d:?}");
    assert_eq!(
        d.action_kind.as_deref(),
        Some("note_review_wanted"),
        "{d:?}"
    );
    assert!(
        store
            .engine_marks(&pr9())
            .await
            .unwrap()
            .iter()
            .all(|m| !m.rule.starts_with(CARRY_MARK))
    );
});

store_matrix!(
    pass_spends_a_round_when_the_patch_is_unknown,
    |store: Arc<dyn Store>| async move {
        let (d, _) = after_push(&store, "dddddddd4", None).await;
        assert_eq!(d.decision, DecisionKind::Action, "{d:?}");
    }
);

/// The engine sees `aaaaaaaa1` against its parent branch (`hash-p`), then retargeted to
/// main without a push (`hash-m`), then Codex reviews it; then the head moves to `head`
/// against main with patch `hash`. Returns the review_round decision on `head`.
async fn after_retarget(store: &Arc<dyn Store>, head: &str, hash: &str) -> EngineAction {
    let clock = Arc::new(TestClock::new(T0 - Duration::minutes(10)));
    linked(store, &clock).await;
    let at = |c: &Arc<TestClock>| clock_now(c);
    store_snapshot(
        store,
        &snapshot_on(
            "aaaaaaaa1",
            "feat/parent",
            Some("hash-p"),
            false,
            at(&clock),
        ),
    )
    .await;
    pass(store, &clock).run().await;
    clock.advance(Duration::minutes(10));
    store_snapshot(
        store,
        &snapshot_on("aaaaaaaa1", "main", Some("hash-m"), false, at(&clock)),
    )
    .await;
    pass(store, &clock).run().await;
    clock.advance(Duration::minutes(10));
    store_snapshot(
        store,
        &snapshot_on("aaaaaaaa1", "main", Some("hash-m"), true, at(&clock)),
    )
    .await;
    pass(store, &clock).run().await;
    let contexts: Vec<_> = store
        .engine_marks(&pr9())
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.rule.starts_with(PATCH_MARK))
        .map(|m| {
            (
                m.rule,
                m.detail["patch_target"].clone(),
                m.detail["patch_hash"].clone(),
            )
        })
        .collect();
    assert_eq!(
        contexts,
        vec![
            (
                "review_round.patch#0".into(),
                "feat/parent".into(),
                "hash-p".into()
            ),
            (
                "review_round.patch#1".into(),
                "main".into(),
                "hash-m".into()
            ),
        ],
        "one context per target"
    );
    clock.advance(Duration::minutes(10));
    store_snapshot(
        store,
        &snapshot_on(head, "main", Some(hash), true, at(&clock)),
    )
    .await;
    pass(store, &clock).run().await;
    round_on(store, head).await
}

store_matrix!(
    pass_carries_the_reviewed_patch_after_a_retarget,
    |store: Arc<dyn Store>| async move {
        let d = after_retarget(&store, "cccccccc3", "hash-m").await;
        assert_eq!(d.decision, DecisionKind::Skip, "{d:?}");
        assert!(d.reason.contains("from reviewed head aaaaaaa"), "{d:?}");
    }
);

store_matrix!(pass_does_not_carry_the_pre_retarget_patch, |store: Arc<
    dyn Store,
>| async move {
    let d = after_retarget(&store, "cccccccc3", "hash-p").await;
    assert_eq!(d.decision, DecisionKind::Action, "{d:?}");
    assert!(
        store
            .engine_marks(&pr9())
            .await
            .unwrap()
            .iter()
            .all(|m| !m.rule.starts_with(CARRY_MARK))
    );
});

store_matrix!(
    pass_drops_a_carry_when_the_head_is_retargeted,
    |store: Arc<dyn Store>| async move {
        let (d, clock) = after_push(&store, "cccccccc3", Some("hash-a")).await;
        assert_eq!(d.decision, DecisionKind::Skip, "{d:?}");
        // The carried head is retargeted without a push: its diff against the new base is a
        // patch nobody reviewed, so the carry no longer holds and the head gets its round.
        clock.advance(Duration::minutes(10));
        store_snapshot(
            &store,
            &snapshot_on(
                "cccccccc3",
                "feat/other",
                Some("hash-x"),
                true,
                clock_now(&clock),
            ),
        )
        .await;
        pass(&store, &clock).run().await;
        let d = round_on(&store, "cccccccc3").await;
        assert_eq!(d.decision, DecisionKind::Action, "{d:?}");
        // Retargeted back to main (the carried patch again): the carry holds again.
        clock.advance(Duration::minutes(10));
        store_snapshot(
            &store,
            &snapshot_on("cccccccc3", "main", Some("hash-a"), true, clock_now(&clock)),
        )
        .await;
        pass(&store, &clock).run().await;
        let d = round_on(&store, "cccccccc3").await;
        assert_eq!(d.decision, DecisionKind::Skip, "{d:?}");
        assert!(d.reason.contains("carried forward"), "{d:?}");
    }
);

store_matrix!(
    a_pass_that_loses_a_mark_race_decides_with_the_stored_row,
    |store: Arc<dyn Store>| async move {
        // Another pass recorded this head's context after this pass read its marks.
        let detail = serde_json::json!({
            "patch_head": "aaaaaaaa1",
            "patch_target": "main",
            "patch_hash": "hash-a",
            "patch_seq": 0,
        });
        assert!(
            store
                .put_engine_mark(&axle::store::EngineMarkWrite {
                    key: &pr9(),
                    head_sha: "aaaaaaaa1",
                    rule: "review_round.patch#0",
                    detail: &detail,
                    now: T0,
                })
                .await
                .unwrap()
        );
        let mut marks = Vec::new();
        let log: LogSink = Arc::new(|_| {});
        axle::delivery::engine::rules::record_review_carry(
            &*store,
            &pr9(),
            &snapshot_on("aaaaaaaa1", "main", Some("hash-a"), false, T0),
            &Codex,
            &mut marks,
            T0 + Duration::minutes(1),
            &log,
        )
        .await;
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].rule, "review_round.patch#0");
        assert_eq!(marks[0].created_at, T0);
    }
);
