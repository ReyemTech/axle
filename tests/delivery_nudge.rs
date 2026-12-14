//! A task's status change, and a PR link, nudge the delivery engine for the repos of the
//! task's PRs at once (`Notifier::changed`), so gates reading task state do not wait for the
//! reconcile sweep.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, DeliveryStage, PrLinkedBy, Project, ProjectDelivery, SessionId, Task, TaskStatus,
};
use axle::events::EventBus;
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::{LinkPrRequest, NewTaskPr, PrKey, REPO_WORK, Store, WorkReason};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-13 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

/// One agent session in a project with stages, over services sharing one bus.
struct Fx {
    store: Arc<dyn Store>,
    tasks: TaskService,
    delivery: DeliveryService,
    owner: Resolved,
    project: Project,
}

impl Fx {
    /// `engine_on`: whether the GitHub source is on (`EventBus::enable_engine_nudges`).
    async fn new(store: Arc<dyn Store>, engine_on: bool) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let bus = EventBus::new(store.clone(), clock.clone());
        if engine_on {
            bus.enable_engine_nudges("github.com".into());
        }
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            time::Duration::minutes(15),
            time::Duration::hours(2),
            time::Duration::seconds(90),
        )
        .with_events(bus.clone());
        let delivery = DeliveryService::new(store.clone(), clock.clone()).with_events(bus);
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        let project = owner.project.clone().unwrap();
        let mut d = ProjectDelivery::defaults(&project, T0);
        d.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
        store.set_project_delivery(&d, None, None).await.unwrap();
        Fx {
            store,
            tasks,
            delivery,
            owner,
            project,
        }
    }

    async fn claimed(&self, title: &str) -> Task {
        let task = self
            .tasks
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.tasks.claim(&self.owner, task.id).await.unwrap();
        self.store.get_task(task.id).await.unwrap().unwrap()
    }

    /// Links PR `n` straight in the store, which nudges nothing.
    async fn link_in_store(&self, task: &Task, n: i64) {
        self.store
            .link_pr(&LinkPrRequest {
                task: task.id,
                pr: NewTaskPr {
                    repo: "reyemtech/axle".into(),
                    number: Some(n),
                    url: format!("https://github.com/reyemtech/axle/pull/{n}"),
                    linked_by: PrLinkedBy::Agent,
                },
                actor: Actor::Agent(self.owner.agent.id, self.owner.session.id),
                token: Some(self.owner.session.token_id),
                now: T0,
            })
            .await
            .unwrap();
    }

    async fn complete(&self, task: &Task) -> Task {
        self.tasks
            .complete(
                &self.owner,
                task.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap()
    }

    /// The engine's queued work for the whole `reyemtech/axle` repo.
    async fn repo_work(&self) -> Option<axle::store::EngineWork> {
        self.store
            .engine_work(&PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "reyemtech/axle".into(),
                number: REPO_WORK,
            })
            .await
            .unwrap()
    }

    async fn queue_len(&self) -> usize {
        self.store.list_engine_work(100).await.unwrap().len()
    }
}

store_matrix!(complete_nudges_engine_for_pr_repo, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store, true).await;
    let task = fx.claimed("with a PR").await;
    fx.link_in_store(&task, 395).await;
    assert_eq!(fx.queue_len().await, 0, "a store link alone nudges nothing");

    let done = fx.complete(&task).await;
    assert_eq!(done.status, TaskStatus::Delivering);
    let work = fx.repo_work().await.expect("the repo is queued");
    assert_eq!(work.reason, WorkReason::Nudge);
    assert_eq!(fx.queue_len().await, 1, "one nudge per repo");
});

store_matrix!(link_nudges_engine, |store: Arc<dyn Store>| async move {
    let fx = Fx::new(store, true).await;
    let task = fx.claimed("linked").await;
    fx.delivery
        .link_pr(
            Caller::Agent(&fx.owner),
            task.id,
            "https://github.com/reyemtech/axle/pull/7",
        )
        .await
        .unwrap();
    let work = fx.repo_work().await.expect("the repo is queued");
    assert_eq!(work.reason, WorkReason::Nudge);
});

store_matrix!(
    task_without_pr_nudges_nothing,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store, true).await;
        let task = fx.claimed("no PR").await;
        let done = fx.complete(&task).await;
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(fx.queue_len().await, 0);
    }
);

store_matrix!(
    engine_off_nudges_nothing,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store, false).await;
        let task = fx.claimed("with a PR, no GitHub source").await;
        fx.link_in_store(&task, 9).await;
        fx.complete(&task).await;
        assert_eq!(fx.queue_len().await, 0);
    }
);

/// PR `n`'s row as the engine read it: open at head `aaaaaaaa1`.
async fn open_at_head(store: &dyn Store, n: i64) {
    store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "reyemtech/axle".into(),
                number: n,
                state: axle::domain::PrState::Open,
                title: "t".into(),
                head_ref: "feat".into(),
                head_sha: "aaaaaaaa1".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
            },
            T0,
        )
        .await
        .unwrap();
}

// The engine's own clean completion (claimed → delivering) nudges too, so the auto-merge
// decision that pass already made on "claimed" is taken again at once.
store_matrix!(engine_auto_complete_nudges_engine, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store, true).await;
    let task = fx.claimed("auto-completed").await;
    fx.link_in_store(&task, 402).await;
    open_at_head(&*fx.store, 402).await;
    assert_eq!(fx.queue_len().await, 0);

    let effect = fx
        .delivery
        .engine_complete_clean(&task, &[("reyemtech/axle", 402, "aaaaaaaa1")], None)
        .await
        .unwrap();
    assert!(
        matches!(
            effect,
            axle::service::delivery::engine_effects::Effect::Done(_)
        ),
        "{effect:?}"
    );
    assert_eq!(
        fx.store.get_task(task.id).await.unwrap().unwrap().status,
        TaskStatus::Delivering
    );
    let work = fx.repo_work().await.expect("the repo is queued");
    assert_eq!(work.reason, WorkReason::Nudge);
});

// The completion runs inside the engine's pass over the repo, whose queue row is leased:
// the nudge marks that row to run once more when the pass ends, so the decision the pass
// made before the completion does not stand until the next reconcile.
store_matrix!(
    engine_auto_complete_during_a_pass_requeues_it,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store, true).await;
        let task = fx.claimed("auto-completed mid-pass").await;
        fx.link_in_store(&task, 402).await;
        open_at_head(&*fx.store, 402).await;
        let key = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "reyemtech/axle".into(),
            number: REPO_WORK,
        };
        fx.store
            .enqueue_engine_work(&axle::store::NewEngineWork {
                key: &key,
                reason: WorkReason::Reconcile,
                not_before: T0,
                now: T0,
            })
            .await
            .unwrap();
        let leased = fx
            .store
            .claim_engine_work(T0, time::Duration::minutes(5))
            .await
            .unwrap()
            .expect("the pass leases the repo");
        assert!(!leased.requeue);

        fx.delivery
            .engine_complete_clean(&task, &[("reyemtech/axle", 402, "aaaaaaaa1")], None)
            .await
            .unwrap();
        let work = fx.repo_work().await.expect("the row is still there");
        assert!(work.requeue, "the leased pass runs once more: {work:?}");
    }
);
