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
