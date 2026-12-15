//! The batched reads Needs you and the board use instead of one read per item: each gives
//! what the single-item read gives for every item, on both backends.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{SessionId, WakeAttempt, WakeKind, WakeOutcome, WakeTrigger};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::store::{AttemptQuery, EngineMarkWrite, PrKey, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-13 9:00 UTC);

fn key(number: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number,
    }
}

store_matrix!(
    engine_marks_of_reads_every_key,
    |store: Arc<dyn Store>| async move {
        for (n, rule) in [(1, "a"), (1, "b"), (2, "a"), (3, "a")] {
            store
                .put_engine_mark(&EngineMarkWrite {
                    key: &key(n),
                    head_sha: "h",
                    rule,
                    detail: &serde_json::json!({ "n": n }),
                    now: T0 + Duration::minutes(n),
                })
                .await
                .unwrap();
        }
        let both = store
            .engine_marks_of(&[key(1), key(2), key(9)])
            .await
            .unwrap();
        let mut want = store.engine_marks(&key(1)).await.unwrap();
        want.extend(store.engine_marks(&key(2)).await.unwrap());
        assert_eq!(both.len(), 3);
        for m in &want {
            assert!(both.contains(m), "{m:?}");
        }
        assert!(store.engine_marks_of(&[]).await.unwrap().is_empty());
    }
);

store_matrix!(
    last_wake_attempts_per_session,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let mut sessions = Vec::new();
        for host in ["mac", "linux", "studio"] {
            let r = IdentityService::resolve(
                &*store,
                &*clock,
                IdentityInput {
                    project_key: Some("github.com/acme/web".into()),
                    folder: None,
                    host: host.into(),
                    harness: "claude-code".into(),
                    session: SessionId::new(),
                    token: common::token(&*store).await,
                },
            )
            .await
            .unwrap();
            sessions.push(r.session.id);
        }
        let attempt = |s: SessionId, trigger, outcome, minutes: i64| WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger,
            task_id: None,
            session_id: Some(s),
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome,
            detail: None,
            pr_url: None,
            at: T0 + Duration::minutes(minutes),
        };
        for a in [
            attempt(
                sessions[0],
                WakeTrigger::HandoffContinue,
                WakeOutcome::Sent,
                1,
            ),
            attempt(
                sessions[0],
                WakeTrigger::HandoffContinue,
                WakeOutcome::Sent,
                5,
            ),
            attempt(
                sessions[1],
                WakeTrigger::HandoffContinue,
                WakeOutcome::Skipped,
                3,
            ),
            attempt(sessions[1], WakeTrigger::HumanPost, WakeOutcome::Sent, 4),
            attempt(
                sessions[2],
                WakeTrigger::HandoffContinue,
                WakeOutcome::Sent,
                -10,
            ),
        ] {
            store.insert_wake_attempt(&a).await.unwrap();
        }
        let q = AttemptQuery {
            kind: WakeKind::Wake,
            outcome: WakeOutcome::Sent,
            session: None,
            task: None,
            from_agent: None,
            triggers: Some(vec![WakeTrigger::HandoffContinue]),
            since: T0,
            per_prompt: false,
        };
        let mut got = store.last_wake_attempts(&q, &sessions).await.unwrap();
        got.sort();
        // Session 0: its newest sent continue; session 1 sent none (a skip, a human post);
        // session 2's only one is before `since`.
        assert_eq!(got, vec![(sessions[0], T0 + Duration::minutes(5))]);
        // Each matches what `count_wake_attempts` counts for that session.
        for s in &sessions {
            let n = store
                .count_wake_attempts(&AttemptQuery {
                    session: Some(*s),
                    ..q.clone()
                })
                .await
                .unwrap();
            assert_eq!(n > 0, got.iter().any(|(g, _)| g == s));
        }
        assert!(store.last_wake_attempts(&q, &[]).await.unwrap().is_empty());
    }
);

// `prs_by_heads` gives what `prs_by_branch(.., Head)` gives for each listed head.
store_matrix!(
    prs_by_heads_reads_every_head,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let r = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                folder: None,
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*store).await,
            },
        )
        .await
        .unwrap();
        let tasks = axle::service::tasks::TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::days(14),
            Duration::days(14),
            Duration::seconds(90),
        );
        let delivery = axle::service::delivery::DeliveryService::new(store.clone(), clock.clone());
        for (n, head) in [(1, "feat/a"), (2, "feat/b"), (3, "feat/c")] {
            let t = tasks
                .create(
                    axle::service::tasks::Caller::Human,
                    axle::service::tasks::NewTask {
                        project_id: r.project.as_ref().unwrap().id,
                        title: format!("t{n}"),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            delivery
                .link_pr(
                    axle::service::tasks::Caller::Human,
                    t.id,
                    &format!("https://github.com/acme/web/pull/{n}"),
                )
                .await
                .unwrap();
            store
                .update_pr_snapshot(
                    &axle::store::PrSnapshot {
                        repo: "acme/web".into(),
                        number: n,
                        state: axle::domain::PrState::Open,
                        title: String::new(),
                        head_ref: head.into(),
                        head_sha: format!("{n:0>9}"),
                        base_ref: "main".into(),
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
        }
        let heads = vec![
            ("acme/web".to_string(), "feat/a".to_string()),
            ("acme/web".to_string(), "feat/c".to_string()),
            ("acme/web".to_string(), "nope".to_string()),
        ];
        let mut got: Vec<i64> = store
            .prs_by_heads(&heads)
            .await
            .unwrap()
            .iter()
            .filter_map(|p| p.number)
            .collect();
        got.sort();
        let mut want = Vec::new();
        for (repo, branch) in &heads {
            want.extend(
                store
                    .prs_by_branch(repo, branch, axle::store::BranchSide::Head)
                    .await
                    .unwrap()
                    .iter()
                    .filter_map(|p| p.number),
            );
        }
        want.sort();
        assert_eq!(got, want);
        assert_eq!(got, vec![1, 3]);
        assert!(store.prs_by_heads(&[]).await.unwrap().is_empty());
    }
);

/// A project, a task service and a delivery service on `store`, for the task batch reads.
async fn task_fixture(
    store: &Arc<dyn Store>,
) -> (
    axle::domain::ProjectId,
    axle::service::tasks::TaskService,
    axle::service::delivery::DeliveryService,
) {
    let clock = Arc::new(TestClock::new(T0));
    let r = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
        },
    )
    .await
    .unwrap();
    let tasks = axle::service::tasks::TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::days(14),
        Duration::days(14),
        Duration::seconds(90),
    );
    let delivery = axle::service::delivery::DeliveryService::new(store.clone(), clock);
    (r.project.unwrap().id, tasks, delivery)
}

async fn new_task(
    tasks: &axle::service::tasks::TaskService,
    project_id: axle::domain::ProjectId,
    title: &str,
) -> axle::domain::Task {
    tasks
        .create(
            axle::service::tasks::Caller::Human,
            axle::service::tasks::NewTask {
                project_id,
                title: title.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

// `get_tasks` gives what `get_task` gives for each listed id; unknown ids are left out.
store_matrix!(
    get_tasks_reads_every_id,
    |store: Arc<dyn Store>| async move {
        let (project_id, tasks, _) = task_fixture(&store).await;
        let mut ids = Vec::new();
        for n in 0..4 {
            ids.push(new_task(&tasks, project_id, &format!("t{n}")).await.id);
        }
        let missing = axle::domain::TaskId::new();
        let asked = vec![ids[0], missing, ids[2], ids[3]];
        let mut got = store.get_tasks(&asked).await.unwrap();
        got.sort_by_key(|t| t.id);
        let mut want = Vec::new();
        for id in &asked {
            want.extend(store.get_task(*id).await.unwrap());
        }
        want.sort_by_key(|t| t.id);
        assert_eq!(got.len(), 3);
        assert_eq!(got, want);
        assert!(!got.iter().any(|t| t.id == ids[1] || t.id == missing));
        assert!(store.get_tasks(&[]).await.unwrap().is_empty());
        assert!(store.get_tasks(&[missing]).await.unwrap().is_empty());
    }
);

// `task_stages_of` gives what `task_stages` gives for each listed task, in (task, stage)
// order; tasks without stages add nothing.
store_matrix!(
    task_stages_of_reads_every_task,
    |store: Arc<dyn Store>| async move {
        let (project_id, tasks, delivery) = task_fixture(&store).await;
        let mut ids = Vec::new();
        for n in 1..=4 {
            ids.push(new_task(&tasks, project_id, &format!("t{n}")).await.id);
        }
        // Tasks 0 and 1 reach in_pr; task 0 then merged; tasks 2 and 3 reach nothing.
        for (n, id) in ids.iter().take(2).enumerate() {
            delivery
                .link_pr(
                    axle::service::tasks::Caller::Human,
                    *id,
                    &format!("https://github.com/acme/web/pull/{}", n + 1),
                )
                .await
                .unwrap();
        }
        store
            .advance_stage(&axle::store::StageMove {
                task: ids[0],
                to: axle::domain::DeliveryStage::Merged,
                implied: vec![],
                signal_id: None,
                detail: Some(serde_json::json!({ "url": "u" })),
                actor: axle::domain::Actor::Human,
                token: None,
                now: T0 + Duration::minutes(5),
                unblock: None,
            })
            .await
            .unwrap()
            .unwrap();
        let asked = vec![ids[0], ids[1], ids[2], axle::domain::TaskId::new()];
        let got = store.task_stages_of(&asked).await.unwrap();
        let mut want = Vec::new();
        for id in &asked {
            want.extend(store.task_stages(*id).await.unwrap());
        }
        want.sort_by_key(|r| (r.task_id, r.stage));
        assert_eq!(got, want);
        assert_eq!(got.iter().filter(|r| r.task_id == ids[0]).count(), 2);
        assert_eq!(got.iter().filter(|r| r.task_id == ids[1]).count(), 1);
        assert!(
            !got.iter()
                .any(|r| r.task_id == ids[2] || r.task_id == ids[3])
        );
        assert!(
            store
                .task_stages_of(&[ids[2], ids[3]])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(store.task_stages_of(&[]).await.unwrap().is_empty());
    }
);
