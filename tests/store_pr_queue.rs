//! `Store::set_pr_queue` on both backends: a PR row's merge-queue entry is written only at
//! the row's head and never by an older reading, reads back as not queued once the head
//! moves, and says whether the entry changed. Rows are keyed by task, repository and number,
//! so another repository's PR with the same number is never touched.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{PrQueue, PrState, SessionId, Task};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{
    ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey, PrQueueWrite, PrSnapshot,
    Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-12 05:00 UTC);

/// A claimed task in `key` holding PR #7 of its repository at head `aaa`.
async fn linked(store: &Arc<dyn Store>, key: &str) -> Task {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        time::Duration::minutes(15),
        time::Duration::hours(2),
        time::Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some(key.into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project.id,
                title: "t".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, t.id).await.unwrap();
    let repo = axle::delivery::links::repo_of_key(&project.key).unwrap();
    delivery
        .link_pr(
            Caller::Human,
            t.id,
            &format!("https://github.com/{repo}/pull/7"),
        )
        .await
        .unwrap();
    head(store, &repo.to_string(), "aaa").await;
    t
}

async fn head(store: &Arc<dyn Store>, repo: &str, sha: &str) {
    store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: repo.into(),
                number: 7,
                state: PrState::Open,
                title: "t".into(),
                head_ref: "feat".into(),
                head_sha: sha.into(),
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
}

async fn dequeue_action(
    store: &Arc<dyn Store>,
    task: &Task,
    repo: &str,
    head: &str,
    event: &str,
    now: OffsetDateTime,
) {
    let detail = serde_json::json!({"reason": "checks_failed"});
    dequeue_action_with(
        store,
        task,
        repo,
        head,
        event,
        now,
        ActionOutcome::Done,
        &detail,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn dequeue_action_with(
    store: &Arc<dyn Store>,
    task: &Task,
    repo: &str,
    head: &str,
    event: &str,
    now: OffsetDateTime,
    outcome: ActionOutcome,
    detail: &serde_json::Value,
) {
    let key = PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: repo.into(),
        number: 7,
    };
    store
        .record_engine_action(&EngineActionWrite {
            key: &key,
            head_sha: head,
            rule: "dequeue_note",
            task_id: Some(task.id.as_uuid()),
            decision: DecisionKind::Action,
            action_kind: Some("note_dequeued"),
            idempotency_key: Some(event),
            reason: "removed from queue",
            mode: ActionMode::Live,
            outcome,
            error_class: None,
            credential: None,
            detail,
            now,
            source: None,
        })
        .await
        .unwrap();
}

store_matrix!(
    repeated_dequeues_are_scoped_to_current_linked_pr_head,
    |store: Arc<dyn Store>| async move {
        let first = linked(&store, "github.com/acme/dequeue-one").await;
        let second = linked(&store, "github.com/acme/dequeue-two").await;
        let expired = linked(&store, "github.com/acme/dequeue-expired").await;
        let first_repo = axle::delivery::links::repo_of_key("github.com/acme/dequeue-one")
            .unwrap()
            .to_string();
        let second_repo = axle::delivery::links::repo_of_key("github.com/acme/dequeue-two")
            .unwrap()
            .to_string();
        let expired_repo = axle::delivery::links::repo_of_key("github.com/acme/dequeue-expired")
            .unwrap()
            .to_string();

        // A retry of one event bumps the ledger row's seen_count, not its distinct-event count.
        dequeue_action(&store, &first, &first_repo, "aaa", "event-a", T0).await;
        dequeue_action(
            &store,
            &first,
            &first_repo,
            "aaa",
            "event-a",
            T0 + Duration::minutes(1),
        )
        .await;
        assert!(store.repeated_dequeues_since(T0).await.unwrap().is_empty());
        dequeue_action(
            &store,
            &first,
            &first_repo,
            "aaa",
            "event-b",
            T0 + Duration::minutes(2),
        )
        .await;

        // A second linked PR is counted independently.
        dequeue_action(
            &store,
            &second,
            &second_repo,
            "aaa",
            "event-a",
            T0 + Duration::hours(1),
        )
        .await;
        dequeue_action(
            &store,
            &second,
            &second_repo,
            "aaa",
            "event-b",
            T0 + Duration::hours(1) + Duration::minutes(1),
        )
        .await;

        // Two old events do not count when they precede the caller's rolling window.
        dequeue_action(&store, &expired, &expired_repo, "aaa", "event-a", T0).await;
        dequeue_action(
            &store,
            &expired,
            &expired_repo,
            "aaa",
            "event-b",
            T0 + Duration::minutes(1),
        )
        .await;

        // Recording those old events again (a new outcome writes a new ledger row) inside the
        // window does not bring them back: each event counts from its first observation.
        let detail = serde_json::json!({"reason": "checks_failed"});
        for event in ["event-a", "event-b"] {
            dequeue_action_with(
                &store,
                &expired,
                &expired_repo,
                "aaa",
                event,
                T0 + Duration::hours(2),
                ActionOutcome::Failed,
                &detail,
            )
            .await;
        }

        // Removals observed late count from when they happened (`detail.at`), not when seen.
        let late = linked(&store, "github.com/acme/dequeue-late").await;
        let late_repo = axle::delivery::links::repo_of_key("github.com/acme/dequeue-late")
            .unwrap()
            .to_string();
        let old = serde_json::json!({"reason": "checks_failed", "at": "2026-12-12T04:00:00Z"});
        for event in ["event-a", "event-b"] {
            dequeue_action_with(
                &store,
                &late,
                &late_repo,
                "aaa",
                event,
                T0 + Duration::hours(3),
                ActionOutcome::Done,
                &old,
            )
            .await;
        }

        // A new observed head resets the first PR's evidence to the new head's events.
        head(&store, &first_repo, "bbb").await;
        dequeue_action(
            &store,
            &first,
            &first_repo,
            "bbb",
            "event-c",
            T0 + Duration::hours(24),
        )
        .await;
        let rows = store
            .repeated_dequeues_since(T0 + Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task_id, second.id.as_uuid());
        assert_eq!(rows[0].key.repo_path, second_repo);
        assert_eq!(rows[0].head_sha, "aaa");
        assert_eq!(rows[0].count, 2);
    }
);

fn q(state: &str, position: i64) -> Option<PrQueue> {
    Some(PrQueue {
        state: state.into(),
        position,
    })
}

fn write(task: &Task, repo: &str, head: &str, queue: Option<PrQueue>, min: i64) -> PrQueueWrite {
    PrQueueWrite {
        task: task.id,
        repo: repo.into(),
        number: 7,
        head_sha: head.into(),
        queue,
        observed_at: T0 + time::Duration::minutes(min),
    }
}

async fn shown(store: &Arc<dyn Store>, task: &Task) -> Option<PrQueue> {
    store.task_pr(task.id).await.unwrap().unwrap().merge_queue
}

store_matrix!(
    queue_entry_is_written_at_the_head_and_reports_changes,
    |store| async move {
        let task = linked(&store, "github.com/acme/web").await;
        let repo = "acme/web";
        assert_eq!(shown(&store, &task).await, None);
        assert_eq!(
            store
                .set_pr_queue(&write(&task, repo, "aaa", q("queued", 3), 1))
                .await
                .unwrap(),
            Some(true)
        );
        assert_eq!(shown(&store, &task).await, q("queued", 3));
        // The same entry again: written (its time moves), unchanged.
        assert_eq!(
            store
                .set_pr_queue(&write(&task, repo, "aaa", q("queued", 3), 2))
                .await
                .unwrap(),
            Some(false)
        );
        // It moves up the queue.
        assert_eq!(
            store
                .set_pr_queue(&write(&task, repo, "aaa", q("awaiting_checks", 1), 3))
                .await
                .unwrap(),
            Some(true)
        );
        assert_eq!(shown(&store, &task).await, q("awaiting_checks", 1));
        // Dequeued.
        assert_eq!(
            store
                .set_pr_queue(&write(&task, repo, "aaa", None, 4))
                .await
                .unwrap(),
            Some(true)
        );
        assert_eq!(shown(&store, &task).await, None);
    }
);

store_matrix!(
    an_older_reading_or_another_head_is_not_written,
    |store| async move {
        let task = linked(&store, "github.com/acme/web").await;
        let repo = "acme/web";
        store
            .set_pr_queue(&write(&task, repo, "aaa", None, 5))
            .await
            .unwrap();
        // A reading taken before the stored one (a slower pass) is refused.
        assert_eq!(
            store
                .set_pr_queue(&write(&task, repo, "aaa", q("queued", 1), 4))
                .await
                .unwrap(),
            None
        );
        assert_eq!(shown(&store, &task).await, None);
        // A reading at another head is refused.
        assert_eq!(
            store
                .set_pr_queue(&write(&task, repo, "bbb", q("queued", 1), 6))
                .await
                .unwrap(),
            None
        );
        // An unknown PR is refused.
        let mut other = write(&task, repo, "aaa", q("queued", 1), 6);
        other.number = 8;
        assert_eq!(store.set_pr_queue(&other).await.unwrap(), None);
    }
);

store_matrix!(
    a_push_after_the_reading_reads_as_not_queued,
    |store| async move {
        let task = linked(&store, "github.com/acme/web").await;
        store
            .set_pr_queue(&write(&task, "acme/web", "aaa", q("queued", 2), 1))
            .await
            .unwrap();
        head(&store, "acme/web", "bbb").await;
        assert_eq!(
            shown(&store, &task).await,
            None,
            "the entry was for head aaa"
        );
        // The next reading at the new head is written and shows.
        assert_eq!(
            store
                .set_pr_queue(&write(&task, "acme/web", "bbb", q("queued", 4), 2))
                .await
                .unwrap(),
            Some(true)
        );
        assert_eq!(shown(&store, &task).await, q("queued", 4));
    }
);

store_matrix!(
    another_repository_with_the_same_number_is_untouched,
    |store| async move {
        let web = linked(&store, "github.com/acme/web").await;
        let api = linked(&store, "github.com/acme/api").await;
        // The write names web's task with api's repository: no row matches.
        assert_eq!(
            store
                .set_pr_queue(&write(&web, "acme/api", "aaa", q("queued", 1), 1))
                .await
                .unwrap(),
            None
        );
        store
            .set_pr_queue(&write(&web, "acme/web", "aaa", q("queued", 1), 1))
            .await
            .unwrap();
        assert_eq!(shown(&store, &web).await, q("queued", 1));
        assert_eq!(shown(&store, &api).await, None);
    }
);
