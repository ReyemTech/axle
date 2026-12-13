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
