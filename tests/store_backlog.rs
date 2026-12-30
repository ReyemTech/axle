//! The task backlog (docs/superpowers/specs/2026-12-19-backlog-and-docs-design.md, Part 1),
//! on both backends: no hand-out path ever sees a backlog task, plan approval returns a
//! plan-only task to the backlog, only Start moves one toward execution, and a started epic
//! is an unsanctioned container at every level.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{PlanState, ProjectId, SessionId, Task, TaskEventKind, TaskId, TaskStatus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{
    Caller, ClaimOutcome, Completion, FollowUp, FollowUpOutcome, NewTask, TaskError, TaskService,
};
use axle::store::{InboxFilter, LeaseUpdate, Recipient, Store, TaskFilter, TransitionRequest};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-20 9:00 UTC);
const PROJECT: &str = "github.com/acme/mcp-canada";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    svc: Arc<TaskService>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = Arc::new(TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        Self { store, clock, svc }
    }

    async fn session(&self, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.to_string()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    /// A task created by `by`, in the backlog when `backlog`.
    async fn create(
        &self,
        by: Caller<'_>,
        project: ProjectId,
        title: &str,
        parent: Option<TaskId>,
        backlog: bool,
    ) -> Task {
        self.svc
            .create(
                by,
                NewTask {
                    project_id: project,
                    parent_id: parent,
                    title: title.into(),
                    body: "phase goal".into(),
                    requires_plan: Some(false),
                    // The human's Start now never starts a backlog task.
                    start_now: true,
                    backlog,
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn task(&self, id: TaskId) -> Task {
        self.store.get_task(id).await.unwrap().unwrap()
    }

    async fn kinds(&self, id: TaskId) -> Vec<TaskEventKind> {
        self.store
            .task_events(id)
            .await
            .unwrap()
            .iter()
            .map(|e| e.kind)
            .collect()
    }

    async fn queued(&self) -> Vec<TaskId> {
        self.store
            .list_queued(self.clock.now())
            .await
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect()
    }

    async fn claim(&self, by: &Resolved, id: TaskId) -> Task {
        match self.svc.claim(by, id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected Claimed, got {other:?}"),
        }
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

store_matrix!(no_hand_out_path_sees_a_backlog_task, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let agent = env.session("mac").await;
    let p = project_of(&agent);
    let by_human = env.create(Caller::Human, p, "phase 2", None, true).await;
    let by_agent = env
        .create(Caller::Agent(&agent), p, "phase 3", None, true)
        .await;
    for t in [&by_human, &by_agent] {
        assert_eq!(t.status, TaskStatus::Backlog);
        assert!(!t.sanctioned, "Start now does not start a backlog task");
        assert_eq!(t.owner_session_id, None);
    }

    // Claim by id, by `next`, the offered list, the wake queue, autonomy.
    assert_eq!(
        env.svc.claim(&agent, by_human.id).await.unwrap(),
        ClaimOutcome::InBacklog
    );
    assert_eq!(env.svc.claim_next(&agent, p).await.unwrap(), None);
    let offered = env.svc.claimable(&agent, p, 50).await.unwrap();
    assert!(offered.tasks.is_empty() && offered.total == 0);
    assert!(env.queued().await.is_empty());
    assert!(
        env.store
            .autonomy_open_tasks(p, env.clock.now(), 50)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !env.kinds(by_human.id)
            .await
            .iter()
            .any(|k| matches!(k, TaskEventKind::Routed | TaskEventKind::Claimed)),
    );

    // An agent's default list leaves the backlog out; asking for it lists it.
    let listed = env
        .svc
        .list(TaskFilter {
            project: Some(p),
            hide_backlog: true,
            ..TaskFilter::default()
        })
        .await
        .unwrap();
    assert!(listed.is_empty(), "{listed:?}");
    let parked = env
        .svc
        .list(TaskFilter {
            project: Some(p),
            status: Some(TaskStatus::Backlog),
            ..TaskFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(parked.len(), 2);
    assert_eq!(
        env.store
            .count_tasks(&TaskFilter {
                status: Some(TaskStatus::Backlog),
                ..TaskFilter::default()
            })
            .await
            .unwrap(),
        2
    );

    // Its last blocker finishing announces nothing: the gate is read again at Start.
    let blocker = env.create(Caller::Human, p, "blocker", None, false).await;
    let gated = env
        .svc
        .create(
            Caller::Human,
            NewTask {
                project_id: p,
                title: "after the blocker".into(),
                blocked_by: vec![blocker.id],
                backlog: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    env.claim(&agent, blocker.id).await;
    env.svc
        .complete(
            &agent,
            blocker.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    let after = env.task(gated.id).await;
    assert_eq!(after.status, TaskStatus::Backlog);
    assert!(
        !env.kinds(gated.id)
            .await
            .contains(&TaskEventKind::Unblocked)
    );
    assert_eq!(
        env.svc.claim(&agent, gated.id).await.unwrap(),
        ClaimOutcome::InBacklog
    );
});

store_matrix!(
    plan_approval_returns_a_plan_only_task_to_the_backlog,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let planner = env.session("mac").await;
        let builder = env.session("linux").await;
        let p = project_of(&planner);
        let t = env.create(Caller::Human, p, "phase 4", None, true).await;

        let open = env.svc.plan_this(t.id).await.unwrap();
        assert_eq!(open.status, TaskStatus::Open);
        assert!(open.plan_only && open.sanctioned);
        assert!(
            env.kinds(t.id)
                .await
                .contains(&TaskEventKind::PlanRequested)
        );
        assert_eq!(env.queued().await, vec![t.id], "the wake queue places it");

        // The claim plans it, even without the plan gate: plan_only is read first.
        let planning = env.claim(&planner, t.id).await;
        assert_eq!(planning.status, TaskStatus::Planning);
        assert_eq!(planning.plan_state, PlanState::Drafting);

        // The store never lets a plan-only task become claimed, whatever a transition asks.
        let sneaky = TransitionRequest {
            end_live_run: false,
            task: t.id,
            from: vec![TaskStatus::Planning],
            to: Some(TaskStatus::Claimed),
            owner: None,
            lease: LeaseUpdate::Keep,
            clear_owner: false,
            now: env.clock.now(),
            token: None,
            event: axle::domain::TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: t.id,
                at: env.clock.now(),
                actor: axle::domain::Actor::Human,
                kind: TaskEventKind::Claimed,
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
        };
        assert!(env.store.transition_task(&sneaky).await.unwrap().is_none());

        let (_, plan) = env
            .svc
            .propose_plan(&planner, t.id, "1. split\n2. build".into(), None)
            .await
            .unwrap();
        let back = env.svc.approve_plan(t.id, plan.id).await.unwrap();
        assert_eq!(back.status, TaskStatus::Backlog, "never open or claimed");
        assert_eq!(back.plan_state, PlanState::Approved);
        assert!(!back.plan_only && !back.sanctioned);
        assert_eq!(back.owner_session_id, None);
        assert_eq!(back.owner_agent_id, None);
        assert_eq!(back.lease_expires_at, None);
        let events = env.store.task_events(t.id).await.unwrap();
        let last = events.last().unwrap();
        assert_eq!(last.kind, TaskEventKind::Backlogged);
        assert_eq!(
            last.payload.as_ref().unwrap()["reason"],
            serde_json::json!("plan_approved")
        );
        // The planner is told to stop; the plan stays with the task.
        let inbox = env
            .store
            .inbox(
                Recipient::Agent {
                    agent: planner.agent.id,
                    session: planner.session.id,
                },
                &InboxFilter::default(),
                env.clock.now(),
            )
            .await
            .unwrap();
        assert!(inbox.iter().any(|i| {
            i.message
                .body
                .contains("back in the backlog and no longer yours")
        }),);
        assert_eq!(
            env.svc.claim(&builder, t.id).await.unwrap(),
            ClaimOutcome::InBacklog,
            "only Start moves it toward execution"
        );

        // Plan this is refused once the plan is approved: Start builds it.
        assert!(matches!(
            env.svc.plan_this(t.id).await,
            Err(TaskError::BacklogAction(_))
        ));
        let started = env.svc.start(t.id).await.unwrap();
        assert_eq!(started.len(), 1);
        assert!(started[0].sanctioned && started[0].status == TaskStatus::Open);
        // With an approved plan the claim goes straight to work.
        let built = env.claim(&builder, t.id).await;
        assert_eq!(built.status, TaskStatus::Claimed);
        assert_eq!(built.plan_state, PlanState::Approved);
    }
);

store_matrix!(
    a_plan_only_round_ends_with_release_or_move_to_backlog,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let planner = env.session("mac").await;
        let p = project_of(&planner);
        let t = env.create(Caller::Human, p, "phase 5", None, true).await;
        env.svc.plan_this(t.id).await.unwrap();
        env.claim(&planner, t.id).await;

        // Released, it is open and still plan-only: the next claim plans again.
        let released = env.svc.release(&planner, t.id, None).await.unwrap();
        assert_eq!(released.status, TaskStatus::Open);
        assert!(released.plan_only);
        let again = env.claim(&planner, t.id).await;
        assert_eq!(again.status, TaskStatus::Planning);

        // Move to backlog ends the planning claim and tells the planner.
        let parked = env.svc.move_to_backlog(t.id).await.unwrap();
        assert_eq!(parked.status, TaskStatus::Backlog);
        assert!(!parked.plan_only && !parked.sanctioned);
        assert_eq!(parked.owner_session_id, None);
        assert_eq!(parked.plan_state, PlanState::None);
        let inbox = env
            .store
            .inbox(
                Recipient::Agent {
                    agent: planner.agent.id,
                    session: planner.session.id,
                },
                &InboxFilter::default(),
                env.clock.now(),
            )
            .await
            .unwrap();
        assert!(
            inbox
                .iter()
                .any(|i| i.message.body.contains("stop planning it"))
        );

        // Move to backlog takes an open task nobody holds, not held work.
        let plain = env.create(Caller::Human, p, "plain", None, false).await;
        env.claim(&planner, plain.id).await;
        assert!(matches!(
            env.svc.move_to_backlog(plain.id).await,
            Err(TaskError::BacklogAction(_))
        ));
        env.svc.release(&planner, plain.id, None).await.unwrap();
        assert_eq!(
            env.svc.move_to_backlog(plain.id).await.unwrap().status,
            TaskStatus::Backlog
        );
    }
);

store_matrix!(
    start_on_a_three_level_epic_sanctions_only_leaves,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let p = project_of(&agent);
        let root = env
            .create(Caller::Agent(&agent), p, "milestone", None, true)
            .await;
        // Children of a backlog parent are parked whether or not they ask.
        let phase = env
            .create(Caller::Agent(&agent), p, "phase", Some(root.id), false)
            .await;
        assert_eq!(phase.status, TaskStatus::Backlog);
        let leaf_a = env
            .create(Caller::Agent(&agent), p, "plan 1", Some(phase.id), false)
            .await;
        let leaf_b = env
            .create(Caller::Agent(&agent), p, "plan 2", Some(phase.id), true)
            .await;
        let leaf_c = env
            .create(Caller::Agent(&agent), p, "loose step", Some(root.id), true)
            .await;
        assert_eq!(leaf_a.status, TaskStatus::Backlog);

        let moved = env.svc.start(root.id).await.unwrap();
        assert_eq!(moved.len(), 5);
        assert_eq!(
            moved[0].id, root.id,
            "the task Start was pressed on comes first"
        );
        for id in [root.id, phase.id] {
            let t = env.task(id).await;
            assert_eq!(t.status, TaskStatus::Open);
            assert!(
                !t.sanctioned,
                "a started epic is a container at every level"
            );
        }
        for id in [leaf_a.id, leaf_b.id, leaf_c.id] {
            let t = env.task(id).await;
            assert_eq!(t.status, TaskStatus::Open);
            assert!(t.sanctioned, "a leaf is sanctioned");
        }
        let mut queued = env.queued().await;
        queued.sort();
        let mut leaves = vec![leaf_a.id, leaf_b.id, leaf_c.id];
        leaves.sort();
        assert_eq!(queued, leaves, "the wake queue never takes an epic");
        // Autonomy skips a parent with unfinished children, and the leaves are the queue's.
        assert!(
            env.store
                .autonomy_open_tasks(p, env.clock.now(), 50)
                .await
                .unwrap()
                .is_empty()
        );
        let events = env.store.task_events(phase.id).await.unwrap();
        let started = events
            .iter()
            .find(|e| e.kind == TaskEventKind::Started)
            .unwrap();
        let payload = started.payload.as_ref().unwrap();
        assert_eq!(payload["epic"], serde_json::json!(root.id.to_string()));
        assert_eq!(payload["container"], serde_json::json!(true));

        // Nothing left in the backlog: a second Start is refused.
        assert!(matches!(
            env.svc.start(root.id).await,
            Err(TaskError::BacklogAction(_))
        ));
    }
);

store_matrix!(starting_a_child_alone_lifts_its_ancestors, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let agent = env.session("mac").await;
    let p = project_of(&agent);
    let epic = env.create(Caller::Human, p, "phase 6", None, true).await;
    let first = env
        .create(Caller::Human, p, "step 1", Some(epic.id), true)
        .await;
    let second = env
        .create(Caller::Human, p, "step 2", Some(epic.id), true)
        .await;

    let moved = env.svc.start(first.id).await.unwrap();
    assert_eq!(moved.len(), 2);
    let e = env.task(epic.id).await;
    assert_eq!(e.status, TaskStatus::Open);
    assert!(!e.sanctioned, "the ancestor is a container");
    let f = env.task(first.id).await;
    assert!(f.sanctioned && f.status == TaskStatus::Open);
    assert_eq!(env.task(second.id).await.status, TaskStatus::Backlog);
    assert_eq!(env.queued().await, vec![first.id]);

    // Start on the started epic starts what is still parked under it.
    let rest = env.svc.start(epic.id).await.unwrap();
    assert_eq!(
        rest.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![second.id]
    );
});

store_matrix!(nothing_started_sits_under_a_backlog_task, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let agent = env.session("mac").await;
    let p = project_of(&agent);
    let parked = env
        .create(Caller::Agent(&agent), p, "parked", None, true)
        .await;
    let started = env
        .create(Caller::Agent(&agent), p, "started", None, false)
        .await;
    assert!(matches!(
        env.svc
            .move_under(Caller::Agent(&agent), started.id, parked.id)
            .await,
        Err(TaskError::ParentInBacklog)
    ));
    // A backlog task moves under a backlog parent freely.
    let other = env
        .create(Caller::Agent(&agent), p, "other", None, true)
        .await;
    let moved = env
        .svc
        .move_under(Caller::Agent(&agent), other.id, parked.id)
        .await
        .unwrap();
    assert_eq!(moved.parent_id, Some(parked.id));

    // Move to backlog is refused for a task with a started subtask.
    let parent = env.create(Caller::Human, p, "parent", None, false).await;
    env.create(Caller::Human, p, "child", Some(parent.id), false)
        .await;
    assert!(matches!(
        env.svc.move_to_backlog(parent.id).await,
        Err(TaskError::BacklogAction(_))
    ));
});

store_matrix!(followups_are_filed_in_the_backlog, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let agent = env.session("mac").await;
    let p = project_of(&agent);
    let parked = env
        .create(Caller::Agent(&agent), p, "Add audit log", None, true)
        .await;
    let work = env
        .create(Caller::Agent(&agent), p, "Ship login", None, false)
        .await;
    env.claim(&agent, work.id).await;
    let (_, filed) = env
        .svc
        .complete_with_followups(
            &agent,
            work.id,
            Completion {
                summary: "shipped".into(),
                ..Completion::default()
            },
            vec![
                FollowUp {
                    title: "add audit log".into(),
                    body: String::new(),
                },
                FollowUp {
                    title: "Rate-limit signup".into(),
                    body: String::new(),
                },
            ],
        )
        .await
        .unwrap();
    // A backlog task with the same title counts as live: it is linked, not duplicated.
    assert_eq!(filed[0].1, FollowUpOutcome::Linked(parked.id));
    let FollowUpOutcome::Created(id) = filed[1].1.clone() else {
        panic!("expected Created, got {:?}", filed[1].1);
    };
    let new = env.task(id).await;
    assert_eq!(new.status, TaskStatus::Backlog);
    assert!(!new.sanctioned);
    assert!(env.queued().await.is_empty());
});

store_matrix!(
    backlog_tasks_rank_and_link_docs,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let p = project_of(&agent);
        let a = env.create(Caller::Human, p, "a", None, true).await;
        env.clock.advance(Duration::seconds(1));
        let b = env.create(Caller::Human, p, "b", None, true).await;
        env.clock.advance(Duration::seconds(1));
        let c = env.create(Caller::Human, p, "c", None, true).await;
        // Move c to the top: it is ranked ahead of the unranked, oldest first.
        axle::service::rank::move_in_backlog(&*env.store, c.id, None, Some(a.id), None)
            .await
            .unwrap();
        let mut order = env
            .svc
            .list(TaskFilter {
                project: Some(p),
                status: Some(TaskStatus::Backlog),
                ..TaskFilter::default()
            })
            .await
            .unwrap();
        axle::service::rank::backlog_order(&mut order);
        assert_eq!(
            order.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![c.id, a.id, b.id]
        );
        axle::service::rank::clear(&*env.store, c.id).await.unwrap();
        assert_eq!(env.task(c.id).await.rank, None);

        // Doc names: normalised, deduplicated, one word each, at most 8.
        let linked = env
            .svc
            .create(
                Caller::Agent(&agent),
                NewTask {
                    project_id: p,
                    title: "phase 7".into(),
                    backlog: true,
                    docs: vec![
                        "./.planning/ROADMAP.md".into(),
                        ".planning/ROADMAP.md".into(),
                        "/.planning/phases/07/PLAN.md".into(),
                    ],
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            env.task(linked.id).await.docs,
            vec![".planning/ROADMAP.md", ".planning/phases/07/PLAN.md"]
        );
        for bad in [
            vec!["two words".to_string()],
            (0..9).map(|i| format!("d{i}.md")).collect(),
        ] {
            let err = env
                .svc
                .create(
                    Caller::Agent(&agent),
                    NewTask {
                        project_id: p,
                        title: "bad docs".into(),
                        docs: bad,
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, TaskError::InvalidField { field: "docs", .. }),
                "{err:?}"
            );
        }
        let edited = env
            .svc
            .edit_with_docs(&agent, linked.id, None, None, Some(vec!["STATE.md".into()]))
            .await
            .unwrap();
        assert_eq!(edited.docs, vec!["STATE.md"]);
        let events = env.store.task_events(linked.id).await.unwrap();
        let edit = events
            .iter()
            .rfind(|e| e.kind == TaskEventKind::Edited)
            .unwrap();
        assert_eq!(
            edit.payload.as_ref().unwrap()["previous_docs"],
            serde_json::json!([".planning/ROADMAP.md", ".planning/phases/07/PLAN.md"])
        );

        // The human (or the creating agent) can drop a backlog task.
        let dropped = env.svc.cancel(Caller::Human, b.id).await.unwrap();
        assert_eq!(dropped.status, TaskStatus::Cancelled);
    }
);

store_matrix!(
    races_cannot_put_started_work_under_a_backlog_task,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let p = project_of(&agent);
        // The store refuses an open child under a backlog parent, however the caller decided.
        let parked = env.create(Caller::Human, p, "parked", None, true).await;
        let mut child = env.create(Caller::Human, p, "template", None, false).await;
        child.id = TaskId::new();
        child.parent_id = Some(parked.id);
        let first = axle::domain::Message {
            id: axle::domain::MessageId::new(),
            project_id: Some(p),
            from: axle::domain::Actor::Human,
            to: axle::domain::Address::Task(child.id),
            subject: Some("child".into()),
            body: String::new(),
            importance: axle::domain::Importance::Normal,
            task_id: Some(child.id),
            reply_to: None,
            created_at: env.clock.now(),
            kind: axle::domain::MessageKind::Message,
            options: Vec::new(),
        };
        let event = axle::domain::TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: child.id,
            at: env.clock.now(),
            actor: axle::domain::Actor::Human,
            kind: TaskEventKind::Created,
            note: None,
            payload: None,
        };
        assert_eq!(
            env.store
                .insert_task(&child, &[], None, None, &event, &first, &[])
                .await
                .unwrap(),
            axle::store::TaskInsert::ParentBacklog
        );
        // A transition to the backlog is refused while a started child sits under the task.
        let parent = env.create(Caller::Human, p, "parent", None, false).await;
        let kid = env
            .create(Caller::Human, p, "kid", Some(parent.id), false)
            .await;
        assert_eq!(kid.status, TaskStatus::Open);
        let to_backlog = TransitionRequest {
            end_live_run: false,
            task: parent.id,
            from: vec![TaskStatus::Open],
            to: Some(TaskStatus::Backlog),
            owner: None,
            lease: LeaseUpdate::Clear,
            clear_owner: true,
            now: env.clock.now(),
            token: None,
            event: axle::domain::TaskEvent {
                task_id: parent.id,
                kind: TaskEventKind::Backlogged,
                ..event.clone()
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
            sanctioned: Some(false),
            plan_only: Some(false),
        };
        assert!(
            env.store
                .transition_task(&to_backlog)
                .await
                .unwrap()
                .is_none()
        );
        // A subtask of a task sent to be planned only is parked.
        let planned = env.create(Caller::Human, p, "to plan", None, true).await;
        env.svc.plan_this(planned.id).await.unwrap();
        let sub = env
            .create(Caller::Agent(&agent), p, "sub", Some(planned.id), false)
            .await;
        assert_eq!(sub.status, TaskStatus::Backlog);
    }
);

store_matrix!(
    nothing_starts_under_a_task_being_planned_only,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let planner = env.session("mac").await;
        let p = project_of(&planner);
        let epic = env.create(Caller::Human, p, "epic", None, true).await;
        let step = env
            .create(Caller::Human, p, "step", Some(epic.id), true)
            .await;
        env.svc.plan_this(epic.id).await.unwrap();
        // Start on a parked child is refused while the epic is planned only.
        assert!(matches!(
            env.svc.start(step.id).await,
            Err(TaskError::BacklogAction(_))
        ));
        assert_eq!(env.task(step.id).await.status, TaskStatus::Backlog);
        // Neither can a started task move under it.
        let loose = env
            .create(Caller::Agent(&planner), p, "loose", None, false)
            .await;
        assert!(matches!(
            env.svc
                .move_under(Caller::Agent(&planner), loose.id, epic.id)
                .await,
            Err(TaskError::ParentInBacklog)
        ));
        // So the approval still returns the epic to the backlog.
        env.claim(&planner, epic.id).await;
        let (_, plan) = env
            .svc
            .propose_plan(&planner, epic.id, "split".into(), None)
            .await
            .unwrap();
        let back = env.svc.approve_plan(epic.id, plan.id).await.unwrap();
        assert_eq!(back.status, TaskStatus::Backlog);
    }
);

store_matrix!(
    a_work_request_never_puts_open_work_under_a_backlog_task,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let peer = IdentityService::resolve(
            &*env.store,
            &*env.clock,
            IdentityInput {
                project_key: Some("github.com/acme/other".to_string()),
                folder: None,
                host: "peer".into(),
                harness: "codex".into(),
                session: SessionId::new(),
                token: common::token(&*env.store).await,
            },
        )
        .await
        .unwrap();
        let owner = env.session("mac").await;
        let p = project_of(&owner);
        let ask = |parent: TaskId, title: &str| axle::service::tasks::NewRequest {
            project_id: p,
            title: title.into(),
            body: "please".into(),
            eligibility: Default::default(),
            importance: Default::default(),
            parent_id: Some(parent),
            priority: Default::default(),
        };
        // Refused under the lock (the store's guard): no requested child under a backlog parent,
        // nor under one open to be planned only, so no approval can open one there.
        let parked = env.create(Caller::Human, p, "parked", None, true).await;
        let planned = env.create(Caller::Human, p, "planned", None, true).await;
        env.svc.plan_this(planned.id).await.unwrap();
        for parent in [parked.id, planned.id] {
            assert!(matches!(
                env.svc.request(&peer, ask(parent, "a piece")).await,
                Err(TaskError::ParentInBacklog)
            ));
            let kids = env
                .svc
                .list(TaskFilter {
                    parent: Some(parent),
                    ..TaskFilter::default()
                })
                .await
                .unwrap();
            assert!(kids.is_empty(), "{kids:?}");
        }
        // A request under an open parent pins it: the parent cannot go to the backlog while the
        // request waits, so its approval always opens the child under started work.
        let open = env
            .create(Caller::Human, p, "open parent", None, false)
            .await;
        let asked = env
            .svc
            .request(&peer, ask(open.id, "piece"))
            .await
            .unwrap()
            .task;
        assert_eq!(asked.status, TaskStatus::Requested);
        assert!(matches!(
            env.svc.move_to_backlog(open.id).await,
            Err(TaskError::BacklogAction(_))
        ));
        let (approved, _) = env
            .svc
            .approve_request(asked.id, asked.version)
            .await
            .unwrap();
        assert_eq!(approved.status, TaskStatus::Open);
        assert_eq!(env.task(open.id).await.status, TaskStatus::Open);
    }
);

store_matrix!(
    start_skips_what_is_parked_under_a_task_being_planned,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let p = project_of(&agent);
        let epic = env.create(Caller::Human, p, "epic", None, true).await;
        let phase = env
            .create(Caller::Human, p, "phase", Some(epic.id), true)
            .await;
        let under = env
            .create(Caller::Human, p, "under the phase", Some(phase.id), true)
            .await;
        let beside = env
            .create(Caller::Human, p, "beside the phase", Some(epic.id), true)
            .await;
        env.svc.plan_this(phase.id).await.unwrap();

        // Start on the epic starts what is not under the phase being planned.
        let moved: Vec<TaskId> = env
            .svc
            .start(epic.id)
            .await
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect();
        assert!(
            moved.contains(&epic.id) && moved.contains(&beside.id),
            "{moved:?}"
        );
        assert!(!moved.contains(&under.id));
        assert_eq!(env.task(under.id).await.status, TaskStatus::Backlog);
        assert!(
            env.task(phase.id).await.plan_only,
            "the phase is still being planned"
        );
        assert!(!env.queued().await.contains(&under.id));
        // Start on the phase itself starts nothing.
        assert!(matches!(
            env.svc.start(phase.id).await,
            Err(TaskError::BacklogAction(_))
        ));
        assert_eq!(env.task(under.id).await.status, TaskStatus::Backlog);
    }
);

store_matrix!(
    mark_done_with_subtasks_closes_parked_ones_too,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let p = project_of(&agent);
        let parent = env.create(Caller::Human, p, "parent", None, false).await;
        let open = env
            .create(Caller::Human, p, "open child", Some(parent.id), false)
            .await;
        let parked = env
            .create(Caller::Human, p, "parked child", Some(parent.id), true)
            .await;
        assert_eq!(parked.status, TaskStatus::Backlog);
        let done = env
            .svc
            .mark_done_by_human(
                parent.id,
                None,
                axle::service::tasks::DoneScope::WithOpenSubtree,
            )
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        for id in [open.id, parked.id] {
            assert_eq!(
                env.task(id).await.status,
                TaskStatus::Done,
                "a backlog task is live"
            );
        }
    }
);

// The bulk review's batched preview gives each selected task exactly what its own Start
// preview gives: on an overlapping selection (an epic and tasks inside it), a plan-only
// subtree the walk stops at, and parked blockers inside and outside a root's subtree.
store_matrix!(start_previews_match_single_previews, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let agent = env.session("mac").await;
    let p = project_of(&agent);
    let blocked = |title: &str, parent: Option<TaskId>, by: TaskId| {
        let svc = env.svc.clone();
        let title = title.to_string();
        async move {
            svc.create(
                Caller::Human,
                NewTask {
                    project_id: p,
                    parent_id: parent,
                    title,
                    body: "phase goal".into(),
                    requires_plan: Some(false),
                    backlog: true,
                    blocked_by: vec![by],
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
        }
    };
    let outside = env.create(Caller::Human, p, "outside", None, true).await;
    let epic = env.create(Caller::Human, p, "epic", None, true).await;
    let first = env
        .create(Caller::Human, p, "first", Some(epic.id), true)
        .await;
    let gated = blocked("gated", Some(epic.id), outside.id).await;
    let after = blocked("after first", Some(epic.id), first.id).await;
    let planned = env
        .create(Caller::Human, p, "planned", Some(epic.id), true)
        .await;
    let under = env
        .create(Caller::Human, p, "under planned", Some(planned.id), true)
        .await;
    env.svc.plan_this(planned.id).await.unwrap();
    let ids = [
        epic.id, gated.id, first.id, after.id, outside.id, planned.id, under.id,
    ];
    let mut roots = Vec::new();
    for id in ids {
        roots.push(env.task(id).await);
    }
    let batch = env.svc.start_previews(&roots).await.unwrap();
    for id in ids {
        let single = env.svc.start_preview(id).await.unwrap();
        assert_eq!(
            batch.get(&id),
            Some(&single),
            "{}",
            env.task(id).await.title
        );
    }
    // The epic moves itself, first, gated and after first (not below the planned task);
    // only gated waits on a task its Start leaves parked.
    assert_eq!(batch[&epic.id], (4, 1));
    assert_eq!(
        batch[&after.id],
        (1, 1),
        "first stays parked without the epic"
    );
    assert_eq!(batch[&first.id], (1, 0));
    assert_eq!(batch[&planned.id], (0, 0));
});
