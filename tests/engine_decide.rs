//! The engine's decide-and-record path: the record-only executor writes one
//! `engine_actions` row per decision and counts repeats, and the rule pass runs the rules
//! for in-flight PRs, compares them with the old poller and writes nothing else.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::compare::SHADOW_WINDOW;
use axle::delivery::engine::decide::{Action, ActionKind, Decision, RuleId};
use axle::delivery::engine::execute::{Executor, PrDecisions};
use axle::delivery::engine::forge::{
    Capabilities, Forge, KnownHead, KnownHeads, ObserveError, RepoObservation,
};
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::{
    Access, CrState, ForgeKind, ForgeRepo, Person, PrSnapshot, Review, Verdict,
};
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::domain::{
    Actor, Address, DeliveryStage, Importance, Message, MessageId, MessageKind, SessionId, TaskId,
    WaitingOn,
};
use axle::metrics::Metrics;
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{BlockInput, Caller, Completion, NewTask, TaskService};
use axle::store::metered::{MeteredStore, StoreTally};
use axle::store::{
    ActionMode, ActionOutcome, DecisionKind, EngineActionFilter, EngineActionWrite, PrKey,
    ShadowDiffFilter, ShadowVerdict, SnapshotWrite, Store,
};
use time::Duration;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn default_applicable_rule_count() -> usize {
    let registry = axle::delivery::engine::RuleRegistry::builtin();
    let delivery = axle::delivery::engine::decide::DeliveryContext::default();
    registry
        .rules()
        .iter()
        .filter(|rule| rule.applies(&delivery))
        .count()
}

fn key() -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 7,
    }
}

fn decisions() -> Vec<Decision> {
    vec![
        Decision::Act(Action {
            rule: RuleId::CI_NOTE,
            kind: ActionKind::NoteCiFailing {
                failing: vec!["lint".into()],
            },
            idempotency_key: "ci_note:acme/web#7@aaa".into(),
            reason: "CI failing on head aaa: lint".into(),
        }),
        Decision::skip(RuleId::FINDINGS_NOTE, "no open review feedback"),
        Decision::skip(RuleId::REVIEW_ROUND, "waiting for Codex's first round"),
    ]
}

store_matrix!(executor_records_each_decision_once, |store: Arc<
    dyn Store,
>| async move {
    let ex = Executor::shadow(store.clone());
    let k = key();
    let ds = decisions();
    let task = uuid::Uuid::now_v7();
    let d = PrDecisions {
        key: &k,
        head_sha: "aaa",
        task_id: Some(task),
        credential: Some("env:AXL_GITHUB_MERGE_TOKEN"),
        decisions: &ds,
        snapshot_taken_at: None,
        source: None,
    };
    for i in 0..3 {
        let rows = ex
            .record(&d, T0 + time::Duration::minutes(i))
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
    }
    let rows = store
        .list_engine_actions(&EngineActionFilter::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter()
            .find(|r| r.decision == DecisionKind::Action)
            .unwrap()
            .seen_count,
        3,
        "actions still record each repeat: {rows:?}"
    );
    assert!(
        rows.iter()
            .filter(|r| r.decision == DecisionKind::Skip)
            .all(|r| r.seen_count == 1),
        "identical skips are throttled for an hour: {rows:?}"
    );
    assert!(rows.iter().all(|r| r.mode == ActionMode::Shadow));
    let ci = rows.iter().find(|r| r.rule == "ci_note").unwrap();
    assert_eq!(ci.outcome, ActionOutcome::Pending);
    assert_eq!(ci.action_kind.as_deref(), Some("note_ci_failing"));
    assert_eq!(ci.detail, serde_json::json!({"failing": ["lint"]}));
    assert_eq!(ci.credential.as_deref(), Some("env:AXL_GITHUB_MERGE_TOKEN"));
    assert_eq!(ci.task_id, Some(task));
    let skip = rows.iter().find(|r| r.rule == "findings_note").unwrap();
    assert_eq!(
        (skip.decision, skip.outcome),
        (DecisionKind::Skip, ActionOutcome::Skipped)
    );

    // A changed decision is one new row.
    let mut changed = decisions();
    changed[1] = Decision::skip(
        RuleId::FINDINGS_NOTE,
        "no open review feedback (2 threads resolved, outdated or the author's)",
    );
    let d = PrDecisions {
        decisions: &changed,
        ..d
    };
    ex.record(&d, T0 + time::Duration::minutes(5))
        .await
        .unwrap();
    assert_eq!(
        store
            .list_engine_actions(&EngineActionFilter::default())
            .await
            .unwrap()
            .len(),
        4
    );
});

store_matrix!(
    engine_listing_hides_terminal_skips_by_default,
    |store: Arc<dyn Store>| async move {
        let k = key();
        let ds = vec![
            Decision::skip(RuleId::CI_NOTE, "PR is merged"),
            Decision::skip(RuleId::FINDINGS_NOTE, "PR is closed"),
            Decision::skip(RuleId::REVIEW_ROUND, "no open review feedback"),
        ];
        let decisions = PrDecisions {
            key: &k,
            head_sha: "aaa",
            task_id: None,
            credential: None,
            decisions: &ds,
            snapshot_taken_at: None,
            source: None,
        };
        Executor::shadow(store.clone())
            .record(&decisions, T0)
            .await
            .unwrap();

        let visible = store
            .list_engine_actions(&EngineActionFilter::default())
            .await
            .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].reason, "no open review feedback");

        let all = store
            .list_engine_actions(&EngineActionFilter {
                include_terminal_skips: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
    }
);

store_matrix!(
    executor_skips_done_keys,
    |store: Arc<dyn Store>| async move {
        let k = key();
        let detail = serde_json::json!({});
        store
            .record_engine_action(&EngineActionWrite {
                key: &k,
                head_sha: "aaa",
                rule: "ci_note",
                task_id: None,
                decision: DecisionKind::Action,
                action_kind: Some("note_ci_failing"),
                idempotency_key: Some("ci_note:acme/web#7@aaa"),
                reason: "sent",
                mode: ActionMode::Live,
                outcome: ActionOutcome::Done,
                error_class: None,
                credential: None,
                detail: &detail,
                now: T0,
                source: None,
            })
            .await
            .unwrap();
        let ds = decisions();
        let rows = Executor::shadow(store.clone())
            .record(
                &PrDecisions {
                    key: &k,
                    head_sha: "aaa",
                    task_id: None,
                    credential: None,
                    decisions: &ds,
                    snapshot_taken_at: None,
                    source: None,
                },
                T0,
            )
            .await
            .unwrap();
        assert_eq!(rows[0].outcome, ActionOutcome::Skipped);
        assert_eq!(rows[0].reason, "already done (ci_note:acme/web#7@aaa)");
    }
);

// ---------------------------------------------------------------- the rule pass

/// A project `acme/web` with stages, a claimed task with PR #9 linked; returns the task.
async fn linked(store: &Arc<dyn Store>, clock: &Arc<TestClock>) -> TaskId {
    linked_with(store, clock).await.0
}

/// `linked`, with the owner and the services.
async fn linked_with(
    store: &Arc<dyn Store>,
    clock: &Arc<TestClock>,
) -> (TaskId, Resolved, TaskService, DeliveryService) {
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
    (t.id, owner, tasks, delivery)
}

fn pr9() -> PrKey {
    PrKey { number: 9, ..key() }
}

/// An open PR #9 on head `aaaaaaaa1` with CI `rollup` and a failing `lint` check.
fn snapshot(rollup: &str) -> PrSnapshot {
    serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat", "cross_repository": false, "target_branch": "main",
            "default_branch": "main",
            "head_sha": "aaaaaaaa1", "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": rollup, "complete": true, "items": [
            {"name": "lint", "source": null, "state": "failing", "required": true, "url": null}
        ]},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap()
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
            patch_hash: None,
            snapshot: &json,
            credential: &s.observed_with,
            taken_at: s.taken_at,
        })
        .await
        .unwrap();
}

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

/// A note as the old poller writes it: the subject names the PR by number, the body links
/// the PR in `repo`.
async fn old_note(store: &Arc<dyn Store>, task: TaskId, subject: &str, at: OffsetDateTime) {
    old_note_in(store, task, "acme/web", subject, at).await;
}

async fn old_note_in(
    store: &Arc<dyn Store>,
    task: TaskId,
    repo: &str,
    subject: &str,
    at: OffsetDateTime,
) {
    let number: String = subject
        .rsplit('#')
        .next()
        .unwrap_or_default()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let m = Message {
        id: MessageId::new(),
        project_id: None,
        from: Actor::Human,
        to: Address::Task(task),
        subject: Some(subject.into()),
        body: format!(
            "{subject}: build\n\nChecks: https://github.com/{repo}/pull/{number}/checks\n\n\
             Head: aaaaaaaa1"
        ),
        importance: Importance::High,
        task_id: Some(task),
        reply_to: None,
        created_at: at,
        kind: MessageKind::System,
        options: Vec::new(),
    };
    store.insert_message(&m, None).await.unwrap();
}

store_matrix!(pass_records_ci_note_for_linked_failing_pr, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let task = linked(&store, &clock).await;
    store_snapshot(&store, &snapshot("failing")).await;
    let r = pass(&store, &clock).run().await;
    assert_eq!((r.prs, r.decisions), (1, default_applicable_rule_count()));
    let rows = store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("ci_note".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let ci = &rows[0];
    assert_eq!(ci.key, pr9());
    assert_eq!(ci.task_id, Some(task.as_uuid()));
    assert_eq!(ci.action_kind.as_deref(), Some("note_ci_failing"));
    assert_eq!(
        (ci.mode, ci.outcome),
        (ActionMode::Shadow, ActionOutcome::Pending)
    );
    assert_eq!(ci.credential, None, "no write provider");
    // The engine-only result waits for the window.
    // Two stage rules do not run for the default In PR → Merged project; `pr_checklist`
    // (on by default) adds one.
    assert_eq!(r.diffs, 8, "the skips match the old poller's silence");
    clock.advance(Duration::minutes(16));
    pass(&store, &clock).run().await;
    let diffs = store
        .list_shadow_diffs(&ShadowDiffFilter {
            rule: Some("ci_note".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].verdict, ShadowVerdict::EngineOnly);
    assert_eq!(diffs[0].engine_reason, "CI failing on head aaaaaaa: lint");
    assert!(
        diffs[0]
            .old_reason
            .starts_with("no \"CI failing on PR #9\" note for head aaaaaaa since")
    );
});

store_matrix!(
    pass_matches_old_ci_note,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let task = linked(&store, &clock).await;
        store_snapshot(&store, &snapshot("failing")).await;
        old_note(
            &store,
            task,
            "CI failing on PR #9",
            T0 - Duration::minutes(2),
        )
        .await;
        pass(&store, &clock).run().await;
        let diffs = store
            .list_shadow_diffs(&ShadowDiffFilter {
                rule: Some("ci_note".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].verdict, ShadowVerdict::Match);
        assert!(
            diffs[0]
                .old_reason
                .starts_with("noted \"CI failing on PR #9\"")
        );
        // Two stage rules do not produce comparisons for this default In PR → Merged
        // project because those rules cannot apply.
    }
);

store_matrix!(
    pass_ignores_old_note_for_same_number_in_another_repo,
    |store: Arc<dyn Store>| async move {
        // The task's thread holds a CI note for acme/api#9, not for acme/web#9: it does not
        // stand for the old poller noting this PR.
        let clock = Arc::new(TestClock::new(T0));
        let task = linked(&store, &clock).await;
        store_snapshot(&store, &snapshot("failing")).await;
        old_note_in(
            &store,
            task,
            "acme/api",
            "CI failing on PR #9",
            T0 - Duration::minutes(2),
        )
        .await;
        pass(&store, &clock).run().await;
        let ci = |store: Arc<dyn Store>| async move {
            store
                .list_shadow_diffs(&ShadowDiffFilter {
                    rule: Some("ci_note".into()),
                    ..Default::default()
                })
                .await
                .unwrap()
        };
        assert!(ci(store.clone()).await.is_empty());
        clock.advance(SHADOW_WINDOW);
        pass(&store, &clock).run().await;
        let diffs = ci(store.clone()).await;
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].verdict, ShadowVerdict::EngineOnly);
    }
);

store_matrix!(pass_compares_only_this_tasks_decisions, |store: Arc<
    dyn Store,
>| async move {
    // The PR was linked to another task, whose engine row would have noted CI. This task's
    // pass skips (CI passing) and the old poller is silent: a match, not engine-only.
    let clock = Arc::new(TestClock::new(T0));
    let detail = serde_json::json!({});
    let k = pr9();
    store
        .record_engine_action(&EngineActionWrite {
            key: &k,
            head_sha: "aaaaaaaa1",
            rule: "ci_note",
            task_id: Some(uuid::Uuid::now_v7()),
            decision: DecisionKind::Action,
            action_kind: Some("note_ci_failing"),
            idempotency_key: None,
            reason: "other task",
            mode: ActionMode::Shadow,
            outcome: ActionOutcome::Pending,
            error_class: None,
            credential: None,
            detail: &detail,
            now: T0 - Duration::hours(1),
            source: None,
        })
        .await
        .unwrap();
    linked(&store, &clock).await;
    store_snapshot(&store, &snapshot("passing")).await;
    pass(&store, &clock).run().await;
    let diffs = store
        .list_shadow_diffs(&ShadowDiffFilter {
            rule: Some("ci_note".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(diffs.len(), 1, "{diffs:?}");
    assert_eq!(diffs[0].verdict, ShadowVerdict::Match, "{diffs:?}");
    assert_ne!(diffs[0].engine_reason, "other task");
});

store_matrix_raw!(
    pass_writes_no_message_or_mark,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        linked(&store, &clock).await;
        store_snapshot(&store, &snapshot("failing")).await;
        let count = |t: &'static str| {
            let raw = &raw;
            async move { raw.count(&format!("SELECT count(*) FROM {t}")).await }
        };
        let before = (
            count("messages").await,
            count("task_events").await,
            count("engine_marks").await,
        );
        pass(&store, &clock).run().await;
        pass(&store, &clock).run().await;
        let after = (
            count("messages").await,
            count("task_events").await,
            count("engine_marks").await,
        );
        assert_eq!(before, after);
        assert_eq!(
            count("engine_actions").await,
            default_applicable_rule_count() as i64,
            "repeats only count"
        );
    }
);

store_matrix!(
    pass_skips_prs_without_snapshot,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        linked(&store, &clock).await;
        let r = pass(&store, &clock).run().await;
        assert_eq!(r.prs, 0);
        assert!(
            store
                .list_engine_actions(&EngineActionFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    merged_pr_ending_at_merged_records_no_release_or_deploy_rows,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        // `linked_with` configures In PR → Merged, so both later stage rules are
        // inapplicable even while the merged task remains in flight.
        linked_with(&store, &clock).await;
        let mut merged = snapshot("passing");
        merged.change.state = axle::delivery::engine::model::CrState::Merged;
        merged.change.merge_commit_sha = Some("merge12345".into());
        store_snapshot(&store, &merged).await;

        let report = pass(&store, &clock).run().await;
        assert_eq!(report.prs, 1);
        let rows = store
            .list_engine_actions(&EngineActionFilter {
                include_terminal_skips: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            !rows
                .iter()
                .any(|row| { row.rule == "release_stage" || row.rule == "deploy_stage" }),
            "unconfigured stage rules must not record decisions: {rows:?}"
        );
    }
);

store_matrix!(
    terminal_merged_pr_only_runs_pending_release_stage,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
        let project = owner.project.as_ref().unwrap();
        delivery
            .set_stages(
                project,
                vec![
                    DeliveryStage::InPr,
                    DeliveryStage::Merged,
                    DeliveryStage::Released,
                ],
            )
            .await
            .unwrap();
        tasks
            .complete(&owner, task, Completion::default())
            .await
            .unwrap();
        delivery.advance(task).await.unwrap();

        let mut merged = snapshot("passing");
        merged.change.state = axle::delivery::engine::model::CrState::Merged;
        merged.change.merge_commit_sha = Some("merge12345".into());
        store_snapshot(&store, &merged).await;

        let metered: Arc<dyn Store> =
            Arc::new(MeteredStore::new(store.clone(), Arc::new(Metrics::new())));
        let tally = Arc::new(StoreTally::default());
        let report = StoreTally::scope(tally.clone(), pass(&metered, &clock).run()).await;
        assert_eq!(report.prs, 1);
        let rows = store
            .list_engine_actions(&EngineActionFilter {
                include_terminal_skips: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].rule, "release_stage");
        assert_eq!(rows[0].seen_count, 1);
        assert_eq!(
            tally
                .top(100)
                .iter()
                .find(|m| m.method == "record_engine_action")
                .map(|m| m.calls),
            Some(1)
        );

        // The repeated identical Skip is still observed but does not rewrite the row.
        let second = StoreTally::scope(
            Arc::new(StoreTally::default()),
            pass(&metered, &clock).run(),
        )
        .await;
        assert_eq!(second.prs, 1);
        let rows = store
            .list_engine_actions(&EngineActionFilter {
                include_terminal_skips: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seen_count, 1);

        // Once an hour has elapsed, the unchanged Skip is refreshed once.
        clock.advance(Duration::hours(1));
        pass(&metered, &clock).run().await;
        let rows = store
            .list_engine_actions(&EngineActionFilter {
                include_terminal_skips: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rows[0].seen_count, 2);

        delivery.advance(task).await.unwrap();
        let settled_tally = Arc::new(StoreTally::default());
        let settled = StoreTally::scope(settled_tally.clone(), pass(&metered, &clock).run()).await;
        assert_eq!(settled.prs, 0, "final-stage PRs leave the linked set");
        assert!(
            settled_tally
                .top(100)
                .iter()
                .all(|m| m.method != "record_engine_action")
        );
    }
);

store_matrix!(
    terminal_merged_pr_at_last_stage_writes_no_rules,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
        tasks
            .complete(&owner, task, Completion::default())
            .await
            .unwrap();
        delivery.advance(task).await.unwrap();

        let mut merged = snapshot("passing");
        merged.change.state = axle::delivery::engine::model::CrState::Merged;
        merged.change.merge_commit_sha = Some("merge12345".into());
        store_snapshot(&store, &merged).await;
        let metered: Arc<dyn Store> =
            Arc::new(MeteredStore::new(store.clone(), Arc::new(Metrics::new())));
        let tally = Arc::new(StoreTally::default());
        let report = StoreTally::scope(tally.clone(), pass(&metered, &clock).run()).await;
        assert_eq!(report.prs, 0);
        assert!(
            tally
                .top(100)
                .iter()
                .all(|m| m.method != "record_engine_action")
        );
        assert!(
            store
                .list_engine_actions(&EngineActionFilter {
                    include_terminal_skips: true,
                    ..Default::default()
                })
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    terminal_merged_pr_without_release_only_runs_deploy_stage,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
        delivery
            .set_stages(
                owner.project.as_ref().unwrap(),
                vec![
                    DeliveryStage::InPr,
                    DeliveryStage::Merged,
                    DeliveryStage::Deployed,
                ],
            )
            .await
            .unwrap();
        tasks
            .complete(&owner, task, Completion::default())
            .await
            .unwrap();
        delivery.advance(task).await.unwrap();

        let mut merged = snapshot("passing");
        merged.change.state = axle::delivery::engine::model::CrState::Merged;
        merged.change.merge_commit_sha = Some("merge12345".into());
        store_snapshot(&store, &merged).await;

        let report = pass(&store, &clock).run().await;
        assert_eq!(report.prs, 1);
        let rows = store
            .list_engine_actions(&EngineActionFilter {
                include_terminal_skips: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].rule, "deploy_stage");
        assert_eq!(rows[0].decision, DecisionKind::Skip);
        assert!(rows[0].reason.contains("deployments have not been read"));
    }
);

store_matrix!(
    pass_drops_recently_settled_task_at_final_stage,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
        // Merged is the project's last stage, so a task that reaches it is no longer linked
        // for rule evaluation, even during the settled-follow window.
        tasks
            .complete(&owner, task, Completion::default())
            .await
            .unwrap();
        delivery.advance(task).await.unwrap();
        assert!(
            store
                .delivery_in_flight()
                .await
                .unwrap()
                .iter()
                .all(|f| f.task.id != task)
        );
        let mut s = snapshot("passing");
        s.change.state = axle::delivery::engine::model::CrState::Merged;
        s.change.merge_commit_sha = Some("mmmmmmmm1".into());
        store_snapshot(&store, &s).await;
        let r = pass(&store, &clock).run().await;
        assert_eq!(r.prs, 0, "the final-stage task is not decided");
        let diffs = store
            .list_shadow_diffs(&ShadowDiffFilter {
                rule: Some("stage_merged".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(diffs.is_empty());
        assert!(
            store
                .list_engine_actions(&EngineActionFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
        // It remains unlinked after the follow window too.
        clock.advance(Duration::hours(2));
        assert_eq!(pass(&store, &clock).run().await.prs, 0);
    }
);

store_matrix!(
    pass_old_only_auto_complete,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let task = linked(&store, &clock).await;
        store_snapshot(&store, &snapshot("failing")).await;
        // The old poller says it completed a clean stack on this head; the engine finds CI
        // failing there.
        store
            .append_task_event(&axle::domain::TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task,
                at: T0,
                actor: Actor::Human,
                kind: axle::domain::TaskEventKind::Done,
                note: None,
                payload: Some(serde_json::json!({ "auto": "clean_pr", "head_sha": "aaaaaaaa1" })),
            })
            .await
            .unwrap();
        pass(&store, &clock).run().await;
        clock.advance(Duration::minutes(16));
        pass(&store, &clock).run().await;
        let diffs = store
            .list_shadow_diffs(&ShadowDiffFilter {
                rule: Some("auto_complete".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].verdict, ShadowVerdict::OldOnly);
        assert_eq!(
            diffs[0].engine_reason,
            "not clean: CI is failing on PR #9 at aaaaaaa"
        );
        assert!(
            diffs[0]
                .old_reason
                .starts_with("auto-completed the clean stack at aaaaaaa")
        );
    }
);

store_matrix_raw!(
    pass_counts_a_siblings_carried_review,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, _owner, _tasks, delivery) = linked_with(&store, &clock).await;
        delivery
            .link_pr(Caller::Human, task, "https://github.com/acme/web/pull/10")
            .await
            .unwrap();
        // #9 is the lower PR, #10 stacks on it. The old poller carried #9's review to its
        // head after a rebase-only push (`review_diff_head`); #10 is approved on its head.
        raw.execute(
            "UPDATE task_prs SET head_ref = 'feat-a', base_ref = 'main', \
             review_diff_head = 'aaaaaaaa1', review_diff_hash = 'h9' WHERE number = 9",
        )
        .await;
        raw.execute(
            "UPDATE task_prs SET head_ref = 'feat-b', base_ref = 'feat-a' WHERE number = 10",
        )
        .await;
        let mut lower = snapshot("passing");
        lower.checks.items.clear();
        lower.change.source_branch = "feat-a".into();
        store_snapshot(&store, &lower).await;
        let mut top: PrSnapshot = lower.clone();
        top.change.number = 10;
        top.change.head_sha = "bbbbbbbb2".into();
        top.change.source_branch = "feat-b".into();
        top.change.target_branch = "feat-a".into();
        top.reviews
            .items
            .push(axle::delivery::engine::model::Review {
                id: None,
                reviewer: axle::delivery::engine::model::Person {
                    login: "rev".into(),
                    bot: false,
                },
                access: axle::delivery::engine::model::Access::Collaborator,
                verdict: axle::delivery::engine::model::Verdict::Approved,
                head_sha: Some("bbbbbbbb2".into()),
                submitted_at: Some(T0),
                comments: Some(0),
            });
        store_snapshot(&store, &top).await;
        // The old poller completed the clean stack from #10's head.
        store
            .append_task_event(&axle::domain::TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task,
                at: T0,
                actor: Actor::Human,
                kind: axle::domain::TaskEventKind::Done,
                note: None,
                payload: Some(serde_json::json!({ "auto": "clean_pr", "head_sha": "bbbbbbbb2" })),
            })
            .await
            .unwrap();
        pass(&store, &clock).run().await;
        let rows = store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("auto_complete".into()),
                number: Some(10),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].action_kind.as_deref(),
            Some("complete_clean"),
            "{}",
            rows[0].reason
        );
        clock.advance(Duration::minutes(16));
        pass(&store, &clock).run().await;
        let diffs = store
            .list_shadow_diffs(&ShadowDiffFilter {
                rule: Some("auto_complete".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let top_diff = diffs
            .iter()
            .find(|d| d.key.number == 10)
            .expect("a diff for the top PR");
        assert_eq!(top_diff.verdict, ShadowVerdict::Match, "{top_diff:?}");
    }
);

/// PR #9 clean on head `aaaaaaaa1`, approved there by `rev`.
fn clean_snapshot() -> PrSnapshot {
    use axle::delivery::engine::model::{Access, Person, Review, Verdict};
    let mut s = snapshot("passing");
    s.checks.items.clear();
    s.reviews.items.push(Review {
        id: None,
        reviewer: Person {
            login: "rev".into(),
            bot: false,
        },
        access: Access::Collaborator,
        verdict: Verdict::Approved,
        head_sha: Some("aaaaaaaa1".into()),
        submitted_at: Some(T0),
        comments: Some(0),
    });
    s
}

store_matrix!(blocked_task_with_clean_pr_wakes_owner_once, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let (task, owner, tasks, _) = linked_with(&store, &clock).await;
    tasks
        .block_with(
            &owner,
            task,
            BlockInput {
                ask: None,
                options: None,
                reason: Some("waiting for owner decision".into()),
                waiting_on: Some(WaitingOn::Human),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store_snapshot(&store, &clean_snapshot()).await;
    pass(&store, &clock).run().await;
    clock.advance(Duration::minutes(1));
    pass(&store, &clock).run().await;
    let rows = store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("blocked_clean_note".into()),
            number: Some(9),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].decision, DecisionKind::Action);
    assert_eq!(rows[0].action_kind.as_deref(), Some("note_blocked_clean"));
    let expected_key = format!("blocked_clean_note:github.com/acme/web#9@aaaaaaaa1:task:{task}");
    assert_eq!(
        rows[0].idempotency_key.as_deref(),
        Some(expected_key.as_str())
    );
});

store_matrix!(pass_holds_a_clean_stack_on_pending_specs, |store: Arc<
    dyn Store,
>| async move {
    use axle::domain::TaskEventKind;
    let clock = Arc::new(TestClock::new(T0));
    let task = linked(&store, &clock).await;
    store_snapshot(&store, &clean_snapshot()).await;
    // A plan with one spec, approved.
    let spec = serde_json::json!({"name": "login", "given": "g", "when": "w", "then": "t",
                                      "run": "cargo test login"});
    let plan = MessageId::new();
    for (kind, payload) in [
        (
            TaskEventKind::PlanSubmitted,
            serde_json::json!({"plan": plan, "specs": [spec]}),
        ),
        (
            TaskEventKind::PlanApproved,
            serde_json::json!({"plan": plan}),
        ),
    ] {
        store
            .append_task_event(&old_event(task, T0, kind, payload))
            .await
            .unwrap();
    }
    let auto_complete = || async {
        store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("auto_complete".into()),
                number: Some(9),
                ..Default::default()
            })
            .await
            .unwrap()
    };
    pass(&store, &clock).run().await;
    let rows = auto_complete().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].decision, DecisionKind::Skip, "{}", rows[0].reason);
    assert_eq!(rows[0].reason, "spec `login` is unreported at aaaaaaaa1");

    // `axl check` reports it passing on the head: the clean stack completes.
    store
        .append_task_event(&old_event(
            task,
            T0,
            TaskEventKind::Checked,
            serde_json::json!({"head": "aaaaaaaa1", "dirty": false, "passed": true,
                    "specs": [{"name": "login", "run": "cargo test login", "expect": "pass",
                               "passed": true}]}),
        ))
        .await
        .unwrap();
    clock.advance(Duration::minutes(1));
    pass(&store, &clock).run().await;
    assert!(
        auto_complete()
            .await
            .iter()
            .any(|r| r.action_kind.as_deref() == Some("complete_clean")),
        "{:?}",
        auto_complete().await
    );
});

fn old_event(
    task: TaskId,
    at: OffsetDateTime,
    kind: axle::domain::TaskEventKind,
    payload: serde_json::Value,
) -> axle::domain::TaskEvent {
    axle::domain::TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task,
        at,
        actor: Actor::Human,
        kind,
        note: None,
        payload: Some(payload),
    }
}

/// Complete then (maybe) reopen on one head: the engine completes the clean PR, the task is
/// completed (the old poller's clean completion recorded), then new findings arrive when
/// `engine_reopens` and the old poller's `reopened` event is recorded when `old_reopens`.
/// Returns the verdicts of the completion and the reopen comparisons.
async fn complete_then_reopen(
    store: &Arc<dyn Store>,
    engine_reopens: bool,
    old_reopens: bool,
) -> (Option<ShadowVerdict>, Option<ShadowVerdict>) {
    complete_then_reopen_on(store, engine_reopens, old_reopens, false).await
}

/// `complete_then_reopen`; with `move_head`, the PR moves to a new head right after the
/// reopen, so only the window sweep can close the first head's comparisons.
async fn complete_then_reopen_on(
    store: &Arc<dyn Store>,
    engine_reopens: bool,
    old_reopens: bool,
    move_head: bool,
) -> (Option<ShadowVerdict>, Option<ShadowVerdict>) {
    use axle::delivery::engine::model::{Comment, Person, Thread};
    use axle::domain::TaskEventKind;
    let clock = Arc::new(TestClock::new(T0));
    let (task, owner, tasks, _delivery) = linked_with(store, &clock).await;
    store_snapshot(store, &clean_snapshot()).await;
    pass(store, &clock).run().await;
    tasks
        .complete(&owner, task, Completion::default())
        .await
        .unwrap();
    store
        .append_task_event(&old_event(
            task,
            T0,
            TaskEventKind::Done,
            serde_json::json!({ "auto": "clean_pr", "head_sha": "aaaaaaaa1" }),
        ))
        .await
        .unwrap();
    clock.advance(Duration::minutes(5));
    if engine_reopens {
        let mut s = clean_snapshot();
        s.threads.items.push(Thread {
            last: None,
            replies: Vec::new(),
            resolved: false,
            outdated: false,
            side: None,
            path: None,
            line: None,
            number: None,
            repliers: Vec::new(),
            first: Some(Comment {
                id: "t1".into(),
                author: Some(Person {
                    login: "rev".into(),
                    bot: false,
                }),
                body: "fix this".into(),
                created_at: T0 + Duration::minutes(4),
                url: None,
                reply: None,
            }),
        });
        store_snapshot(store, &s).await;
    }
    if old_reopens {
        store
            .append_task_event(&old_event(
                task,
                T0 + Duration::minutes(5),
                TaskEventKind::Reopened,
                serde_json::json!({ "number": 9, "head_sha": "aaaaaaaa1", "threads": 1 }),
            ))
            .await
            .unwrap();
    }
    pass(store, &clock).run().await;
    if move_head {
        let mut s = clean_snapshot();
        s.change.head_sha = "cccccccc3".into();
        store_snapshot(store, &s).await;
    }
    clock.advance(Duration::minutes(30));
    pass(store, &clock).run().await;
    let diffs = store
        .list_shadow_diffs(&ShadowDiffFilter {
            rule: Some("auto_complete".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let of = |rule: &str| {
        diffs
            .iter()
            .find(|d| d.rule == rule && d.head_sha == "aaaaaaaa1")
            .map(|d| d.verdict)
    };
    (of("auto_complete"), of("auto_complete:reopen"))
}

store_matrix!(
    pass_compares_an_old_only_reopen,
    |store: Arc<dyn Store>| async move {
        assert_eq!(
            complete_then_reopen(&store, false, true).await,
            (Some(ShadowVerdict::Match), Some(ShadowVerdict::OldOnly))
        );
    }
);

store_matrix!(pass_matches_a_reopen_on_both_sides, |store: Arc<
    dyn Store,
>| async move {
    assert_eq!(
        complete_then_reopen(&store, true, true).await,
        (Some(ShadowVerdict::Match), Some(ShadowVerdict::Match))
    );
});

store_matrix!(pass_compares_an_engine_only_reopen, |store: Arc<
    dyn Store,
>| async move {
    assert_eq!(
        complete_then_reopen(&store, true, false).await,
        (Some(ShadowVerdict::Match), Some(ShadowVerdict::EngineOnly))
    );
});

store_matrix!(
    pass_closes_a_comparison_whose_head_moved_inside_the_window,
    |store: Arc<dyn Store>| async move {
        // CI failed on head aaaa (the engine decided to note it), then head bbbb arrived
        // within the window. The per-PR pass only reads bbbb now; the aaaa comparison is still
        // closed once its window runs out.
        let clock = Arc::new(TestClock::new(T0));
        linked(&store, &clock).await;
        store_snapshot(&store, &snapshot("failing")).await;
        pass(&store, &clock).run().await;
        let ci_for = |store: Arc<dyn Store>, head: &'static str| async move {
            store
                .list_shadow_diffs(&ShadowDiffFilter {
                    rule: Some("ci_note".into()),
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_iter()
                .filter(|d| d.head_sha == head)
                .collect::<Vec<_>>()
        };
        assert!(ci_for(store.clone(), "aaaaaaaa1").await.is_empty());
        clock.advance(Duration::minutes(5));
        let mut moved = snapshot("passing");
        moved.change.head_sha = "bbbbbbbb2".into();
        store_snapshot(&store, &moved).await;
        pass(&store, &clock).run().await;
        assert!(ci_for(store.clone(), "aaaaaaaa1").await.is_empty());
        clock.advance(SHADOW_WINDOW);
        pass(&store, &clock).run().await;
        let old = ci_for(store.clone(), "aaaaaaaa1").await;
        assert_eq!(old.len(), 1, "{old:?}");
        assert_eq!(old[0].verdict, ShadowVerdict::EngineOnly);
    }
);

store_matrix!(
    pass_closes_a_pending_reopen_after_the_completion_diff,
    |store: Arc<dyn Store>| async move {
        // The completion was compared already; the reopen's window was still open when the
        // head moved on. The sweep closes the reopen on its own key.
        assert_eq!(
            complete_then_reopen_on(&store, true, false, true).await,
            (Some(ShadowVerdict::Match), Some(ShadowVerdict::EngineOnly))
        );
    }
);

/// A Codex review by the bot on `head` with `comments` review comments, at `at`.
fn codex_review(head: &str, comments: i64, at: OffsetDateTime) -> Review {
    Review {
        id: None,
        reviewer: Person {
            login: "chatgpt-codex-connector[bot]".into(),
            bot: true,
        },
        access: Access::None,
        verdict: Verdict::Commented,
        head_sha: Some(head.into()),
        submitted_at: Some(at),
        comments: Some(comments),
    }
}

store_matrix!(
    pass_compares_the_engines_first_decision_not_a_later_skip,
    |store: Arc<dyn Store>| async move {
        // T0: Codex's last round (on an earlier commit) had findings and head H is not
        // reviewed, so the engine decides a round is due. Codex then answers on H (asked by
        // someone else), and the rule skips. The diff says the engine decided at T0 (not
        // when it was last compared), and its newest decision is the skip.
        let clock = Arc::new(TestClock::new(T0));
        linked(&store, &clock).await;
        let mut first = snapshot("passing");
        first
            .reviews
            .items
            .push(codex_review("0ld00000", 2, T0 - Duration::hours(1)));
        store_snapshot(&store, &first).await;
        pass(&store, &clock).run().await;
        let rounds = |store: Arc<dyn Store>| async move {
            store
                .list_engine_actions(&EngineActionFilter {
                    rule: Some("review_round".into()),
                    ..Default::default()
                })
                .await
                .unwrap()
        };
        let rows = rounds(store.clone()).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].decision, DecisionKind::Action, "{rows:?}");
        assert_eq!(
            rows[0].detail["snapshot_taken_at"], "2026-12-09T09:00:00Z",
            "the decision records the snapshot it saw"
        );
        let decided = rows[0].id;

        clock.advance(Duration::minutes(14));
        let mut answered = first.clone();
        answered
            .reviews
            .items
            .push(codex_review("aaaaaaaa1", 0, T0 + Duration::minutes(14)));
        answered.taken_at = T0 + Duration::minutes(14);
        store_snapshot(&store, &answered).await;
        clock.advance(Duration::minutes(6));
        pass(&store, &clock).run().await;

        let rows = rounds(store.clone()).await;
        let newest = rows.iter().max_by_key(|r| r.last_seen_at).unwrap();
        assert_eq!(newest.decision, DecisionKind::Skip, "{rows:?}");
        assert!(newest.reason.starts_with("Codex reviewed head"), "{rows:?}");
        let diffs = store
            .list_shadow_diffs(&ShadowDiffFilter {
                rule: Some("review_round".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(diffs.len(), 1, "{diffs:?}");
        let d = &diffs[0];
        assert_eq!(d.engine_action_id, Some(decided));
        assert_eq!(d.decided_at, Some(T0));
        assert_eq!(d.last_seen_at, T0 + Duration::minutes(20));
        // The old side is what the old poller itself did: it asked for no round, so the
        // engine's request is engine-only, though someone else asked and Codex answered.
        assert_eq!(d.verdict, ShadowVerdict::EngineOnly, "{d:?}");
        assert!(d.old_reason.starts_with("no round requested"), "{d:?}");
    }
);

store_matrix!(
    pass_skips_an_open_pr_whose_snapshot_is_stale,
    |store: Arc<dyn Store>| async move {
        // The drain has not refreshed the snapshot for longer than the pass allows: nothing
        // is decided on it, until a fresh one is stored.
        let clock = Arc::new(TestClock::new(T0 + Duration::minutes(25)));
        linked(&store, &clock).await;
        store_snapshot(&store, &snapshot("failing")).await;
        let r = pass(&store, &clock)
            .with_max_snapshot_age(Duration::minutes(20))
            .run()
            .await;
        assert_eq!((r.prs, r.stale), (0, 1));
        assert!(
            store
                .list_engine_actions(&EngineActionFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
        let mut fresh = snapshot("failing");
        fresh.taken_at = T0 + Duration::minutes(10);
        store_snapshot(&store, &fresh).await;
        let r = pass(&store, &clock)
            .with_max_snapshot_age(Duration::minutes(20))
            .run()
            .await;
        assert_eq!((r.prs, r.stale), (1, 0));
    }
);

// ---------------------------------------------------------------- stack_register's context

/// Links PR `number` (`source` into `target`) to `task`, records its branches, and stores
/// its engine snapshot with a read stack view: in `stack` (`(number, members)`) or in none.
async fn stacked_pr(
    store: &Arc<dyn Store>,
    delivery: &DeliveryService,
    task: TaskId,
    number: i64,
    source: &str,
    target: &str,
    stack: Option<(i64, &[i64])>,
) {
    // `linked_with` already linked PR #9 to its task.
    if number != 9 {
        delivery
            .link_pr(
                Caller::Human,
                task,
                &format!("https://github.com/acme/web/pull/{number}"),
            )
            .await
            .unwrap();
    }
    store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web".into(),
                number,
                state: axle::domain::PrState::Open,
                title: String::new(),
                head_ref: source.into(),
                head_sha: format!("{number:0>9}"),
                base_ref: target.into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            T0,
        )
        .await
        .unwrap();
    let mut s = snapshot("passing");
    s.change.number = number;
    s.change.source_branch = source.into();
    s.change.target_branch = target.into();
    s.change.head_sha = format!("{number:0>9}");
    s.checks.items.clear();
    s.stack = Some(axle::delivery::engine::model::StackView {
        read_at: s.taken_at,
        since: None,
        membership: stack.map(
            |(n, members)| axle::delivery::engine::model::StackMembership {
                number: n,
                position: members.iter().position(|m| *m == number).unwrap() + 1,
                size: members.len(),
                open: true,
                members: members.to_vec(),
            },
        ),
    });
    store_snapshot(store, &s).await;
}

/// A second task in the same project (its PRs are another task's).
async fn other_task(tasks: &TaskService, owner: &Resolved) -> TaskId {
    tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: owner.project.as_ref().unwrap().id,
                title: "other".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap()
        .id
}

/// `stack_register`'s engine actions on PR `number`.
async fn register_rows(store: &Arc<dyn Store>, number: i64) -> Vec<axle::store::EngineAction> {
    store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("stack_register".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.key.number == number)
        .collect()
}

/// The engine snapshot of an open PR `number` (`source` into `target`) linked to no task,
/// its stack view read and showing no stack, taken at T0 by a complete repository read
/// that started a minute before (logged here too).
async fn unlinked_pr(store: &Arc<dyn Store>, number: i64, source: &str, target: &str) {
    repo_read(store, T0 - Duration::minutes(1), true, false).await;
    let mut s = snapshot("passing");
    s.change.number = number;
    s.change.source_branch = source.into();
    s.change.target_branch = target.into();
    s.change.head_sha = format!("{number:0>9}");
    s.checks.items.clear();
    s.stack = Some(axle::delivery::engine::model::StackView {
        read_at: s.taken_at,
        since: None,
        membership: None,
    });
    store_snapshot(store, &s).await;
}

/// The reasons rule `rule` recorded for PR `number`.
async fn reasons(store: &Arc<dyn Store>, rule: &str, number: i64) -> Vec<String> {
    store
        .list_engine_actions(&EngineActionFilter {
            rule: Some(rule.into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.key.number == number)
        .map(|r| r.reason)
        .collect()
}

// PR #9 (feat/c) targets feat/b, the head of open PR #2 that no task links: the pass finds
// #2 by its head branch, and the stack rules name it as an unlinked base.
store_matrix!(pass_stacks_on_an_unlinked_open_base, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let (task, _owner, _tasks, delivery) = linked_with(&store, &clock).await;
    unlinked_pr(&store, 2, "feat/b", "main").await;
    stacked_pr(&store, &delivery, task, 9, "feat/c", "feat/b", None).await;
    pass(&store, &clock).run().await;
    let rows = register_rows(&store, 9).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    // No write credential in the pass: the create is the `gh stack` command note.
    assert_eq!(
        rows[0].action_kind.as_deref(),
        Some("note_stack_command"),
        "{rows:?}"
    );
    assert_eq!(
        rows[0].reason,
        "register PRs #2, #9 as a stack on `main`; no write credential: tell the owner the gh \
         stack commands; base is #2 (not linked to a task)"
    );
    assert_eq!(
        reasons(&store, "stack_retarget", 9).await,
        vec![
            "parent PR #2 is open; nothing to retarget yet; base is #2 (not linked to a task)"
                .to_string()
        ]
    );
});

/// A repository-level observation of acme/web starting at `at`.
async fn repo_read(store: &Arc<dyn Store>, at: OffsetDateTime, ok: bool, truncated: bool) {
    let k = PrKey { number: 0, ..key() };
    store
        .record_engine_observation(&axle::store::NewEngineObservation {
            id: uuid::Uuid::now_v7(),
            key: &k,
            reason: axle::store::WorkReason::Reconcile,
            attempt: 0,
            started_at: at,
            finished_at: at,
            duration_ms: 1,
            outcome: if ok {
                axle::store::ObserveOutcome::Ok
            } else {
                axle::store::ObserveOutcome::Failed
            },
            error_class: (!ok).then_some("forge"),
            error: (!ok).then_some("boom"),
            prs_read: 1,
            written: 1,
            truncated,
            source: &axle::store::Source::new(axle::store::WorkOrigin::Reconcile, None),
        })
        .await
        .unwrap();
}

/// A forge that answers `observe_one` from a script and counts the reads; `observe_repo` is
/// never called by a rule pass.
struct Rereads {
    answers:
        std::sync::Mutex<std::collections::HashMap<i64, Result<Option<PrSnapshot>, ObserveError>>>,
    calls: std::sync::Mutex<Vec<i64>>,
}

impl Rereads {
    fn new(answers: Vec<(i64, Result<Option<PrSnapshot>, ObserveError>)>) -> Arc<Self> {
        Arc::new(Self {
            answers: std::sync::Mutex::new(answers.into_iter().collect()),
            calls: std::sync::Mutex::default(),
        })
    }

    fn calls(&self) -> Vec<i64> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Forge for Rereads {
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
        unreachable!("a rule pass reads one PR at a time")
    }
    async fn observe_one(
        &self,
        _: &ForgeRepo,
        number: i64,
        _: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError> {
        self.calls.lock().unwrap().push(number);
        self.answers
            .lock()
            .unwrap()
            .get(&number)
            .cloned()
            .unwrap_or(Ok(None))
    }
}

/// Unlinked PR #2 (feat/b into main) as a re-read shows it: `state`, read at `at`, with no
/// stack view (a single read has none).
fn reread(state: CrState, at: OffsetDateTime) -> PrSnapshot {
    let mut s = snapshot("passing");
    s.change.number = 2;
    s.change.source_branch = "feat/b".into();
    s.change.state = state;
    s.change.head_sha = format!("{:0>9}", 2);
    s.checks.items.clear();
    s.taken_at = at;
    s
}

/// The stack rules' reasons for PR #9 (feat/c into feat/b, the head of unlinked PR #2 stored
/// open at T0), after the repository reads `reads` (`(ok, truncated)`, a minute apart from
/// T0 + 1 min), with `forge` re-reading #2 (`None`: no forge).
async fn after_reads(
    store: &Arc<dyn Store>,
    reads: &[(bool, bool)],
    forge: Option<Arc<Rereads>>,
) -> Vec<String> {
    let clock = Arc::new(TestClock::new(T0 + Duration::minutes(10)));
    let (task, _owner, _tasks, delivery) = linked_with(store, &clock).await;
    unlinked_pr(store, 2, "feat/b", "main").await;
    stacked_pr(store, &delivery, task, 9, "feat/c", "feat/b", None).await;
    for (i, (ok, truncated)) in (1..).zip(reads) {
        repo_read(store, T0 + Duration::minutes(i), *ok, *truncated).await;
    }
    let mut p = pass(store, &clock);
    if let Some(f) = forge {
        p = p.with_forge(f);
    }
    p.run().await;
    [
        reasons(store, "stack_register", 9).await,
        reasons(store, "stack_retarget", 9).await,
    ]
    .concat()
}

fn names_base(reasons: &[String]) -> bool {
    reasons
        .iter()
        .any(|r| r.contains("base is #2 (not linked to a task)"))
}

// The unlinked base's open snapshot is older than the newest complete repository read: it
// left the open list (merged or closed unseen), so it is no parent, and it is not read.
store_matrix!(
    pass_drops_an_unlinked_base_the_last_read_missed,
    |store: Arc<dyn Store>| async move {
        let forge = Rereads::new(vec![]);
        let r = after_reads(&store, &[(true, false)], Some(forge.clone())).await;
        assert!(!names_base(&r), "{r:?}");
        assert!(forge.calls().is_empty());
    }
);

// A failed newest read did not refresh the base: it is read again, once for the pass, and
// taken when it is still open. An open answer is not stored, so the next pass reads it
// again rather than taking it for a repository read's.
store_matrix!(
    pass_rereads_an_unlinked_base_after_a_failed_read,
    |store: Arc<dyn Store>| async move {
        let forge = Rereads::new(vec![(
            2,
            Ok(Some(reread(CrState::Open, T0 + Duration::minutes(10)))),
        )]);
        let r = after_reads(&store, &[(false, false)], Some(forge.clone())).await;
        assert!(names_base(&r), "{r:?}");
        assert_eq!(forge.calls(), vec![2]);
        // The re-read has no stack view: the stack is not registered on an old one.
        assert!(
            r.iter().any(|x| x
                == "stack membership of PR #2 not read yet; base is #2 (not linked to a task)"),
            "{r:?}"
        );
        let stored = store
            .pr_snapshot(&PrKey { number: 2, ..key() })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.taken_at, T0);
        let clock = Arc::new(TestClock::new(T0 + Duration::minutes(20)));
        pass(&store, &clock).with_forge(forge.clone()).run().await;
        assert_eq!(forge.calls(), vec![2, 2], "read again on the next pass");
    }
);

// A repository with more open PRs than one pass reads: every read is truncated (the top
// pass hits the page cap, the next goes on from its cursor), so none proves the base left
// the open list. Re-read, the base shows closed and is not taken; the reasons say why.
store_matrix!(
    pass_does_not_take_a_closed_unlinked_base_in_a_large_repo,
    |store: Arc<dyn Store>| async move {
        // 120 other open PRs, none on feat/b.
        for n in 100..220 {
            unlinked_pr(&store, n, &format!("feat/x{n}"), "main").await;
        }
        let forge = Rereads::new(vec![(
            2,
            Ok(Some(reread(CrState::Closed, T0 + Duration::minutes(10)))),
        )]);
        let r = after_reads(
            &store,
            &[(true, true), (true, true), (true, true)],
            Some(forge.clone()),
        )
        .await;
        assert!(!names_base(&r), "{r:?}");
        assert!(
            r.iter().any(|x| x.contains(
                "#2 on `feat/b` (not linked to a task) not taken: re-read, it is closed"
            )),
            "{r:?}"
        );
        assert_eq!(forge.calls(), vec![2], "one read for the pass");
    }
);

// Re-read, the base turns out to come from a fork (its head branch only shares the name):
// it is not taken.
store_matrix!(
    pass_drops_an_unlinked_base_a_reread_shows_from_a_fork,
    |store: Arc<dyn Store>| async move {
        let mut fork = reread(CrState::Open, T0 + Duration::minutes(10));
        fork.change.cross_repository = Some(true);
        let forge = Rereads::new(vec![(2, Ok(Some(fork)))]);
        let r = after_reads(&store, &[(true, true)], Some(forge)).await;
        assert!(!names_base(&r), "{r:?}");
        assert!(
            r.iter()
                .any(|x| x.contains("not taken: re-read, its head is not in this repository")),
            "{r:?}"
        );
    }
);

// Without a forge to read it again, a base the newest read did not refresh is not taken.
store_matrix!(pass_skips_an_unlinked_base_without_a_forge, |store: Arc<
    dyn Store,
>| async move {
    let r = after_reads(&store, &[(true, true)], None).await;
    assert!(!names_base(&r), "{r:?}");
    assert!(
        r.iter()
            .any(|x| x.contains("not re-read (no forge read here)")),
        "{r:?}"
    );
});

// A re-read refused for a capped budget is no proof either way: the base is not taken, and
// the reasons name the cap.
store_matrix!(
    pass_skips_an_unlinked_base_it_cannot_reread,
    |store: Arc<dyn Store>| async move {
        let forge = Rereads::new(vec![(
            2,
            Err(ObserveError::BudgetCapped {
                until: T0 + Duration::hours(1),
            }),
        )]);
        let r = after_reads(&store, &[(true, true)], Some(forge)).await;
        assert!(!names_base(&r), "{r:?}");
        assert!(
            r.iter()
                .any(|x| x.contains("not re-read: request budget capped until")),
            "{r:?}"
        );
    }
);

// Two unlinked PRs on the base branch: the higher one left the open list unseen, the lower
// one is open and was refreshed. The lower one is the parent.
store_matrix!(
    pass_finds_the_open_unlinked_base_past_a_stale_one,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, _owner, _tasks, delivery) = linked_with(&store, &clock).await;
        unlinked_pr(&store, 4, "feat/b", "main").await;
        unlinked_pr(&store, 2, "feat/b", "main").await;
        stacked_pr(&store, &delivery, task, 9, "feat/c", "feat/b", None).await;
        repo_read(&store, T0 + Duration::minutes(1), true, false).await;
        let mut fresh = snapshot("passing");
        fresh.change.number = 2;
        fresh.change.source_branch = "feat/b".into();
        fresh.change.head_sha = format!("{:0>9}", 2);
        fresh.checks.items.clear();
        fresh.stack = Some(axle::delivery::engine::model::StackView {
            read_at: T0 + Duration::minutes(2),
            since: None,
            membership: None,
        });
        fresh.taken_at = T0 + Duration::minutes(2);
        store_snapshot(&store, &fresh).await;
        pass(&store, &clock).run().await;
        assert_eq!(
            reasons(&store, "stack_retarget", 9).await,
            vec![
                "parent PR #2 is open; nothing to retarget yet; base is #2 (not linked to a task)"
                    .to_string()
            ]
        );
    }
);

// The linked PR on the base branch merged and the branch was reused by an open PR no task
// links: the open one is the parent.
store_matrix!(
    pass_prefers_an_open_unlinked_base_over_a_merged_linked_one,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
        let other = other_task(&tasks, &owner).await;
        stacked_pr(&store, &delivery, other, 1, "feat/b", "main", None).await;
        let mut merged = snapshot("passing");
        merged.change.number = 1;
        merged.change.source_branch = "feat/b".into();
        merged.change.state = axle::delivery::engine::model::CrState::Merged;
        merged.taken_at = T0 + Duration::seconds(1);
        store_snapshot(&store, &merged).await;
        unlinked_pr(&store, 2, "feat/b", "main").await;
        stacked_pr(&store, &delivery, task, 9, "feat/c", "feat/b", None).await;
        pass(&store, &clock).run().await;
        assert_eq!(
            reasons(&store, "stack_retarget", 9).await,
            vec![
                "parent PR #2 is open; nothing to retarget yet; base is #2 (not linked to a task)"
                    .to_string()
            ]
        );
    }
);

// The unlinked base #2 (feat/b) has another open child no task links (#4): the two are
// siblings a linear stack cannot hold, so #9 is not registered on #2.
store_matrix!(
    pass_sees_unlinked_siblings_under_an_unlinked_base,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, _owner, _tasks, delivery) = linked_with(&store, &clock).await;
        unlinked_pr(&store, 2, "feat/b", "main").await;
        unlinked_pr(&store, 4, "feat/d", "feat/b").await;
        stacked_pr(&store, &delivery, task, 9, "feat/c", "feat/b", None).await;
        pass(&store, &clock).run().await;
        assert_eq!(
            reasons(&store, "stack_register", 9).await,
            vec![
                "siblings #4, #9 on feat/b: #4 is not linked to a task, so Axle does not order \
             them; the owner decides; base is #2 (not linked to a task)"
                    .to_string()
            ]
        );
        // No ordering round: no pass would ever tell #4 to move.
        let asks: Vec<_> = store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("stack_order".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.action_kind.is_some())
            .collect();
        assert!(asks.is_empty(), "{asks:?}");
    }
);

/// The stack rules' reasons for PR #9 (feat/c into `base`), with open unlinked PR #2
/// whose head is `base` and whose `cross_repository` is `cross`.
async fn on_head_of(store: &Arc<dyn Store>, base: &str, cross: Option<bool>) -> Vec<String> {
    let clock = Arc::new(TestClock::new(T0));
    let (task, _owner, _tasks, delivery) = linked_with(store, &clock).await;
    unlinked_pr(store, 2, base, "main").await;
    let mut s = store
        .pr_snapshot(&PrKey { number: 2, ..key() })
        .await
        .unwrap()
        .map(|s| PrSnapshot::from_stored(&s).unwrap())
        .unwrap();
    s.change.cross_repository = cross;
    store_snapshot(store, &s).await;
    stacked_pr(store, &delivery, task, 9, "feat/c", base, None).await;
    pass(store, &clock).run().await;
    [
        reasons(store, "stack_register", 9).await,
        reasons(store, "stack_retarget", 9).await,
    ]
    .concat()
}

// An open fork PR whose head branch is named `main` (into upstream `main`): a PR targeting
// `main` is not stacked on it. Nor on one whose snapshot does not say where its head is
// (read before the field existed).
store_matrix!(
    pass_never_stacks_on_a_fork_head_of_the_same_name,
    |store: Arc<dyn Store>| async move {
        let r = on_head_of(&store, "main", Some(true)).await;
        assert!(
            r.iter().all(|x| !x.contains("not linked to a task")),
            "{r:?}"
        );
    }
);

store_matrix!(
    pass_skips_an_unlinked_base_of_unknown_origin,
    |store: Arc<dyn Store>| async move {
        let r = on_head_of(&store, "feat/b", None).await;
        assert!(r.iter().all(|x| !x.contains("base is #2")), "{r:?}");
    }
);

// The same PR with its head in the repository itself is the parent.
store_matrix!(pass_stacks_on_a_same_repo_unlinked_head, |store: Arc<
    dyn Store,
>| async move {
    let r = on_head_of(&store, "feat/b", Some(false)).await;
    assert!(
        r.iter()
            .any(|x| x.contains("base is #2 (not linked to a task)")),
        "{r:?}"
    );
});

// A fork PR targeting the unlinked base's branch is a sibling all the same: its head is
// elsewhere, its base is here.
store_matrix!(pass_counts_a_fork_child_as_a_sibling, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let (task, _owner, _tasks, delivery) = linked_with(&store, &clock).await;
    unlinked_pr(&store, 2, "feat/b", "main").await;
    unlinked_pr(&store, 4, "main", "feat/b").await;
    let mut fork = store
        .pr_snapshot(&PrKey { number: 4, ..key() })
        .await
        .unwrap()
        .map(|s| PrSnapshot::from_stored(&s).unwrap())
        .unwrap();
    fork.change.cross_repository = Some(true);
    store_snapshot(&store, &fork).await;
    stacked_pr(&store, &delivery, task, 9, "feat/c", "feat/b", None).await;
    pass(&store, &clock).run().await;
    let r = reasons(&store, "stack_register", 9).await;
    assert_eq!(r.len(), 1, "{r:?}");
    assert!(
        r[0].starts_with("siblings #4, #9 on feat/b: #4 is not linked to a task"),
        "{r:?}"
    );
});

// A closed PR on the base branch is no fallback parent, and a linked PR there is never
// named as unlinked.
store_matrix!(pass_ignores_a_closed_unlinked_base, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let (task, _owner, _tasks, delivery) = linked_with(&store, &clock).await;
    let mut closed = snapshot("passing");
    closed.change.number = 2;
    closed.change.source_branch = "feat/b".into();
    closed.change.state = axle::delivery::engine::model::CrState::Closed;
    store_snapshot(&store, &closed).await;
    stacked_pr(&store, &delivery, task, 9, "feat/c", "feat/b", None).await;
    pass(&store, &clock).run().await;
    let all: Vec<String> = [
        reasons(&store, "stack_register", 9).await,
        reasons(&store, "stack_retarget", 9).await,
    ]
    .concat();
    assert!(!all.is_empty());
    assert!(
        all.iter().all(|r| !r.contains("not linked to a task")),
        "{all:?}"
    );
});

// A→main, B→A, D→A (another task's PRs), C→B (PR #9): the pass hands the rule B's sibling D,
// so C does not register [A, B, C].
store_matrix!(pass_finds_siblings_throughout_the_chain, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
    let other = other_task(&tasks, &owner).await;
    stacked_pr(&store, &delivery, other, 1, "feat/a", "main", None).await;
    stacked_pr(&store, &delivery, other, 2, "feat/b", "feat/a", None).await;
    stacked_pr(&store, &delivery, other, 4, "feat/d", "feat/a", None).await;
    stacked_pr(&store, &delivery, task, 9, "feat/c", "feat/b", None).await;
    pass(&store, &clock).run().await;
    let rows = register_rows(&store, 9).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].reason,
        "siblings #2, #4 on feat/a: waiting for the order"
    );
});

// The child (PR #9) moved onto main while its former parent (#5, another task's PR) stays
// open below it in stack #40: the pass finds #5 from the stack's members and unstacks (here,
// without a write credential, as the command note).
store_matrix!(
    pass_resolves_the_former_parent_across_tasks,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
        let other = other_task(&tasks, &owner).await;
        stacked_pr(
            &store,
            &delivery,
            other,
            5,
            "feat/b",
            "main",
            Some((40, &[5, 9])),
        )
        .await;
        stacked_pr(
            &store,
            &delivery,
            task,
            9,
            "feat/c",
            "main",
            Some((40, &[5, 9])),
        )
        .await;
        pass(&store, &clock).run().await;
        let rows = register_rows(&store, 9).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        // No write credential in the pass: the unstack is the `gh stack` command note.
        assert_eq!(
            rows[0].action_kind.as_deref(),
            Some("note_stack_command"),
            "{rows:?}"
        );
        assert!(
            rows[0]
                .reason
                .starts_with("PR #9 now targets `main`, not the branch of PR #5 below it"),
            "{rows:?}"
        );
    }
);

// A task marked done with PR #9 still open; a later link in another repository delivers
// independently, without being held back by the earlier PR.
store_matrix!(
    a_late_link_is_not_held_by_a_pr_from_before_done,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
        tasks
            .complete(&owner, task, Completion::default())
            .await
            .unwrap();
        clock.advance(Duration::minutes(1));
        delivery.mark_done(task).await.unwrap();
        store_snapshot(&store, &snapshot("passing")).await;
        clock.advance(Duration::minutes(1));
        store
            .upsert_project("github.com/acme/api", "api", T0)
            .await
            .unwrap();
        delivery
            .link_pr(Caller::Human, task, "https://github.com/acme/api/pull/3")
            .await
            .unwrap();
        let mut api = snapshot("passing");
        api.repo.path = "acme/api".into();
        api.change.number = 3;
        api.change.state = axle::delivery::engine::model::CrState::Merged;
        api.change.merge_commit_sha = Some("mmmmmmmm3".into());
        api.change.merged_at = Some(T0 + Duration::minutes(2));
        store_snapshot(&store, &api).await;
        pass(&store, &clock).run().await;
        let rows = store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("stage_merged".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|r| r.key.repo_path == "acme/api" && r.key.number == 3)
            .expect("the late link is decided");
        assert_eq!(row.decision, DecisionKind::Action, "{}", row.reason);
    }
);

// A PR linked before ordinary completion into `delivering` stays in the stack when a second
// PR is linked afterwards; the unresolved first PR blocks the second one's Merged stage.
store_matrix!(
    pre_completion_pr_remains_in_stack_after_another_pr_is_linked,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (task, owner, tasks, delivery) = linked_with(&store, &clock).await;
        tasks
            .complete(&owner, task, Completion::default())
            .await
            .unwrap();
        delivery
            .link_pr(Caller::Human, task, "https://github.com/acme/web/pull/10")
            .await
            .unwrap();
        assert!(
            store
                .delivery_in_flight()
                .await
                .unwrap()
                .iter()
                .any(|row| row.task.id == task && row.pr.number == Some(9)),
            "the pre-completion PR remains in delivery tracking"
        );
        store_snapshot(&store, &snapshot("passing")).await;
        let mut second = snapshot("passing");
        second.change.number = 10;
        second.change.state = axle::delivery::engine::model::CrState::Merged;
        second.change.merge_commit_sha = Some("mmmmmmmm10".into());
        second.change.merged_at = Some(T0 + Duration::minutes(1));
        store_snapshot(&store, &second).await;
        pass(&store, &clock).run().await;
        let rows = store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("stage_merged".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|r| r.key.number == 10)
            .expect("PR #10 is decided");
        assert_eq!(row.decision, DecisionKind::Skip, "{}", row.reason);
        assert!(
            row.reason.contains("stack") || row.reason.contains("PR #9"),
            "{}",
            row.reason
        );
    }
);

store_matrix!(pass_queues_a_read_for_a_stale_needed_field, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    linked(&store, &clock).await;
    let mut s = snapshot("failing");
    s.stale
        .insert(axle::delivery::engine::model::SnapField::Checks);
    store_snapshot(&store, &s).await;
    assert!(store.engine_work(&pr9()).await.unwrap().is_none());
    pass(&store, &clock).run().await;
    let rows = store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("ci_note".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].decision, DecisionKind::Skip);
    assert_eq!(rows[0].reason, "needs a fresh read: checks");
    let w = store
        .engine_work(&pr9())
        .await
        .unwrap()
        .expect("a read is queued");
    assert_eq!(w.reason, axle::store::WorkReason::Reconcile);
});

store_matrix!(
    a_read_a_rule_asks_for_keeps_a_later_not_before,
    |store: Arc<dyn Store>| async move {
        use axle::delivery::engine::queue::enqueue_read;
        use axle::store::WorkEnd;
        let k = pr9();
        enqueue_read(&*store, &k, T0).await.unwrap();
        let w = store
            .claim_engine_work(T0, Duration::minutes(5))
            .await
            .unwrap()
            .unwrap();
        let backoff = T0 + Duration::minutes(30);
        assert!(
            store
                .finish_engine_work(
                    w.id,
                    w.lease_token.unwrap(),
                    WorkEnd::Retry {
                        not_before: backoff,
                        error_class: "budget_capped",
                        error: "budget spent",
                    },
                    T0,
                )
                .await
                .unwrap()
        );
        let soon = T0 + Duration::minutes(1);
        assert_eq!(
            enqueue_read(&*store, &k, soon).await.unwrap().not_before,
            backoff
        );
        assert_eq!(
            store.engine_work(&k).await.unwrap().unwrap().not_before,
            backoff
        );
    }
);

/// Applies webhook delivery `event` with `body` to the stored snapshots of acme/web, as the
/// webhook handler does (no projector).
async fn patch_from(store: &Arc<dyn Store>, event: &str, id: &str, body: serde_json::Value) {
    use axle::delivery::engine::patch::{WebhookPatch, apply_facts};
    let repo = ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: "acme/web".into(),
    };
    let d = axle::delivery::engine::github::webhook::parse(
        event,
        &serde_json::to_vec(&body).unwrap(),
        "github.com",
    )
    .unwrap();
    let r = apply_facts(
        &**store,
        None,
        &WebhookPatch {
            repo: &repo,
            event,
            delivery: Some(id),
            received_at: T0 + Duration::minutes(1),
        },
        &d.facts,
    )
    .await
    .unwrap();
    assert_eq!(r.patched, 1, "{event} patched the snapshot");
}

/// The latest decision of rule `rule` for PR #9.
async fn latest(store: &Arc<dyn Store>, rule: &str) -> (DecisionKind, String) {
    let rows = store
        .list_engine_actions(&EngineActionFilter {
            rule: Some(rule.into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let r = rows.iter().max_by_key(|r| r.last_seen_at).unwrap();
    (r.decision, r.reason.clone())
}

store_matrix!(
    a_patched_check_waits_for_a_read_before_ci_note_acts,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        linked(&store, &clock).await;
        let mut green = snapshot("passing");
        green.checks.items[0].state = axle::delivery::engine::model::CheckState::Passing;
        store_snapshot(&store, &green).await;
        // `lint` fails: the item is patched, the rollup is not in the payload.
        patch_from(
            &store,
            "check_run",
            "d1",
            serde_json::json!({ "repository": {"full_name": "acme/web"},
                "check_run": { "head_sha": "aaaaaaaa1", "name": "lint", "status": "completed",
                    "conclusion": "failure", "pull_requests": [{ "number": 9 }] } }),
        )
        .await;
        clock.advance(Duration::minutes(1));
        pass(&store, &clock).run().await;
        let (kind, reason) = latest(&store, "ci_note").await;
        assert_eq!(kind, DecisionKind::Skip);
        assert_eq!(reason, "needs a fresh read: checks");
        // The read finds the rollup failing: ci_note acts.
        let mut read = snapshot("failing");
        read.taken_at = T0 + Duration::minutes(2);
        store_snapshot(&store, &read).await;
        clock.advance(Duration::minutes(1));
        pass(&store, &clock).run().await;
        let (kind, reason) = latest(&store, "ci_note").await;
        assert_eq!(kind, DecisionKind::Action, "{reason}");
    }
);

store_matrix!(
    a_merge_group_dequeue_waits_for_the_read_with_the_removal_id,
    |store: Arc<dyn Store>| async move {
        use axle::delivery::engine::merge_queue::{
            MergeQueueView, QueueEntry, QueueRemoval, QueueState,
        };
        let clock = Arc::new(TestClock::new(T0));
        linked(&store, &clock).await;
        let mut queued = snapshot("passing");
        queued.checks.items.clear();
        queued.merge_queue = Some(MergeQueueView {
            entry: Some(QueueEntry {
                state: QueueState::AwaitingChecks,
                position: 1,
                enqueued_at: None,
            }),
            removed: None,
        });
        store_snapshot(&store, &queued).await;
        patch_from(
            &store,
            "merge_group",
            "d1",
            serde_json::json!({ "action": "destroyed", "reason": "dequeued",
                "repository": {"full_name": "acme/web"},
                "merge_group": { "head_ref": "refs/heads/gh-readonly-queue/main/pr-9-abc",
                    "base_ref": "refs/heads/main" } }),
        )
        .await;
        clock.advance(Duration::minutes(1));
        pass(&store, &clock).run().await;
        let (kind, reason) = latest(&store, "dequeue_note").await;
        assert_eq!(kind, DecisionKind::Skip);
        assert_eq!(reason, "needs a fresh read: queue, queue_removal");
        // The read supplies the removal and its id: the note acts.
        let mut read = queued.clone();
        read.taken_at = T0 + Duration::minutes(2);
        read.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                id: "RFMQE_1".into(),
                at: T0 + Duration::minutes(1),
                reason: Some("CI_FAILURE".into()),
                head_sha: Some("aaaaaaaa1".into()),
                failed_jobs: vec![],
                failed_test: None,
                group_sha: None,
                run_url: None,
            }),
        });
        store_snapshot(&store, &read).await;
        clock.advance(Duration::minutes(1));
        pass(&store, &clock).run().await;
        let (kind, reason) = latest(&store, "dequeue_note").await;
        assert_eq!(kind, DecisionKind::Action, "{reason}");
    }
);

// GitHub removed PR #9 from its merge queue because the merge group's checks failed: the
// claimed task's owner gets one note naming the reason, the failed jobs and the run.
store_matrix!(failed_checks_dequeue_notes_run_and_jobs, |store: Arc<
    dyn Store,
>| async move {
    use axle::delivery::engine::merge_queue::{MergeQueueView, QueueRemoval};
    use axle::delivery::engine::perform::ServicePerformer;
    use axle::delivery::engine::registry::ActionHandlers;
    let clock = Arc::new(TestClock::new(T0));
    let (task, _, _, delivery) = linked_with(&store, &clock).await;
    // Axle's PR row at the head the removal names: the live note checks it.
    store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web".into(),
                number: 9,
                state: axle::domain::PrState::Open,
                title: "t".into(),
                head_ref: "feat".into(),
                head_sha: "aaaaaaaa1".into(),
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
    let run = "https://github.com/acme/web/actions/runs/50723073657";
    let mut s = snapshot("passing");
    s.merge_queue = Some(MergeQueueView {
        entry: None,
        removed: Some(QueueRemoval {
            id: "RFMQE_673".into(),
            at: T0,
            reason: Some("failed_checks".into()),
            head_sha: Some("aaaaaaaa1".into()),
            group_sha: Some("083044e".into()),
            failed_jobs: vec!["lint".into(), "msrv".into()],
            failed_test: None,
            run_url: Some(run.into()),
        }),
    });
    store_snapshot(&store, &s).await;
    let performer = Arc::new(ServicePerformer::new(
        Arc::new(delivery),
        None,
        Arc::new(ActionHandlers::new()),
    ));
    clock.advance(Duration::minutes(1));
    pass(&store, &clock)
        .with_live(performer.clone())
        .run()
        .await;
    let (kind, reason) = latest(&store, "dequeue_note").await;
    assert_eq!(kind, DecisionKind::Action, "{reason}");
    // Decided again: no second note.
    clock.advance(Duration::minutes(1));
    pass(&store, &clock)
        .with_live(performer.clone())
        .run()
        .await;
    let notes: Vec<_> = store
        .task_thread(task)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.subject.as_deref() == Some("PR #9 removed from the merge queue"))
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    let body = &notes[0].body;
    assert!(body.contains("removed from its merge queue"), "{body}");
    assert!(body.contains("GitHub's reason: failed_checks."), "{body}");
    assert!(
        body.contains("Failed merge-group jobs: lint, msrv."),
        "{body}"
    );
    assert!(body.contains(&format!("Merge-group run: {run}.")), "{body}");
});

// The auto-merge gate names a removal at the PR's head (whatever the reason), and an
// unknown merge state as GitHub still computing it, never "unknown on GitHub".
store_matrix_raw!(
    auto_merge_names_dequeue_not_unknown,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use crate::engine_auto_merge as am;
        use axle::delivery::engine::merge_queue::{MergeQueueView, QueueRemoval};
        use axle::delivery::engine::model::MergeState;
        let clock = Arc::new(TestClock::new(am::T0));
        let (project, _) = am::stacked(&store, &raw, &clock, &[9]).await;
        am::shadow_on(&store, am::T0, project).await;
        let mut s = am::snapshot(9, "feat-a", "main", "aaaaaaaa1");
        s.change.merge_state = MergeState::Unknown;
        am::store_snapshot(&store, &s).await;
        am::pass(&store, &clock).run().await;
        let row = am::newest(&store, 9).await;
        assert!(
            row.reason
                .contains("GitHub is still computing whether PR #9 can merge"),
            "{}",
            row.reason
        );
        clock.advance(Duration::minutes(1));
        s.taken_at = am::T0 + Duration::minutes(1);
        s.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                id: "RFMQE_673".into(),
                at: am::T0,
                reason: Some("failed_checks".into()),
                head_sha: Some("aaaaaaaa1".into()),
                group_sha: Some("083044e".into()),
                failed_jobs: vec![],
                failed_test: None,
                run_url: None,
            }),
        });
        am::store_snapshot(&store, &s).await;
        am::pass(&store, &clock).run().await;
        let row = am::newest(&store, 9).await;
        assert!(
            row.reason
                .contains("PR #9 was removed from the merge queue at this head"),
            "{}",
            row.reason
        );
        assert!(
            !row.reason.contains("is unknown on GitHub"),
            "{}",
            row.reason
        );
    }
);

// A task done before PR #9 was linked, linked while links did not yet start delivery: the
// rules skip its PR because the task is done. Once `resume_late_links` moves it into
// delivering, the review round and auto-merge decide on the PR again.
store_matrix!(resumed_late_link_is_decided_again, |store: Arc<
    dyn Store,
>| async move {
    use axle::clock::Clock as _;
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let p = owner.project.clone().unwrap();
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
    tasks
        .complete(&owner, t.id, Completion::default())
        .await
        .unwrap();
    clock.advance(Duration::minutes(1));
    delivery
        .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/9")
        .await
        .unwrap();
    delivery
        .set_stages(&p, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    assert_eq!(
        store.get_task(t.id).await.unwrap().unwrap().status,
        axle::domain::TaskStatus::Done
    );
    let mut s = snapshot("passing");
    s.reviews
        .items
        .push(codex_review("0ld00000", 2, T0 - Duration::hours(1)));
    s.taken_at = clock.now();
    store_snapshot(&store, &s).await;
    let newest = |store: Arc<dyn Store>, rule: &'static str| async move {
        store
            .list_engine_actions(&EngineActionFilter {
                rule: Some(rule.into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .max_by_key(|r| (r.last_seen_at, r.id))
    };

    pass(&store, &clock).run().await;
    let round = newest(store.clone(), "review_round")
        .await
        .expect("decided");
    assert_eq!(round.decision, DecisionKind::Skip, "{round:?}");
    assert!(round.reason.contains("task is done"), "{round:?}");

    // The PR has not been read since: nothing resumes on the older snapshot.
    clock.advance(Duration::minutes(1));
    let tick = clock.now();
    assert!(
        store
            .resume_late_links("github.com", tick, tick)
            .await
            .unwrap()
            .is_empty()
    );
    // A read in this tick (a new head) shows it open.
    let mut s = s.clone();
    s.change.head_sha = "aaaaaaaa2".into();
    s.taken_at = tick;
    store_snapshot(&store, &s).await;
    let moved = store
        .resume_late_links("github.com", tick, tick)
        .await
        .unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].status, axle::domain::TaskStatus::Delivering);
    pass(&store, &clock).run().await;
    let round = newest(store.clone(), "review_round").await.unwrap();
    assert_eq!(round.decision, DecisionKind::Action, "{round:?}");
    for rule in ["review_round", "auto_merge"] {
        if let Some(row) = newest(store.clone(), rule).await {
            assert!(
                !row.reason.contains("task is done") && !row.reason.contains("not delivering"),
                "{rule}: {row:?}"
            );
        }
    }
});
