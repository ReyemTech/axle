//! PR stacks in the store: a task holds several PRs, read back in stack order; linking
//! appends, unlinking removes one, and the task's current PR is its last open one.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, DeliveryStage, PrLinkedBy, PrState, Project, ProjectDelivery, Task, TaskId,
};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{LinkOutcome, LinkPrRequest, NewTaskPr, PrSnapshot, Store};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-02 9:00 UTC);
const KEY: &str = "github.com/acme/web";
const REPO: &str = "acme/web";

struct Sx {
    store: Arc<dyn Store>,
    svc: TaskService,
    project: Project,
}

fn url(n: i64) -> String {
    format!("https://github.com/{REPO}/pull/{n}")
}

impl Sx {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = TaskService::new(
            store.clone(),
            clock,
            time::Duration::minutes(15),
            time::Duration::hours(2),
            time::Duration::seconds(90),
        );
        let project = store.upsert_project(KEY, "web", T0).await.unwrap();
        Sx {
            store,
            svc,
            project,
        }
    }

    async fn task(&self, title: &str) -> Task {
        self.svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project.id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    /// Delivery on (In PR, Merged) with the GitHub source reading `acme/web`.
    async fn github(&self) {
        let mut d = ProjectDelivery::defaults(&self.project, T0);
        d.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
        d.repo = Some(REPO.into());
        d.github_enabled = true;
        self.store
            .set_project_delivery(&d, None, None)
            .await
            .unwrap();
    }

    /// Links PR `#n` to `task` at `T0 + minute` minutes.
    async fn link_at(&self, task: TaskId, n: i64, minute: i64) -> LinkOutcome {
        self.store
            .link_pr(&LinkPrRequest {
                task,
                pr: NewTaskPr {
                    repo: REPO.into(),
                    number: Some(n),
                    url: url(n),
                    linked_by: PrLinkedBy::Agent,
                },
                actor: Actor::Human,
                token: None,
                now: T0 + time::Duration::minutes(minute),
            })
            .await
            .unwrap()
    }

    /// GitHub's view of PR `#n`: `head` onto `base`, in `state`.
    async fn snapshot(&self, n: i64, head: &str, base: &str, state: PrState) {
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: REPO.into(),
                    number: n,
                    state,
                    title: format!("PR {n}"),
                    head_ref: head.into(),
                    head_sha: format!("{head}-sha"),
                    base_ref: base.into(),
                    default_branch: Some("main".into()),
                    merged_at: (state == PrState::Merged).then_some(T0),
                    merge_commit_sha: None,
                    mergeable: None,
                },
                T0,
            )
            .await
            .unwrap()
            .expect("the PR is linked");
    }

    /// The task's PRs as `(number, position, of)`.
    async fn stack(&self, task: TaskId) -> Vec<(Option<i64>, u32, u32)> {
        self.store
            .task_prs(&[task])
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.number, p.position, p.of))
            .collect()
    }

    async fn current(&self, task: TaskId) -> Option<i64> {
        self.store
            .task_pr(task)
            .await
            .unwrap()
            .and_then(|p| p.number)
    }
}

store_matrix!(link_second_pr_appends, |store: Arc<dyn Store>| async move {
    let sx = Sx::new(store).await;
    let task = sx.task("ship").await;
    assert!(matches!(
        sx.link_at(task.id, 1, 0).await,
        LinkOutcome::Linked {
            position: 1,
            of: 1,
            ..
        }
    ));
    let LinkOutcome::Linked {
        task: t,
        position,
        of,
    } = sx.link_at(task.id, 2, 1).await
    else {
        panic!("expected Linked");
    };
    assert_eq!((position, of), (2, 2));
    assert_eq!(t.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(
        sx.stack(task.id).await,
        vec![(Some(1), 1, 2), (Some(2), 2, 2)]
    );
    let prs = sx.store.task_prs(&[task.id]).await.unwrap();
    assert_eq!(prs[0].linked_at, T0);
    assert_eq!(prs[1].linked_at, T0 + time::Duration::minutes(1));
});

store_matrix!(
    link_same_pr_is_unchanged,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        sx.link_at(task.id, 2, 1).await;
        // The first PR again, though the task's current PR is the second.
        assert!(matches!(
            sx.link_at(task.id, 1, 2).await,
            LinkOutcome::Unchanged(_)
        ));
        assert_eq!(sx.stack(task.id).await.len(), 2);
    }
);

store_matrix!(
    link_pr_of_other_task_is_taken,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let (a, b) = (sx.task("a").await, sx.task("b").await);
        sx.link_at(a.id, 1, 0).await;
        sx.link_at(a.id, 2, 1).await;
        assert_eq!(sx.link_at(b.id, 1, 2).await, LinkOutcome::TakenBy(a.id));
        assert_eq!(sx.link_at(b.id, 2, 2).await, LinkOutcome::TakenBy(a.id));
        assert!(sx.stack(b.id).await.is_empty());
    }
);

store_matrix!(
    stack_order_follows_base_chain,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        // Linked out of order: #3, #1, #2.
        for (minute, n) in [3, 1, 2].into_iter().enumerate() {
            sx.link_at(task.id, n, minute as i64).await;
        }
        sx.snapshot(1, "a", "main", PrState::Open).await;
        sx.snapshot(2, "b", "a", PrState::Open).await;
        sx.snapshot(3, "c", "b", PrState::Open).await;
        assert_eq!(
            sx.stack(task.id).await,
            vec![(Some(1), 1, 3), (Some(2), 2, 3), (Some(3), 3, 3)]
        );
        // Each snapshot wrote its own row only.
        let heads: Vec<_> = sx
            .store
            .task_prs(&[task.id])
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.head_ref)
            .collect();
        assert_eq!(
            heads,
            vec![Some("a".into()), Some("b".into()), Some("c".into())]
        );
        // Two tasks' stacks come back grouped, each in its own order.
        let other = sx.task("other").await;
        sx.link_at(other.id, 9, 9).await;
        let both = sx.store.task_prs(&[other.id, task.id]).await.unwrap();
        let mut tasks: Vec<_> = both.iter().map(|p| p.task_id).collect();
        tasks.dedup();
        assert_eq!(tasks.len(), 2);
    }
);

store_matrix!(task_pr_is_last_open_then_last_merged, |store: Arc<
    dyn Store,
>| async move {
    let sx = Sx::new(store).await;
    let task = sx.task("ship").await;
    sx.link_at(task.id, 1, 0).await;
    sx.link_at(task.id, 2, 1).await;
    sx.link_at(task.id, 3, 2).await;
    sx.snapshot(1, "a", "main", PrState::Merged).await;
    sx.snapshot(2, "b", "a", PrState::Open).await;
    sx.snapshot(3, "c", "b", PrState::Open).await;
    assert_eq!(sx.current(task.id).await, Some(3));
    sx.snapshot(3, "c", "b", PrState::Closed).await;
    assert_eq!(sx.current(task.id).await, Some(2));
    sx.snapshot(2, "b", "a", PrState::Merged).await;
    assert_eq!(sx.current(task.id).await, Some(2));
    // The closed PR sits last.
    assert_eq!(
        sx.stack(task.id).await,
        vec![(Some(1), 1, 3), (Some(2), 2, 3), (Some(3), 3, 3)]
    );
});

store_matrix!(
    unlink_one_pr_keeps_the_rest,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        sx.link_at(task.id, 2, 1).await;
        // A PR the task does not hold removes nothing.
        assert!(
            sx.store
                .unlink_pr(task.id, &url(7), Actor::Human, None, T0)
                .await
                .unwrap()
                .is_none()
        );
        let removed = sx
            .store
            .unlink_pr(task.id, &url(1), Actor::Human, None, T0)
            .await
            .unwrap()
            .expect("removed");
        assert_eq!(removed.number, Some(1));
        assert_eq!(sx.stack(task.id).await, vec![(Some(2), 1, 1)]);
        let t = sx.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(t.delivery_stage, Some(DeliveryStage::InPr));
        // The last PR clears the stage.
        sx.store
            .unlink_pr(task.id, &url(2), Actor::Human, None, T0)
            .await
            .unwrap()
            .expect("removed");
        let t = sx.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(t.delivery_stage, None);
        assert!(sx.stack(task.id).await.is_empty());
    }
);

store_matrix!(
    fallback_links_when_pr_is_unlinked_even_if_task_has_one,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        let outcome = sx
            .store
            .link_pr(&LinkPrRequest {
                task: task.id,
                pr: NewTaskPr {
                    repo: REPO.into(),
                    number: Some(2),
                    url: url(2),
                    linked_by: PrLinkedBy::BranchMatch,
                },
                actor: Actor::Human,
                token: None,
                now: T0,
            })
            .await
            .unwrap();
        assert!(matches!(outcome, LinkOutcome::Linked { of: 2, .. }));
    }
);

store_matrix!(
    in_flight_has_one_row_per_pr,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        sx.github().await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        sx.link_at(task.id, 2, 1).await;
        sx.snapshot(1, "a", "main", PrState::Open).await;
        sx.snapshot(2, "b", "a", PrState::Open).await;
        let rows: Vec<_> = sx
            .store
            .delivery_in_flight()
            .await
            .unwrap()
            .into_iter()
            .map(|f| (f.task.id, f.pr.number, f.pr.position))
            .collect();
        assert_eq!(rows, vec![(task.id, Some(1), 1), (task.id, Some(2), 2)]);
    }
);
