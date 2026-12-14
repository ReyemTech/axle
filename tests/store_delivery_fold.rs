//! Delivery across a project merge (adopting a git remote): stage settings, PR links and
//! signals of a folded project resolve to its survivor.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Adoption, DeliverySignal, DeliveryStage, PrLinkedBy, Project, ProjectId, SessionId,
    SignalKind, SignalOutcome, SignalSource, Task, TaskEventKind, TaskStatus,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::{LinkOutcome, LinkPrRequest, NewTaskPr, SignalInsert, Store};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const FOLDER: &str = "0123456789abcdef";
const LOCAL: &str = "local/mac/axl-saas";
const GIT: &str = "github.com/acme/axle-saas";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: TaskService,
    delivery: DeliveryService,
    token: axle::domain::TokenId,
}

impl Env {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let token = common::token(&*store).await;
        Self {
            tasks: TaskService::new(
                store.clone(),
                clock.clone(),
                time::Duration::minutes(15),
                time::Duration::hours(2),
                time::Duration::seconds(90),
            ),
            delivery: DeliveryService::new(store.clone(), clock.clone()),
            store,
            clock,
            token,
        }
    }

    async fn session(&self, key: &str, folder: Option<&str>) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(key.into()),
                folder: folder.map(str::to_string),
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: self.token,
            },
        )
        .await
        .unwrap()
    }

    async fn stages(&self, project: &Project, stages: &[DeliveryStage]) {
        self.delivery
            .set_stages(project, stages.to_vec())
            .await
            .unwrap();
    }

    /// The folder gains the git remote and the owner moves its tasks and history to it.
    async fn adopt(&self, local: ProjectId) {
        self.session(GIT, Some(FOLDER)).await;
        let out = IdentityService::adopt(&*self.store, &*self.clock, local)
            .await
            .unwrap();
        assert!(matches!(out, Adoption::Merged(_)), "{out:?}");
    }

    /// A task of `by`'s project, claimed by `by`, with PR `#n` linked.
    async fn with_pr(&self, by: &Resolved, n: i64) -> Task {
        let task = self
            .tasks
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: by.project.clone().unwrap().id,
                    title: format!("ship #{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.tasks.claim(by, task.id).await.unwrap();
        let out = self
            .store
            .link_pr(&LinkPrRequest {
                task: task.id,
                pr: NewTaskPr {
                    repo: "acme/axle-saas".into(),
                    number: Some(n),
                    url: format!("https://github.com/acme/axle-saas/pull/{n}"),
                    linked_by: PrLinkedBy::Agent,
                    project_id: None,
                },
                actor: Actor::Agent(by.agent.id, by.session.id),
                token: Some(by.session.token_id),
                now: self.clock.now(),
            })
            .await
            .unwrap();
        assert!(matches!(out, LinkOutcome::Linked { .. }), "{out:?}");
        self.store.get_task(task.id).await.unwrap().unwrap()
    }

    async fn complete(&self, by: &Resolved, task: &Task) -> Task {
        self.tasks
            .complete(
                by,
                task.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap()
    }
}

fn signal(project: ProjectId, delivery_id: &str) -> DeliverySignal {
    DeliverySignal {
        id: uuid::Uuid::now_v7(),
        project_id: project,
        kind: SignalKind::Merged,
        source: SignalSource::Webhook,
        version: None,
        sha: None,
        environment: None,
        url: None,
        delivery_id: Some(delivery_id.into()),
        outcome: SignalOutcome::Unmatched,
        matched: 0,
        received_at: T0,
    }
}

store_matrix!(stages_move_to_a_survivor_without_settings, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let local = env.session(LOCAL, Some(FOLDER)).await.project.unwrap();
    let target = env.session(GIT, None).await.project.unwrap();
    env.stages(&local, &[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    env.adopt(local.id).await;

    let rows = env.store.list_project_delivery().await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let d = &rows[0];
    assert_eq!(d.project_id, target.id);
    assert_eq!(d.stages, [DeliveryStage::InPr, DeliveryStage::Merged]);
    // Its repo and sources come from the survivor's git key, not the local one.
    assert_eq!(d.repo.as_deref(), Some("acme/axle-saas"));
    assert!(d.github_enabled);
    // A read by the folded id resolves to the survivor's settings.
    let folded = env
        .store
        .get_project_delivery(local.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&folded, d);
});

store_matrix!(
    survivor_keeps_its_stages_and_refold_finishes_folded_tasks,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let folded = env.session(LOCAL, Some(FOLDER)).await;
        let local = folded.project.clone().unwrap();
        let target = env.session(GIT, None).await.project.unwrap();
        env.stages(&target, &[DeliveryStage::InPr]).await;
        env.stages(&local, &[DeliveryStage::InPr, DeliveryStage::Merged])
            .await;
        let task = env.with_pr(&folded, 7).await;
        let delivering = env.complete(&folded, &task).await;
        assert_eq!(delivering.status, TaskStatus::Delivering);

        env.adopt(local.id).await;
        let rows = env.store.list_project_delivery().await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].project_id, target.id);
        assert_eq!(rows[0].stages, [DeliveryStage::InPr]);
        let moved = env.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(moved.project_id, target.id);
        let pr = env.store.task_pr(task.id).await.unwrap().unwrap();
        assert_eq!(pr.project_id, target.id);

        // The survivor's last stage is `in_pr`, which the task has reached.
        let finished = env.delivery.refold(&target).await.unwrap();
        assert_eq!(finished.iter().map(|t| t.id).collect::<Vec<_>>(), [task.id]);
        let done = env.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        let last = env.store.task_events(task.id).await.unwrap();
        assert_eq!(last.last().unwrap().kind, TaskEventKind::Delivered);
        // A project without stored settings is left alone.
        let other = env
            .session("github.com/acme/other", None)
            .await
            .project
            .unwrap();
        assert!(env.delivery.refold(&other).await.unwrap().is_empty());
        assert_eq!(env.store.list_project_delivery().await.unwrap().len(), 1);
    }
);

store_matrix!(writes_with_folded_ids_land_on_the_survivor, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let folded = env.session(LOCAL, Some(FOLDER)).await;
    let local = folded.project.clone().unwrap();
    let survivor = env.session(GIT, None).await;
    let target = survivor.project.clone().unwrap();
    // Both projects logged a signal with delivery id `d-1` before the merge.
    for p in [local.id, target.id] {
        assert_eq!(
            env.store.insert_signal(&signal(p, "d-1")).await.unwrap(),
            SignalInsert::Inserted
        );
    }
    env.adopt(local.id).await;

    // A stage save through the folded project (a stale page) lands on the survivor.
    env.stages(&local, &[DeliveryStage::Merged]).await;
    let rows = env.store.list_project_delivery().await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].project_id, target.id);
    assert_eq!(rows[0].stages, [DeliveryStage::Merged]);

    // A signal under the folded id is the survivor's: `d-1` is a duplicate there.
    assert_eq!(
        env.store
            .insert_signal(&signal(local.id, "d-1"))
            .await
            .unwrap(),
        SignalInsert::Duplicate
    );
    assert_eq!(
        env.store
            .insert_signal(&signal(local.id, "d-2"))
            .await
            .unwrap(),
        SignalInsert::Inserted
    );
    assert_eq!(
        env.store
            .insert_signal(&signal(target.id, "d-2"))
            .await
            .unwrap(),
        SignalInsert::Duplicate
    );

    // A link by the folded agent's stale id records the survivor agent.
    let task = env.with_pr(&folded, 9).await;
    assert_eq!(task.project_id, target.id);
    let linked = env
        .store
        .task_events(task.id)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == TaskEventKind::PrLinked)
        .unwrap();
    assert_eq!(
        linked.actor,
        Actor::Agent(survivor.agent.id, folded.session.id)
    );
    let pr = env.store.task_pr(task.id).await.unwrap().unwrap();
    assert_eq!(pr.project_id, target.id);
});
