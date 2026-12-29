//! The two store writes the GitHub poller's auto-complete makes (`delivery.auto_complete_on_clean_pr`):
//! the system completion of a claimed task (`complete_task`, guarded by owner session and
//! version) and the reopen of a delivering one (`transition_task` delivering → claimed).
//! Also the released sweep (`DeliveryService::complete_released`): a live task whose
//! delivery finished anyway is completed.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, Address, DeliveryStage, Importance, Message, MessageId, MessageKind, PrLinkedBy,
    PrState, ProjectDelivery, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{
    CompleteRequest, LeaseUpdate, LinkPrRequest, NewTaskPr, PrSnapshot, StageMove, Store,
    TransitionRequest,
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
                    project_id: None,
                },
                actor: Actor::Agent(self.owner.agent.id, self.owner.session.id),
                token: Some(self.owner.session.token_id),
                now: T0,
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
                end_live_run: false,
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
                lease_epoch: None,
                version: Some(task.version),
                sanctioned: None,
                plan_only: None,
            },
            link: None,
            push_head: None,
            child_specs: None,
            released_only: false,
        }
    }

    /// The poller's reopen of `task` as it was read.
    fn reopen(&self, task: &Task, at: time::OffsetDateTime) -> TransitionRequest {
        TransitionRequest {
            end_live_run: false,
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
            lease_epoch: None,
            version: Some(task.version),
            sanctioned: None,
            plan_only: None,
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

store_matrix!(system_completion_is_guarded_and_once, |store: Arc<
    dyn Store,
>| async move {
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
});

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

const LIVE: [TaskStatus; 4] = [
    TaskStatus::Open,
    TaskStatus::Claimed,
    TaskStatus::Blocked,
    TaskStatus::Review,
];

impl Fx {
    fn delivery(&self) -> DeliveryService {
        DeliveryService::new(self.store.clone(), Arc::new(TestClock::new(T2)))
    }

    async fn set_stages(&self, stages: Vec<DeliveryStage>) {
        let project = self.owner.project.clone().unwrap();
        let mut d = ProjectDelivery::defaults(&project, T0);
        d.stages = stages;
        self.store
            .set_project_delivery(&d, None, None)
            .await
            .unwrap();
    }

    /// A task claimed by the owner (a child of `parent`, if given).
    async fn claimed(&self, parent: Option<TaskId>, requires_plan: bool) -> Task {
        let task = self.created(parent, requires_plan).await;
        self.svc.claim(&self.owner, task.id).await.unwrap();
        self.force(task.id, TaskStatus::Claimed).await
    }

    /// An open task (a child of `parent`, if given).
    async fn created(&self, parent: Option<TaskId>, requires_plan: bool) -> Task {
        let project = self.owner.project.clone().unwrap();
        self.svc
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: project.id,
                    parent_id: parent,
                    title: "ship".into(),
                    requires_plan: Some(requires_plan),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    /// Links PR `number` to `task`, in `state`, and moves its own stage to `stage`, the
    /// state a skipped status change leaves behind.
    async fn pr_at(&self, task: TaskId, number: i64, state: PrState, stage: DeliveryStage) {
        let url = format!("https://github.com/reyemtech/axle/pull/{number}");
        self.store
            .link_pr(&LinkPrRequest {
                task,
                pr: NewTaskPr {
                    repo: "reyemtech/axle".into(),
                    number: Some(number),
                    url,
                    linked_by: PrLinkedBy::Agent,
                    project_id: None,
                },
                actor: Actor::Human,
                token: None,
                now: T0,
            })
            .await
            .unwrap();
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "reyemtech/axle".into(),
                    number,
                    state,
                    title: "t".into(),
                    head_ref: format!("feat/{number}"),
                    head_sha: format!("sha{number}"),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: (state == PrState::Merged).then_some(T0),
                    merge_commit_sha: None,
                    mergeable: None,
                    opened_at: None,
                },
                T0,
            )
            .await
            .unwrap();
        if stage > DeliveryStage::InPr {
            self.store
                .advance_stage(&StageMove {
                    task,
                    to: stage,
                    implied: Vec::new(),
                    signal_id: None,
                    detail: None,
                    actor: Actor::Human,
                    token: None,
                    now: T0,
                    unblock: None,
                })
                .await
                .unwrap()
                .expect("the stage moves");
        }
    }

    /// Moves `id` from any live status to `to` (no owner or version guard).
    async fn force(&self, id: TaskId, to: TaskStatus) -> Task {
        let t = self
            .store
            .transition_task(&TransitionRequest {
                end_live_run: false,
                task: id,
                from: LIVE.into_iter().chain([TaskStatus::Planning]).collect(),
                to: Some(to),
                owner: None,
                lease: LeaseUpdate::Keep,
                clear_owner: to == TaskStatus::Open,
                now: T0,
                token: None,
                event: TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: id,
                    at: T0,
                    actor: Actor::Human,
                    kind: TaskEventKind::Edited,
                    note: None,
                    payload: None,
                },
                plan_from: None,
                plan_to: None,
                message: None,
                latest_plan: None,
                archive_plans: false,
                block: None,
                unblock: None,
                lease_epoch: None,
                version: None,
                sanctioned: None,
                plan_only: None,
            })
            .await
            .unwrap();
        match t {
            Some(t) => t.task,
            None => self.get(id).await,
        }
    }

    async fn done_events(&self, id: TaskId) -> Vec<TaskEvent> {
        self.store
            .task_events(id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::Done)
            .collect()
    }

    async fn released_fx(store: Arc<dyn Store>) -> Self {
        let fx = Fx::new(store).await;
        fx.set_stages(vec![
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Released,
        ])
        .await;
        fx
    }

    /// The `released_only` write the sweep makes of `task` as it was read.
    fn released_req(&self, task: &Task) -> CompleteRequest {
        let mut req = self.auto_complete(task, T2);
        req.transition.from = LIVE.to_vec();
        req.released_only = true;
        req
    }
}

store_matrix!(
    released_completes_review_task,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::released_fx(store).await;
        let task = fx.claimed(None, false).await;
        fx.pr_at(task.id, 12, PrState::Merged, DeliveryStage::Released)
            .await;
        fx.force(task.id, TaskStatus::Review).await;

        assert_eq!(fx.delivery().complete_released().await.unwrap(), 1);
        let t = fx.get(task.id).await;
        assert_eq!(t.status, TaskStatus::Done);
        let done = fx.done_events(task.id).await;
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].actor, Actor::Human);
        let payload = done[0].payload.as_ref().unwrap();
        assert_eq!(payload["auto"], "released");
        assert_eq!(payload["stage"], "released");
        assert_eq!(fx.subjects(task.id).await, ["Auto-completed: released"]);

        // The next pass finds nothing.
        assert_eq!(fx.delivery().complete_released().await.unwrap(), 0);
        assert_eq!(fx.done_events(task.id).await.len(), 1);
    }
);

store_matrix!(released_completes_any_live_status, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::released_fx(store).await;
    let mut ids = Vec::new();
    for (n, status) in [
        (12, TaskStatus::Open),
        (13, TaskStatus::Claimed),
        (14, TaskStatus::Blocked),
    ] {
        let task = fx.claimed(None, false).await;
        fx.pr_at(task.id, n, PrState::Merged, DeliveryStage::Released)
            .await;
        assert_eq!(fx.force(task.id, status).await.status, status);
        ids.push(task.id);
    }
    assert_eq!(fx.delivery().complete_released().await.unwrap(), 3);
    for id in ids {
        assert_eq!(fx.get(id).await.status, TaskStatus::Done);
    }
});

store_matrix!(released_parent_waits_for_children, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::released_fx(store).await;
    // The child first: a subtask added to a running task gets a new parent above it.
    let parent = fx.created(None, false).await;
    let child = fx.claimed(Some(parent.id), false).await;
    fx.svc.claim(&fx.owner, parent.id).await.unwrap();
    fx.pr_at(parent.id, 12, PrState::Merged, DeliveryStage::Released)
        .await;
    let before = fx.get(parent.id).await;
    assert_eq!(before.status, TaskStatus::Claimed);

    assert_eq!(fx.delivery().complete_released().await.unwrap(), 0);
    let after = fx.get(parent.id).await;
    assert_eq!(after.status, TaskStatus::Claimed);
    assert_eq!(after.version, before.version);

    let done = fx.force(child.id, TaskStatus::Done).await;
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(fx.delivery().complete_released().await.unwrap(), 1);
    assert_eq!(fx.get(parent.id).await.status, TaskStatus::Done);
});

store_matrix!(released_skips_open_pr, |store: Arc<dyn Store>| async move {
    let fx = Fx::released_fx(store).await;
    let task = fx.claimed(None, false).await;
    // #13 first: a task whose PR merged takes no new link.
    fx.pr_at(task.id, 13, PrState::Open, DeliveryStage::InPr)
        .await;
    fx.pr_at(task.id, 12, PrState::Merged, DeliveryStage::Released)
        .await;
    assert_eq!(fx.store.task_prs(&[task.id]).await.unwrap().len(), 2);
    let before = fx.force(task.id, TaskStatus::Review).await;

    assert_eq!(fx.delivery().complete_released().await.unwrap(), 0);
    // The store re-checks under the lock: a write for this task applies nothing.
    assert!(
        fx.store
            .complete_task(&fx.released_req(&before))
            .await
            .unwrap()
            .is_none()
    );
    let after = fx.get(task.id).await;
    assert_eq!(after.status, TaskStatus::Review);
    assert_eq!(after.version, before.version);
    assert!(fx.subjects(task.id).await.is_empty());
});

store_matrix!(
    released_skips_unapproved_plan_and_cancelled,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::released_fx(store).await;
        let planned = fx.claimed(None, true).await;
        assert!(planned.requires_plan);
        fx.pr_at(planned.id, 12, PrState::Merged, DeliveryStage::Released)
            .await;
        let planned = fx.force(planned.id, TaskStatus::Review).await;
        let cancelled = fx.claimed(None, false).await;
        fx.pr_at(cancelled.id, 13, PrState::Merged, DeliveryStage::Released)
            .await;
        let cancelled = fx.svc.cancel(Caller::Human, cancelled.id).await.unwrap();

        assert_eq!(fx.delivery().complete_released().await.unwrap(), 0);
        for before in [planned, cancelled] {
            let after = fx.get(before.id).await;
            assert_eq!(after.status, before.status);
            assert_eq!(after.version, before.version);
            assert!(fx.done_events(before.id).await.is_empty());
        }
    }
);

store_matrix!(
    released_uses_last_enabled_stage,
    |store: Arc<dyn Store>| async move {
        // Merged is the last stage: a review task at Merged is finished.
        let fx = Fx::new(store).await;
        let merged = fx.claimed(None, false).await;
        fx.pr_at(merged.id, 12, PrState::Merged, DeliveryStage::Merged)
            .await;
        fx.force(merged.id, TaskStatus::Review).await;
        assert_eq!(fx.delivery().complete_released().await.unwrap(), 1);
        assert_eq!(fx.get(merged.id).await.status, TaskStatus::Done);
        let done = fx.done_events(merged.id).await;
        assert_eq!(done[0].payload.as_ref().unwrap()["stage"], "merged");

        // Released enabled: Merged is not enough.
        fx.set_stages(vec![
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Released,
        ])
        .await;
        let waiting = fx.claimed(None, false).await;
        fx.pr_at(waiting.id, 13, PrState::Merged, DeliveryStage::Merged)
            .await;
        let before = fx.force(waiting.id, TaskStatus::Review).await;
        assert_eq!(before.delivery_stage, Some(DeliveryStage::Merged));
        // Skipped before any write: no completion is even attempted.
        let counted = common::pausing_store::PausingStore::new(fx.store.clone());
        let sweep = DeliveryService::new(counted.clone(), Arc::new(TestClock::new(T2)));
        assert_eq!(sweep.complete_released().await.unwrap(), 0);
        assert_eq!(counted.calls("complete_task"), 0);
        assert_eq!(counted.calls("released_stranded"), 1);
        let after = fx.get(waiting.id).await;
        assert_eq!(after.status, TaskStatus::Review);
        assert_eq!(after.version, before.version);
    }
);

store_matrix!(
    released_races_manual_complete,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::released_fx(store).await;
        let task = fx.claimed(None, false).await;
        fx.pr_at(task.id, 12, PrState::Merged, DeliveryStage::Released)
            .await;
        // The sweep read the task as a candidate ...
        let read = fx.store.released_stranded().await.unwrap();
        assert_eq!(
            read.iter().map(|(t, _)| t.id).collect::<Vec<_>>(),
            [task.id]
        );
        // ... then its owner completed it.
        fx.store
            .complete_task(&fx.auto_complete(&read[0].0, T1))
            .await
            .unwrap()
            .expect("the owner's completion applies");
        assert_eq!(fx.get(task.id).await.status, TaskStatus::Done);

        // The sweep's write from its stale read misses.
        assert!(
            fx.store
                .complete_task(&fx.released_req(&read[0].0))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(fx.delivery().complete_released().await.unwrap(), 0);
        assert_eq!(fx.done_events(task.id).await.len(), 1);
    }
);

store_matrix!(released_completes_at_in_pr_when_final, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store).await;
    fx.set_stages(vec![DeliveryStage::InPr]).await;
    let task = fx.claimed(None, false).await;
    fx.pr_at(task.id, 12, PrState::Closed, DeliveryStage::InPr)
        .await;
    fx.force(task.id, TaskStatus::Review).await;

    assert_eq!(fx.delivery().complete_released().await.unwrap(), 1);
    assert_eq!(fx.get(task.id).await.status, TaskStatus::Done);
    let done = fx.done_events(task.id).await;
    assert_eq!(done[0].payload.as_ref().unwrap()["stage"], "in_pr");
});

store_matrix!(
    released_completes_prless_parent_of_shorter_project,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::released_fx(store).await;
        // The child's project stops at Merged.
        let other = IdentityService::resolve(
            &*fx.store,
            &TestClock::new(T0),
            IdentityInput {
                project_key: Some("github.com/reyemtech/other".into()),
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*fx.store).await,
                folder: None,
            },
        )
        .await
        .unwrap()
        .project
        .unwrap();
        let mut d = ProjectDelivery::defaults(&other, T0);
        d.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
        fx.store.set_project_delivery(&d, None, None).await.unwrap();

        // A parent spanning the child's project.
        let parent = fx
            .svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: fx.owner.project.clone().unwrap().id,
                    extra_projects: vec![other.id],
                    title: "parent".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let child = fx
            .svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: other.id,
                    parent_id: Some(parent.id),
                    title: "child".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        fx.force(child.id, TaskStatus::Claimed).await;
        fx.pr_at(child.id, 12, PrState::Merged, DeliveryStage::Merged)
            .await;
        let child = fx.force(child.id, TaskStatus::Done).await;
        assert_eq!(child.delivery_stage, Some(DeliveryStage::Merged));
        // The parent shows its child's stage, Merged, below its own project's Released.
        fx.store
            .advance_stage(&StageMove {
                task: parent.id,
                to: DeliveryStage::Merged,
                implied: Vec::new(),
                signal_id: None,
                detail: None,
                actor: Actor::Human,
                token: None,
                now: T0,
                unblock: None,
            })
            .await
            .unwrap()
            .expect("the stage moves");
        let parent = fx.force(parent.id, TaskStatus::Review).await;
        assert_eq!(parent.delivery_stage, Some(DeliveryStage::Merged));

        assert_eq!(fx.delivery().complete_released().await.unwrap(), 1);
        assert_eq!(fx.get(parent.id).await.status, TaskStatus::Done);
    }
);

store_matrix!(
    expected_prs_rejects_nonpositive_totals,
    |store| async move {
        let f = Fx::new(store).await;
        for count in [-1, 0] {
            let task = NewTask {
                project_id: f.owner.project.as_ref().unwrap().id,
                title: "three PRs".into(),
                expected_prs: Some(count),
                ..NewTask::default()
            };
            assert!(f.svc.create(Caller::Agent(&f.owner), task).await.is_err());
        }

        let task = f.claimed(None, false).await;
        f.pr_at(task.id, 12, PrState::Merged, DeliveryStage::InPr)
            .await;
        let retroactive = f
            .svc
            .edit_with_options(&f.owner, task.id, None, None, None, false, Some(Some(3)))
            .await;
        assert!(
            retroactive.is_err(),
            "cannot declare a PR count after a PR merged"
        );
    }
);

store_matrix!(
    expected_prs_sweep_counts_distinct_landings,
    |store| async move {
        let f = Fx::new(store).await;
        f.set_stages(vec![DeliveryStage::InPr]).await;
        let task = f.claimed(None, false).await;
        f.svc
            .edit_with_options(&f.owner, task.id, None, None, None, false, Some(Some(3)))
            .await
            .unwrap();
        for (number, state) in [
            (12, PrState::Merged),
            (12, PrState::Merged),
            (13, PrState::Closed),
            (14, PrState::Merged),
        ] {
            f.pr_at(task.id, number, state, DeliveryStage::InPr).await;
            assert_eq!(f.delivery().complete_released().await.unwrap(), 0);
            assert_eq!(f.get(task.id).await.status, TaskStatus::Claimed);
        }
        f.pr_at(task.id, 15, PrState::Merged, DeliveryStage::InPr)
            .await;
        assert_eq!(f.delivery().complete_released().await.unwrap(), 1);
        assert_eq!(f.get(task.id).await.status, TaskStatus::Done);
        assert_eq!(f.delivery().complete_released().await.unwrap(), 0);
    }
);

store_matrix!(
    expected_prs_rechecks_stale_writes_and_owner_can_complete,
    |store| async move {
        let f = Fx::new(store).await;
        let t = f.claimed_with_pr().await;
        let stale = f.auto_complete(&t, T1);
        let edited = f
            .svc
            .edit_with_options(&f.owner, t.id, None, None, None, false, Some(Some(3)))
            .await
            .unwrap();
        assert!(f.store.complete_task(&stale).await.unwrap().is_none());
        assert!(
            f.store
                .complete_task(&f.auto_complete(&edited, T1))
                .await
                .unwrap()
                .is_none()
        );
        let events = f.store.task_events(t.id).await.unwrap();
        let edit = events
            .iter()
            .find(|e| e.kind == TaskEventKind::Edited)
            .unwrap();
        assert_eq!(edit.payload.as_ref().unwrap()["expected_prs"], 3);
        f.svc
            .complete(
                &f.owner,
                t.id,
                axle::service::tasks::Completion {
                    summary: "Owner finished early".into(),
                    changed_files: vec![],
                    tests: vec![],
                    links: vec![],
                },
            )
            .await
            .unwrap();
        let task = f.get(t.id).await;
        assert_eq!(task.status, TaskStatus::Delivering);
        assert_eq!(task.expected_prs, None);
    }
);

store_matrix!(
    expected_prs_minimum_allows_clean_completion_with_an_extra_open_pr,
    |store| async move {
        let f = Fx::new(store).await;
        let task = f.claimed(None, false).await;
        f.svc
            .edit_with_options(&f.owner, task.id, None, None, None, false, Some(Some(1)))
            .await
            .unwrap();
        f.pr_at(task.id, 12, PrState::Merged, DeliveryStage::InPr)
            .await;
        f.pr_at(task.id, 13, PrState::Open, DeliveryStage::InPr)
            .await;
        // The release sweep still refuses an open stack. An approved clean-PR
        // completion can start delivery once the declared minimum has landed.
        assert_eq!(f.delivery().complete_released().await.unwrap(), 0);
        let current = f.get(task.id).await;
        let done = f
            .store
            .complete_task(&f.auto_complete(&current, T1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.transitioned.task.status, TaskStatus::Delivering);
    }
);
