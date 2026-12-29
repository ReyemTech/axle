//! The rule pass's local reviewer hook (`local_review::record`): it queues one review job
//! per head under `review.source = local` (only when live), waits under `either`, cancels an
//! older head's job, and reads receipts back as marks.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::local_review::{self, Settings, Source, WAIT_MARK};
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::review::Codex;
use axle::domain::TaskId;
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{EngineMark, NewReviewReceipt, PrKey, ReviewClaimer, ReviewJobState, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-29 9:00 UTC);

fn snapshot(head: &str) -> PrSnapshot {
    serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat", "target_branch": "main", "default_branch": "main",
            "head_sha": head, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "complete": true, "items": []},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-29T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap()
}

async fn task(store: &Arc<dyn Store>) -> TaskId {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock,
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let p = store
        .upsert_project("github.com/acme/web", "web", T0)
        .await
        .unwrap();
    tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: "t".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap()
        .id
}

async fn run(
    store: &Arc<dyn Store>,
    task: TaskId,
    s: &PrSnapshot,
    source: Source,
    live: bool,
    now: OffsetDateTime,
) -> Vec<EngineMark> {
    let key: PrKey = s.key();
    let mut marks = store.engine_marks(&key).await.unwrap();
    let log: LogSink = Arc::new(|_| {});
    local_review::record(
        &**store,
        &key,
        task,
        s,
        &Settings {
            source,
            local_reviewer: "auto",
            wait: Duration::minutes(15),
        },
        &Codex,
        &mut marks,
        live,
        now,
        &log,
    )
    .await;
    marks
}

fn job_of(marks: &[EngineMark], head: &str) -> Option<String> {
    marks
        .iter()
        .find(|m| m.rule == WAIT_MARK && m.head_sha == head)
        .and_then(|m| m.detail.get("job"))
        .and_then(|j| j.as_str())
        .map(str::to_string)
}

store_matrix!(
    local_queues_one_job_per_head_and_cancels_older_heads,
    |store| async move {
        let t = task(&store).await;
        let a = snapshot("aaaaaaaa1");
        // Shadow records the head as waiting but queues nothing.
        let marks = run(&store, t, &a, Source::Local, false, T0).await;
        assert!(marks.iter().any(|m| m.rule == WAIT_MARK));
        assert_eq!(job_of(&marks, "aaaaaaaa1"), None);
        let marks = run(&store, t, &a, Source::Local, true, T0).await;
        let first = job_of(&marks, "aaaaaaaa1").expect("a job for the head");
        // The next pass sees the job in the stored mark and queues nothing more.
        let marks = run(
            &store,
            t,
            &a,
            Source::Local,
            true,
            T0 + Duration::minutes(1),
        )
        .await;
        assert_eq!(job_of(&marks, "aaaaaaaa1").as_deref(), Some(first.as_str()));
        let job = store
            .review_job(first.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.head_sha, "aaaaaaaa1");
        assert_eq!(job.base_sha, "base");
        assert_eq!(job.base_ref, "main");
        assert_eq!(job.reviewer.as_str(), "codex");
        // A push: the new head gets its own job and the old one is cancelled.
        let b = snapshot("bbbbbbbb2");
        let marks = run(
            &store,
            t,
            &b,
            Source::Local,
            true,
            T0 + Duration::minutes(2),
        )
        .await;
        let second = job_of(&marks, "bbbbbbbb2").expect("a job for the new head");
        assert_ne!(first, second);
        let old = store
            .review_job(first.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.state, ReviewJobState::Cancelled);
    }
);

store_matrix!(either_waits_then_queues, |store| async move {
    let t = task(&store).await;
    let a = snapshot("aaaaaaaa1");
    let marks = run(&store, t, &a, Source::Either, true, T0).await;
    assert_eq!(job_of(&marks, "aaaaaaaa1"), None);
    let marks = run(
        &store,
        t,
        &a,
        Source::Either,
        true,
        T0 + Duration::minutes(14),
    )
    .await;
    assert_eq!(job_of(&marks, "aaaaaaaa1"), None);
    let marks = run(
        &store,
        t,
        &a,
        Source::Either,
        true,
        T0 + Duration::minutes(15),
    )
    .await;
    assert!(job_of(&marks, "aaaaaaaa1").is_some());
    // github queues nothing and reads nothing.
    let b = snapshot("bbbbbbbb2");
    let marks = run(&store, t, &b, Source::Github, true, T0 + Duration::hours(1)).await;
    assert!(!marks.iter().any(|m| m.head_sha == "bbbbbbbb2"));
});

store_matrix!(receipts_come_back_as_marks, |store| async move {
    let t = task(&store).await;
    let a = snapshot("aaaaaaaa1");
    run(&store, t, &a, Source::Local, true, T0).await;
    let worker = common::token(&*store).await;
    let job = store
        .claim_review_job(
            ReviewClaimer {
                token: worker,
                agent: None,
            },
            T0,
            Duration::minutes(10),
        )
        .await
        .unwrap()
        .expect("the queued job");
    store
        .insert_review_receipt(&NewReviewReceipt {
            id: uuid::Uuid::now_v7(),
            job_id: job.id,
            lease_token: job.lease_token.unwrap(),
            reviewer_version: "codex 1",
            host: "mac",
            findings: "[]",
            max_severity: None,
            clean: true,
            now: T0 + Duration::minutes(5),
        })
        .await
        .unwrap()
        .expect("stored");
    let marks = run(
        &store,
        t,
        &a,
        Source::Local,
        true,
        T0 + Duration::minutes(6),
    )
    .await;
    assert_eq!(local_review::clean_on(&marks, "aaaaaaaa1"), Some("codex"));
});
