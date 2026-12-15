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
use axle::store::{PrQueueWrite, PrSnapshot, Store};
use time::OffsetDateTime;
use time::macros::datetime;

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
