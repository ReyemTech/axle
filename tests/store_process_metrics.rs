//! Process metrics are derived from transitions and observations, on both backends.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, CiState, DeliveryStage, PrState, ProjectId, ReviewState, SessionId, Task, TaskEventKind,
    TaskStatus, WakeAttempt, WakeKind, WakeOutcome, WakeTrigger,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::{CiWrite, PrSnapshot, ProcessMetricsFilter, ReviewWrite, StageMove, Store};
use time::{Duration, OffsetDateTime, macros::datetime};

const START: OffsetDateTime = datetime!(2026-12-01 10:00 UTC);
const SINCE: OffsetDateTime = datetime!(2026-12-02 10:00 UTC);
const NOW: OffsetDateTime = datetime!(2026-12-09 10:00 UTC);

struct Work {
    owner: Resolved,
    project: ProjectId,
    clock: Arc<TestClock>,
    tasks: TaskService,
    delivery: DeliveryService,
}

impl Work {
    async fn new(store: &Arc<dyn Store>, key: &str) -> Self {
        let clock = Arc::new(TestClock::new(START));
        let owner = IdentityService::resolve(
            &**store,
            &*clock,
            IdentityInput {
                project_key: Some(key.into()),
                host: "metrics".into(),
                harness: "codex".into(),
                session: SessionId::new(),
                token: common::token(&**store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        let project = owner.project.as_ref().unwrap().id;
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::days(14),
            Duration::days(14),
            Duration::seconds(90),
        );
        let delivery = DeliveryService::new(store.clone(), clock.clone());
        Self {
            owner,
            project,
            clock,
            tasks,
            delivery,
        }
    }

    async fn create(&self, title: &str) -> Task {
        self.tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn claim(&self, task: &Task) {
        self.tasks.claim(&self.owner, task.id).await.unwrap();
    }

    async fn link(&self, task: &Task, repo: &str, number: i64) {
        self.delivery
            .link_pr(
                Caller::Human,
                task.id,
                &format!("https://github.com/{repo}/pull/{number}"),
            )
            .await
            .unwrap();
    }
}

fn filter(project: Option<ProjectId>) -> ProcessMetricsFilter {
    ProcessMetricsFilter {
        project,
        since: SINCE,
        now: NOW,
    }
}

store_matrix!(
    process_pr_observations_have_their_own_history,
    |store: Arc<dyn Store>| async move {
        let work = Work::new(&store, "github.com/acme/metrics").await;
        let task = work.create("CI and review").await;
        let repo = "acme/metrics";
        work.link(&task, repo, 12).await;
        let snapshot = |head: &str| PrSnapshot {
            repo: repo.into(),
            number: 12,
            state: PrState::Open,
            title: String::new(),
            head_ref: "feature".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            default_branch: Some("main".into()),
            merged_at: None,
            merge_commit_sha: None,
            mergeable: None,
            opened_at: None,
        };
        let ci = |head: &str, state, names: &[&str], now| CiWrite {
            task: task.id,
            repo: repo.into(),
            number: 12,
            head_sha: head.into(),
            state,
            failing: names.iter().map(|name| (*name).into()).collect(),
            note: None,
            now,
        };
        store
            .update_pr_snapshot(&snapshot("aaa"), START)
            .await
            .unwrap();
        for write in [
            ci("aaa", CiState::Failing, &["lint"], START),
            ci("aaa", CiState::Failing, &["lint", "test"], SINCE),
            ci("aaa", CiState::Failing, &["test", "lint", "lint"], SINCE),
            ci("aaa", CiState::Pending, &[], SINCE),
            ci("aaa", CiState::Passing, &[], SINCE),
            ci("aaa", CiState::Failing, &["other"], SINCE),
        ] {
            store.set_ci(&write).await.unwrap();
        }
        store
            .update_pr_snapshot(&snapshot("bbb"), SINCE)
            .await
            .unwrap();
        assert!(
            store
                .set_ci(&ci("aaa", CiState::Passing, &[], SINCE))
                .await
                .unwrap()
                .is_none()
        );
        store
            .set_ci(&ci("bbb", CiState::Passing, &[], SINCE))
            .await
            .unwrap();
        store
            .set_ci(&ci(
                "bbb",
                CiState::Failing,
                &["future"],
                NOW + Duration::seconds(1),
            ))
            .await
            .unwrap();

        let review = |commits: &[&str], now| ReviewWrite {
            task: task.id,
            repo: repo.into(),
            number: 12,
            review_state: ReviewState::None,
            comment_cursor: 0,
            review_cursor: 0,
            rounds: Some(commits.len() as i64),
            codex_commits: commits.iter().map(|sha| (*sha).into()).collect(),
            codex_clean_commits: vec![],
            findings: vec![],
            settled: vec![],
            note: None,
            now,
        };
        store.record_review(&review(&["aaa"], START)).await.unwrap();
        store
            .record_review(&review(&["aaaa", "bbb", "ccc"], SINCE))
            .await
            .unwrap();
        store
            .record_review(&review(&["aaaa", "bbb", "ccc"], NOW))
            .await
            .unwrap();
        store
            .record_review(&review(&["dddd"], NOW + Duration::seconds(1)))
            .await
            .unwrap();

        let report = store
            .process_metrics(&filter(Some(work.project)))
            .await
            .unwrap();
        assert_eq!(report.review_rounds.len(), 1);
        assert_eq!(report.review_rounds[0].rounds, 2);
        assert_eq!(report.review_rounds[0].number, 12);
        assert_eq!(report.review_rounds[0].repo, repo);
        let causes: Vec<_> = report
            .ci_causes
            .iter()
            .map(|c| (c.name.as_str(), c.observations))
            .collect();
        assert_eq!(causes, [("lint", 1), ("other", 1), ("test", 1)]);
        assert_eq!(report.flakes.recovered, 1);
        assert_eq!(report.flakes.failure_episodes, 2);
        assert_eq!(
            store
                .task_events(task.id)
                .await
                .unwrap()
                .iter()
                .filter(|e| e.kind == TaskEventKind::CiChanged)
                .count(),
            6
        );
        let other = Work::new(&store, "github.com/acme/other-metrics").await;
        let empty = store
            .process_metrics(&filter(Some(other.project)))
            .await
            .unwrap();
        assert!(empty.review_rounds.is_empty() && empty.ci_causes.is_empty());
        assert_eq!(empty.flakes.failure_episodes, 0);
        let all = store.process_metrics(&filter(None)).await.unwrap();
        assert_eq!(all.review_rounds, report.review_rounds);

        // Relinking a PR to another task must retain its history. A new task's fresh
        // review snapshot may rediscover existing receipts and CI may recover the old head.
        assert!(
            store
                .unlink_pr(
                    task.id,
                    "https://github.com/acme/metrics/pull/12",
                    Actor::Human,
                    None,
                    NOW,
                )
                .await
                .unwrap()
                .is_some()
        );
        let replacement = work.create("Replacement task").await;
        work.link(&replacement, repo, 12).await;
        store
            .update_pr_snapshot(&snapshot("aaa"), NOW)
            .await
            .unwrap();
        store
            .set_ci(&CiWrite {
                task: replacement.id,
                ..ci("aaa", CiState::Passing, &[], NOW)
            })
            .await
            .unwrap();
        store
            .record_review(&ReviewWrite {
                task: replacement.id,
                ..review(&["aaaa", "bbb", "ccc", "eee"], NOW)
            })
            .await
            .unwrap();
        let relinked = store
            .process_metrics(&filter(Some(work.project)))
            .await
            .unwrap();
        assert_eq!(relinked.review_rounds[0].rounds, 3);
        assert_eq!(relinked.flakes.recovered, 2);
        assert_eq!(relinked.flakes.failure_episodes, 2);
    }
);

store_matrix!(
    process_stages_use_completion_window_and_current_age,
    |store: Arc<dyn Store>| async move {
        let work = Work::new(&store, "github.com/acme/metrics").await;
        work.delivery
            .set_stages(
                work.owner.project.as_ref().unwrap(),
                vec![
                    DeliveryStage::InPr,
                    DeliveryStage::Merged,
                    DeliveryStage::Released,
                ],
            )
            .await
            .unwrap();
        let done = work.create("completed").await;
        let stalled = work.create("claimed and idle").await;
        let waiting = work.create("still open").await;
        work.clock.advance(SINCE - START);
        work.claim(&done).await;
        work.claim(&stalled).await;
        work.clock.advance(Duration::hours(1));
        work.link(&done, "acme/metrics", 1).await;
        work.tasks
            .complete(
                &work.owner,
                done.id,
                Completion {
                    summary: "Done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        work.clock.advance(Duration::hours(2));
        work.delivery.advance(done.id).await.unwrap();

        for (task, kind, outcome, at) in [
            (
                Some(stalled.id),
                WakeKind::Wake,
                WakeOutcome::Refused,
                SINCE,
            ),
            (None, WakeKind::Wake, WakeOutcome::Refused, SINCE),
            (Some(done.id), WakeKind::Wake, WakeOutcome::Refused, START),
            (Some(done.id), WakeKind::Wake, WakeOutcome::Sent, SINCE),
            (
                Some(done.id),
                WakeKind::Headless,
                WakeOutcome::Refused,
                SINCE,
            ),
        ] {
            store
                .insert_wake_attempt(&WakeAttempt {
                    id: uuid::Uuid::now_v7(),
                    kind,
                    trigger: WakeTrigger::NewTask,
                    task_id: task,
                    session_id: None,
                    from_agent_id: None,
                    runner_id: None,
                    run_id: None,
                    outcome,
                    detail: None,
                    pr_url: None,
                    at,
                })
                .await
                .unwrap();
        }
        let metrics = store
            .process_metrics(&filter(Some(work.project)))
            .await
            .unwrap();
        let open = metrics
            .stages
            .iter()
            .find(|stage| stage.stage == "open_to_claimed")
            .unwrap();
        assert_eq!(open.completed.samples, 2);
        assert_eq!(
            open.completed.mean_seconds,
            Some(Duration::days(1).whole_seconds())
        );
        assert_eq!(open.in_progress.samples, 1);
        assert_eq!(
            open.in_progress.mean_seconds,
            Some((NOW - waiting.created_at).whole_seconds())
        );
        let claimed = metrics
            .stages
            .iter()
            .find(|stage| stage.stage == "claimed_to_in_pr")
            .unwrap();
        assert_eq!(claimed.completed.mean_seconds, Some(3600));
        assert_eq!(claimed.in_progress.samples, 1);
        let merged = metrics
            .stages
            .iter()
            .find(|stage| stage.stage == "in_pr_to_merged")
            .unwrap();
        assert_eq!(merged.completed.mean_seconds, Some(7200));
        assert_eq!(metrics.claim_activity.len(), 1);
        assert_eq!(metrics.claim_activity[0].task_id, stalled.id);
        assert_eq!(metrics.claim_activity[0].last_activity_at, SINCE);
        assert_eq!(metrics.refused_wakes, 1);
        assert_eq!(
            store
                .process_metrics(&filter(None))
                .await
                .unwrap()
                .refused_wakes,
            2
        );
    }
);

store_matrix!(
    process_stages_exclude_implied_delivery_boundaries,
    |store: Arc<dyn Store>| async move {
        let work = Work::new(&store, "github.com/acme/metrics").await;
        work.delivery
            .set_stages(
                work.owner.project.as_ref().unwrap(),
                vec![DeliveryStage::InPr, DeliveryStage::Released],
            )
            .await
            .unwrap();
        let task = work.create("delivered with no merge signal").await;
        work.claim(&task).await;
        work.clock.advance(SINCE - START);
        work.link(&task, "acme/metrics", 3).await;
        work.tasks
            .complete(
                &work.owner,
                task.id,
                Completion {
                    summary: "Done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        work.clock.advance(Duration::hours(1));
        work.delivery.advance(task.id).await.unwrap();

        let stages = store.task_stages(task.id).await.unwrap();
        assert!(
            stages
                .iter()
                .any(|s| s.stage == DeliveryStage::Merged && s.implied)
        );
        let report = store.process_metrics(&filter(None)).await.unwrap();
        for (name, completed) in [
            ("cycle_time", 1),
            ("open_to_claimed", 0),
            ("claimed_to_in_pr", 1),
            ("in_pr_to_merged", 0),
            ("merged_to_released", 0),
        ] {
            let stage = report
                .stages
                .iter()
                .find(|stage| stage.stage == name)
                .unwrap();
            assert_eq!(completed, stage.completed.samples, "{name}");
            assert_eq!(stage.in_progress.samples, 0, "{name}");
        }
    }
);

store_matrix!(
    linked_tasks_accumulate_stage_age_before_they_finish_work,
    |store: Arc<dyn Store>| async move {
        let work = Work::new(&store, "github.com/acme/metrics").await;
        let task = work.create("Linked before completion").await;
        work.claim(&task).await;
        work.link(&task, "acme/metrics", 8).await;
        let linked = store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(linked.status, TaskStatus::Claimed);
        let age = |metrics: &axle::store::ProcessMetrics, stage: &str| {
            metrics
                .stages
                .iter()
                .find(|row| row.stage == stage)
                .unwrap()
                .in_progress
                .mean_seconds
        };
        let metrics = store
            .process_metrics(&filter(Some(work.project)))
            .await
            .unwrap();
        assert_eq!(
            age(&metrics, "in_pr_to_merged"),
            Some((NOW - START).whole_seconds())
        );

        let moved = store
            .advance_stage(&StageMove {
                task: task.id,
                to: DeliveryStage::Merged,
                implied: vec![],
                signal_id: None,
                detail: None,
                actor: Actor::Human,
                token: None,
                now: SINCE,
                unblock: None,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(moved.task.status, TaskStatus::Claimed);
        let metrics = store
            .process_metrics(&filter(Some(work.project)))
            .await
            .unwrap();
        assert_eq!(
            age(&metrics, "merged_to_released"),
            Some((NOW - SINCE).whole_seconds())
        );
    }
);

store_matrix!(
    guardrail_rules_count_blocks_and_overrides_in_the_period,
    |store: Arc<dyn Store>| async move {
        let work = Work::new(&store, "github.com/acme/metrics").await;
        let other = Work::new(&store, "github.com/acme/other").await;
        let task = work.create("checked").await;
        let elsewhere = other.create("checked elsewhere").await;
        let check = |task: &Task, at: OffsetDateTime, rules: serde_json::Value| {
            let store = store.clone();
            let task = task.id;
            async move {
                store
                    .append_task_event(&axle::domain::TaskEvent {
                        id: uuid::Uuid::now_v7(),
                        task_id: task,
                        at,
                        actor: Actor::Human,
                        kind: TaskEventKind::Checked,
                        note: None,
                        payload: Some(serde_json::json!({ "head": "a", "rules": rules })),
                    })
                    .await
                    .unwrap();
            }
        };
        let r = |id: &str, status: &str| serde_json::json!({ "id": id, "status": status });
        let in_period = SINCE + Duration::hours(1);
        check(
            &task,
            in_period,
            serde_json::json!([
                r("migrations", "block"),
                r("docs", "override"),
                r("fmt", "pass")
            ]),
        )
        .await;
        check(
            &task,
            in_period + Duration::hours(1),
            serde_json::json!([
                r("migrations", "block"),
                r("docs", "override"),
                r("ask", "skip")
            ]),
        )
        .await;
        check(&task, in_period, serde_json::json!([r("fmt", "block")])).await;
        // Before the period, and in another project: counted only where they belong.
        check(
            &task,
            SINCE - Duration::hours(1),
            serde_json::json!([r("fmt", "block")]),
        )
        .await;
        check(
            &elsewhere,
            in_period,
            serde_json::json!([r("docs", "block")]),
        )
        .await;

        let rows = |m: axle::store::ProcessMetrics| {
            m.guardrail_rules
                .into_iter()
                .map(|g| (g.rule, g.blocked, g.overridden))
                .collect::<Vec<_>>()
        };
        let one = store
            .process_metrics(&filter(Some(work.project)))
            .await
            .unwrap();
        assert_eq!(
            rows(one),
            vec![
                ("migrations".to_string(), 2, 0),
                ("fmt".to_string(), 1, 0),
                ("docs".to_string(), 0, 2),
            ]
        );
        let all = store.process_metrics(&filter(None)).await.unwrap();
        assert_eq!(
            rows(all),
            vec![
                ("migrations".to_string(), 2, 0),
                ("docs".to_string(), 1, 2),
                ("fmt".to_string(), 1, 0),
            ]
        );
    }
);

store_matrix!(
    guardrail_rules_count_a_run_on_several_tasks_once,
    |store: Arc<dyn Store>| async move {
        let work = Work::new(&store, "github.com/acme/metrics").await;
        let one = work.create("first on the branch").await;
        let two = work.create("second on the branch").await;
        let at = SINCE + Duration::hours(1);
        let check = |task: &Task, at: OffsetDateTime, payload: serde_json::Value| {
            let store = store.clone();
            let task = task.id;
            async move {
                store
                    .append_task_event(&axle::domain::TaskEvent {
                        id: uuid::Uuid::now_v7(),
                        task_id: task,
                        at,
                        actor: Actor::Human,
                        kind: TaskEventKind::Checked,
                        note: None,
                        payload: Some(payload),
                    })
                    .await
                    .unwrap();
            }
        };
        let blocked = serde_json::json!([{ "id": "migrations", "status": "block" }]);
        // One run recorded on both tasks (the same run_id, written microseconds apart).
        let run =
            serde_json::json!({ "run_id": "r1", "head": "h1", "base": "b", "rules": blocked });
        check(&one, at, run.clone()).await;
        check(&two, at + Duration::microseconds(40), run).await;
        // An older event without a run_id, on both tasks: its head, base, session and second.
        let old = serde_json::json!({ "head": "h2", "base": "b", "rules": blocked });
        check(&one, at + Duration::minutes(5), old.clone()).await;
        check(
            &two,
            at + Duration::minutes(5) + Duration::microseconds(40),
            old,
        )
        .await;
        // Another run of the same head: counted.
        let again =
            serde_json::json!({ "run_id": "r2", "head": "h1", "base": "b", "rules": blocked });
        check(&one, at + Duration::minutes(9), again).await;

        let m = store
            .process_metrics(&filter(Some(work.project)))
            .await
            .unwrap();
        let rows: Vec<_> = m
            .guardrail_rules
            .into_iter()
            .map(|g| (g.rule, g.blocked, g.overridden))
            .collect();
        assert_eq!(rows, vec![("migrations".to_string(), 3, 0)]);
    }
);

fn window(project: Option<ProjectId>) -> axle::store::DeliveryMergeFilter {
    axle::store::DeliveryMergeFilter {
        project,
        since: SINCE,
        until: NOW,
    }
}

store_matrix!(velocity_merges_read_the_window_with_sizes, |store: Arc<
    dyn Store,
>| async move {
    use axle::delivery::followups::RevertMarks;
    use axle::store::DeliveryMergeWrite;
    let work = Work::new(&store, "github.com/acme/metrics").await;
    let other_forge = Work::new(&store, "github.com/acme/other").await;
    let other = store
        .local_project(
            "metrics",
            "folder-other",
            "local/metrics/other",
            "Other",
            START,
        )
        .await
        .unwrap();
    let mine = work.create("mine").await;
    let theirs = work
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: other.id,
                title: "theirs".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    work.link(&mine, "acme/metrics", 1).await;
    work.link(&mine, "acme/metrics", 2).await;
    work.link(&mine, "acme/metrics", 3).await;
    other_forge.link(&theirs, "acme/other", 4).await;
    let revert = RevertMarks::default();
    let in_window = SINCE + Duration::days(1);
    for (repo, number, title, merged_at, release) in [
        ("acme/metrics", 1, "feat: in the window", in_window, false),
        ("acme/metrics", 2, "chore: release", in_window, true),
        (
            "acme/metrics",
            3,
            "fix: before it",
            SINCE - Duration::hours(1),
            false,
        ),
        ("acme/other", 4, "feat: elsewhere", in_window, false),
        ("acme/untracked", 5, "feat: unassigned", in_window, false),
    ] {
        store
            .record_delivery_merge(&DeliveryMergeWrite {
                repo,
                number,
                title,
                merge_sha: None,
                merged_at,
                merged_by: None,
                is_release: release,
                revert: &revert,
                body_read: false,
                files: &[],
                hunks: None,
                base_hunks: None,
                observed_at: None,
                additions: Some(10 * number),
                deletions: Some(number),
                opened_at: Some(merged_at - Duration::hours(2)),
            })
            .await
            .unwrap();
    }
    // The linked project remains the merge's stored project id, while its canonical
    // project is now `work.project` for filtered reads.
    store
        .move_project(other.id, work.project, START)
        .await
        .unwrap();
    let mine = store
        .velocity_merges(&window(Some(work.project)))
        .await
        .unwrap();
    assert_eq!(mine.iter().map(|m| m.number).collect::<Vec<_>>(), [1, 4]);
    let m = &mine[0];
    assert_eq!((m.number, m.title.as_str()), (1, "feat: in the window"));
    assert_eq!((m.additions, m.deletions), (Some(10), Some(1)));
    assert_eq!(m.opened_at, Some(in_window - Duration::hours(2)));
    assert_eq!(m.merged_at, in_window);
    assert_eq!(mine[1].project_id, Some(other.id));
    // Every project keeps both assigned merges and the unassigned merge.
    let all = store.velocity_merges(&window(None)).await.unwrap();
    assert_eq!(all.iter().map(|m| m.number).collect::<Vec<_>>(), [1, 4, 5]);
    // A later write without a size keeps the stored one.
    store
        .record_delivery_merge(&DeliveryMergeWrite {
            repo: "acme/metrics",
            number: 1,
            title: "feat: in the window",
            merge_sha: None,
            merged_at: in_window,
            merged_by: None,
            is_release: false,
            revert: &revert,
            body_read: false,
            files: &[],
            hunks: None,
            base_hunks: None,
            observed_at: None,
            additions: None,
            deletions: None,
            opened_at: None,
        })
        .await
        .unwrap();
    let again = store
        .velocity_merges(&window(Some(work.project)))
        .await
        .unwrap();
    assert_eq!(again, mine);
});

store_matrix!(feature_flow_needs_a_pr_in_the_tree, |store: Arc<
    dyn Store,
>| async move {
    let work = Work::new(&store, "github.com/acme/metrics").await;
    work.clock.advance(SINCE - START + Duration::hours(1));
    let t = SINCE + Duration::hours(1);
    let feature = work.create("feature").await;
    work.claim(&feature).await;
    let child = work
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: work.project,
                parent_id: Some(feature.id),
                title: "step".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    work.claim(&child).await;
    work.link(&child, "acme/metrics", 9).await;
    let done = |task: axle::domain::TaskId| {
        let work = &work;
        async move {
            work.tasks
                .complete(
                    &work.owner,
                    task,
                    Completion {
                        summary: "Done".into(),
                        ..Completion::default()
                    },
                )
                .await
                .unwrap();
        }
    };
    work.clock.advance(Duration::hours(10));
    done(child.id).await;
    let lone = work.create("no pull request").await;
    work.claim(&lone).await;
    work.clock.advance(Duration::hours(38));
    if store.get_task(feature.id).await.unwrap().unwrap().status != TaskStatus::Done {
        done(feature.id).await;
    }
    done(lone.id).await;
    let features = store
        .feature_flow(&window(Some(work.project)))
        .await
        .unwrap();
    assert_eq!(features.len(), 1, "{features:?}");
    let f = &features[0];
    assert_eq!(f.task_id, feature.id);
    assert_eq!(f.started_at, Some(t));
    assert_eq!(f.done_at - t, Duration::hours(48));
    assert_eq!(f.steps, 1);
    // The tree's spans come with it: the child's work too.
    assert!(
        f.spans
            .iter()
            .any(|s| s.task_id == child.id && s.kind == "work"),
        "{:?}",
        f.spans
    );
    let elsewhere = store
        .feature_flow(&window(Some(ProjectId::new())))
        .await
        .unwrap();
    assert!(elsewhere.is_empty());
});

// A feature's tree: a root with three children, one cancelled and one never claimed (marked
// done by the human). Its steps are the children not cancelled, its start the earliest
// claim anywhere in the tree (a child's, before the root's), and each span lands on its own
// feature, not on a second one finished in the same window.
store_matrix!(
    feature_flow_counts_steps_and_start_over_a_tree,
    |store: Arc<dyn Store>| async move {
        use axle::service::tasks::DoneScope;
        let work = Work::new(&store, "github.com/acme/metrics").await;
        work.clock.advance(SINCE - START + Duration::hours(1));
        let t = SINCE + Duration::hours(1);
        let child = |parent: axle::domain::TaskId, title: &'static str| {
            let work = &work;
            async move {
                work.tasks
                    .create(
                        Caller::Human,
                        NewTask {
                            project_id: work.project,
                            parent_id: Some(parent),
                            title: title.into(),
                            ..NewTask::default()
                        },
                    )
                    .await
                    .unwrap()
            }
        };
        let st = &store;
        let done = |task: axle::domain::TaskId| {
            let work = &work;
            async move {
                if st.get_task(task).await.unwrap().unwrap().status == TaskStatus::Done {
                    return;
                }
                work.tasks
                    .complete(
                        &work.owner,
                        task,
                        Completion {
                            summary: "Done".into(),
                            ..Completion::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        };
        let root = work.create("feature").await;
        let worked = child(root.id, "worked").await;
        let dropped = child(root.id, "dropped").await;
        let unclaimed = child(root.id, "unclaimed").await;
        work.claim(&worked).await;
        work.clock.advance(Duration::hours(1));
        work.claim(&root).await;
        work.link(&root, "acme/metrics", 1).await;
        work.tasks.cancel(Caller::Human, dropped.id).await.unwrap();
        work.tasks
            .mark_done_by_human(unclaimed.id, None, DoneScope::Only)
            .await
            .unwrap();
        let other = work.create("other feature").await;
        let other_step = child(other.id, "other step").await;
        work.claim(&other).await;
        work.claim(&other_step).await;
        work.link(&other_step, "acme/metrics", 2).await;
        work.clock.advance(Duration::hours(5));
        done(worked.id).await;
        done(root.id).await;
        done(other_step.id).await;
        done(other.id).await;
        let features = store
            .feature_flow(&window(Some(work.project)))
            .await
            .unwrap();
        assert_eq!(features.len(), 2, "{features:?}");
        let f = features.iter().find(|f| f.task_id == root.id).unwrap();
        assert_eq!(f.steps, 2, "worked and unclaimed; not the cancelled one");
        assert_eq!(
            f.started_at,
            Some(t),
            "the child's claim, before the root's"
        );
        let tree = [root.id, worked.id, dropped.id, unclaimed.id];
        assert!(
            f.spans
                .iter()
                .any(|s| s.task_id == worked.id && s.kind == "work"),
            "{:?}",
            f.spans
        );
        assert!(
            f.spans.iter().all(|s| tree.contains(&s.task_id)),
            "{:?}",
            f.spans
        );
        let o = features.iter().find(|f| f.task_id == other.id).unwrap();
        assert_eq!(o.steps, 1);
        assert!(
            o.spans.iter().any(|s| s.task_id == other_step.id),
            "{:?}",
            o.spans
        );
        assert!(
            o.spans
                .iter()
                .all(|s| [other.id, other_step.id].contains(&s.task_id)),
            "{:?}",
            o.spans
        );
    }
);

store_matrix!(wip_by_day_counts_each_status_once, |store: Arc<
    dyn Store,
>| async move {
    use axle::domain::WaitingOn;
    use axle::service::tasks::BlockInput;
    let work = Work::new(&store, "github.com/acme/metrics").await;
    work.delivery
        .set_stages(
            work.owner.project.as_ref().unwrap(),
            vec![DeliveryStage::InPr, DeliveryStage::Merged],
        )
        .await
        .unwrap();
    let until = NOW;
    let day = |d: i64| until - Duration::days(3 - d);
    work.clock.advance(day(0) - START + Duration::hours(1));
    let task = work.create("wip").await;
    work.claim(&task).await;
    work.clock.advance(day(1) - (day(0) + Duration::hours(1)));
    work.tasks
        .block_with(
            &work.owner,
            task.id,
            BlockInput {
                reason: Some("wait".into()),
                waiting_on: Some(WaitingOn::External("vendor".into())),
                ..BlockInput::default()
            },
        )
        .await
        .unwrap();
    work.clock.advance(Duration::days(1));
    work.claim(&task).await;
    work.link(&task, "acme/metrics", 5).await;
    let done = work
        .tasks
        .complete(
            &work.owner,
            task.id,
            Completion {
                summary: "Done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, TaskStatus::Delivering);
    let spans = store
        .wip_spans(&axle::store::DeliveryMergeFilter {
            project: Some(work.project),
            since: until - Duration::days(3),
            until,
        })
        .await
        .unwrap();
    let days = axle::service::velocity::wip_days(&spans, until, 3);
    let rows: Vec<_> = days
        .iter()
        .map(|d| (d.claimed, d.blocked, d.review, d.delivering))
        .collect();
    assert_eq!(
        rows,
        [(1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 0, 1)],
        "{spans:?}"
    );
});

store_matrix!(merge_queue_events_are_written_once_by_key, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::{MergeQueueEventKind as K, MergeQueueEventWrite, queue_group_key};
    let work = Work::new(&store, "github.com/acme/metrics").await;
    let task = work.create("queued").await;
    work.link(&task, "acme/metrics", 3).await;
    let at = SINCE + Duration::hours(2);
    let key = queue_group_key("acme/metrics", "ABC123", K::Dequeued);
    let write = |reason: Option<&'static str>| MergeQueueEventWrite {
        repo: "acme/metrics",
        number: 3,
        kind: K::Dequeued,
        reason,
        head: Some("abc123"),
        at,
        dedupe_key: &key,
    };
    // The group webhook first (no reason), then the read with the forge's reason.
    assert!(store.record_merge_queue_event(&write(None)).await.unwrap());
    assert!(
        !store
            .record_merge_queue_event(&write(Some("FAILED_CHECKS")))
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_merge_queue_event(&write(Some("MANUAL")))
            .await
            .unwrap()
    );
    let merged_key = queue_group_key("acme/metrics", "def456", K::Merged);
    store
        .record_merge_queue_event(&MergeQueueEventWrite {
            kind: K::Merged,
            reason: None,
            head: Some("def456"),
            dedupe_key: &merged_key,
            ..write(None)
        })
        .await
        .unwrap();
    let events = store
        .merge_queue_events(&window(Some(work.project)))
        .await
        .unwrap();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].kind, K::Dequeued);
    assert_eq!(events[0].reason.as_deref(), Some("FAILED_CHECKS"));
    assert_eq!(events[0].project_id, Some(work.project));
    let health = axle::service::velocity::merge_queue_health(&events);
    assert_eq!(health.failure_rate, Some(0.5));
    assert!(
        store
            .merge_queue_events(&window(Some(ProjectId::new())))
            .await
            .unwrap()
            .is_empty()
    );
});
