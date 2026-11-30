//! The two store writes the GitHub poller's auto-complete makes (`delivery.auto_complete_on_clean_pr`):
//! the system completion of a claimed task (`complete_task`, guarded by owner session and
//! version) and the reopen of a delivering one (`transition_task` delivering → claimed).

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, Address, DeliveryStage, Importance, Message, MessageId, MessageKind, PrLinkedBy,
    ProjectDelivery, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{
    CompleteRequest, LeaseUpdate, LinkPrRequest, NewTaskPr, Store, TransitionRequest,
};
use time::macros::datetime;
use uuid::Uuid;

const T0: time::OffsetDateTime = datetime!(2026-11-30 9:00 UTC);
const T1: time::OffsetDateTime = datetime!(2026-11-30 9:10 UTC);
const T2: time::OffsetDateTime = datetime!(2026-11-30 9:20 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

struct Fx {
    store: Arc<dyn Store>,
    svc: TaskService,
    owner: Resolved,
}

impl Fx {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = TaskService::new(
            store.clone(),
            clock.clone(),
            time::Duration::minutes(15),
            time::Duration::hours(2),
            time::Duration::seconds(90),
        );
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
        Fx { store, svc, owner }
    }

    /// A task claimed by the owner with PR #12 linked.
    async fn claimed_with_pr(&self) -> Task {
        let project = self.owner.project.clone().unwrap();
        let task = self
            .svc
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: project.id,
                    title: "ship".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.svc.claim(&self.owner, task.id).await.unwrap();
        self.store
            .link_pr(&LinkPrRequest {
                task: task.id,
                pr: NewTaskPr {
                    repo: "reyemtech/axle".into(),
                    number: Some(12),
                    url: "https://github.com/reyemtech/axle/pull/12".into(),
                    linked_by: PrLinkedBy::Agent,
                },
                actor: Actor::Agent(self.owner.agent.id, self.owner.session.id),
                token: Some(self.owner.session.token_id),
                now: T0,
                replace: true,
            })
            .await
            .unwrap();
        self.get(task.id).await
    }

    async fn get(&self, id: TaskId) -> Task {
        self.store.get_task(id).await.unwrap().unwrap()
    }

    fn note(&self, task: &Task, subject: &str, at: time::OffsetDateTime) -> Message {
        Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Task(task.id),
            subject: Some(subject.into()),
            body: format!("{subject}: PR #12"),
            importance: Importance::High,
            task_id: Some(task.id),
            reply_to: None,
            created_at: at,
            kind: MessageKind::System,
            options: Vec::new(),
        }
    }

    /// The poller's completion of `task` as it was read (owner session and version guards).
    fn auto_complete(&self, task: &Task, at: time::OffsetDateTime) -> CompleteRequest {
        CompleteRequest {
            transition: TransitionRequest {
                task: task.id,
                from: vec![TaskStatus::Claimed],
                to: Some(TaskStatus::Done),
                owner: task.owner_session_id,
                lease: LeaseUpdate::Clear,
                clear_owner: false,
                now: at,
                token: None,
                event: TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task.id,
                    at,
                    actor: Actor::Human,
                    kind: TaskEventKind::Done,
                    note: Some("auto-completed".into()),
                    payload: Some(serde_json::json!({ "summary": "auto-completed" })),
                },
                plan_from: None,
                plan_to: None,
                message: Some(self.note(task, "Auto-completed", at)),
                latest_plan: None,
                archive_plans: false,
                block: None,
                unblock: None,
                version: Some(task.version),
                sanctioned: None,
            },
            link: None,
        }
    }

    /// The poller's reopen of `task` as it was read.
    fn reopen(&self, task: &Task, at: time::OffsetDateTime) -> TransitionRequest {
        TransitionRequest {
            task: task.id,
            from: vec![TaskStatus::Delivering],
            to: Some(TaskStatus::Claimed),
            owner: task.owner_session_id,
            lease: LeaseUpdate::Set(at + time::Duration::minutes(15)),
            clear_owner: false,
            now: at,
            token: None,
            event: TaskEvent {
                id: Uuid::now_v7(),
                task_id: task.id,
                at,
                actor: Actor::Human,
                kind: TaskEventKind::Reopened,
                note: Some("new review findings".into()),
                payload: Some(serde_json::json!({ "number": 12 })),
            },
            plan_from: None,
            plan_to: None,
            message: Some(self.note(task, "Back to claimed", at)),
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            version: Some(task.version),
            sanctioned: None,
        }
    }

    async fn subjects(&self, id: TaskId) -> Vec<String> {
        self.store
            .task_thread(id)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter_map(|m| m.subject)
            .collect()
    }
}

store_matrix!(
    system_completion_is_guarded_and_once,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store).await;
        let task = fx.claimed_with_pr().await;

        // A read gone stale (the task changed since) misses and writes nothing.
        let mut stale = task.clone();
        stale.version -= 1;
        assert!(
            fx.store
                .complete_task(&fx.auto_complete(&stale, T1))
                .await
                .unwrap()
                .is_none()
        );
        assert!(fx.subjects(task.id).await.is_empty());

        let done = fx
            .store
            .complete_task(&fx.auto_complete(&task, T1))
            .await
            .unwrap()
            .expect("the completion applies");
        let t = done.transitioned.task;
        assert_eq!(t.status, TaskStatus::Delivering);
        assert_eq!(t.owner_session_id, Some(fx.owner.session.id));
        assert_eq!(t.delivery_stage, Some(DeliveryStage::InPr));
        assert!(t.lease_expires_at.is_none());
        assert_eq!(fx.subjects(task.id).await, ["Auto-completed"]);
        let events = fx.store.task_events(task.id).await.unwrap();
        let last = events.last().unwrap();
        assert_eq!(last.kind, TaskEventKind::Done);
        assert_eq!(last.actor, Actor::Human);
        assert_eq!(last.payload.as_ref().unwrap()["delivering"], "in_pr");

        // The same poll again: the task is no longer claimed, nothing more is written.
        assert!(
            fx.store
                .complete_task(&fx.auto_complete(&task, T2))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(fx.subjects(task.id).await.len(), 1);
    }
);

store_matrix!(
    reopen_returns_to_the_owner_once,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store).await;
        let task = fx.claimed_with_pr().await;
        let delivering = fx
            .store
            .complete_task(&fx.auto_complete(&task, T1))
            .await
            .unwrap()
            .unwrap()
            .transitioned
            .task;

        // A stale read (a merge moved the task since) misses.
        let mut stale = delivering.clone();
        stale.version -= 1;
        assert!(
            fx.store
                .transition_task(&fx.reopen(&stale, T2))
                .await
                .unwrap()
                .is_none()
        );

        let back = fx
            .store
            .transition_task(&fx.reopen(&delivering, T2))
            .await
            .unwrap()
            .expect("the reopen applies")
            .task;
        assert_eq!(back.status, TaskStatus::Claimed);
        assert_eq!(back.owner_session_id, Some(fx.owner.session.id));
        assert_eq!(back.owner_agent_id, Some(fx.owner.agent.id));
        assert_eq!(back.delivery_stage, Some(DeliveryStage::InPr));
        assert_eq!(
            back.lease_expires_at,
            Some(T2 + time::Duration::minutes(15))
        );
        assert!(back.done_at.is_none());
        assert_eq!(
            fx.subjects(task.id).await,
            ["Auto-completed", "Back to claimed"]
        );
        let kinds: Vec<TaskEventKind> = fx
            .store
            .task_events(task.id)
            .await
            .unwrap()
            .iter()
            .map(|e| e.kind)
            .collect();
        // Append-only: the completion stays in the history, the reopen follows it.
        assert_eq!(
            &kinds[kinds.len() - 2..],
            [TaskEventKind::Done, TaskEventKind::Reopened]
        );

        // The same read again: no longer delivering, nothing written.
        assert!(
            fx.store
                .transition_task(&fx.reopen(&delivering, T2))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(fx.subjects(task.id).await.len(), 2);
    }
);
