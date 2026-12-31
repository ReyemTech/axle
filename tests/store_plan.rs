//! The plan gate and append-only participating projects
//! (docs/superpowers/specs/2026-11-27-plan-gate-and-projects-design.md), on both backends.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Address, Eligibility, Importance, MessageId, MessageKind, PlanState, ProjectId,
    SessionId, Task, TaskEventKind, TaskStatus, WaitingOn,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::MessageError;
use axle::service::tasks::{
    BlockInput, Caller, ClaimOutcome, Completion, NewTask, TaskError, TaskService,
};
use axle::store::{AttentionThresholds, InboxFilter, Recipient, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-27 9:00 UTC);
const PROJECT: &str = "github.com/acme/platform-infra";
const OTHER: &str = "github.com/acme/web-app";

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

    async fn session_in(&self, project: &str, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(project.to_string()),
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

    async fn session(&self, host: &str) -> Resolved {
        self.session_in(PROJECT, host).await
    }

    /// A top-level task with the plan gate, created by the human.
    async fn gated(&self, project: ProjectId) -> Task {
        self.svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: project,
                    title: "split infra and web_app".into(),
                    body: "do the thing".into(),
                    requires_plan: Some(true),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn claimed(&self, by: &Resolved, task: &Task) -> Task {
        match self.svc.claim(by, task.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected Claimed, got {other:?}"),
        }
    }

    async fn task(&self, task: &Task) -> Task {
        self.store.get_task(task.id).await.unwrap().unwrap()
    }

    async fn kinds(&self, task: &Task) -> Vec<TaskEventKind> {
        self.store
            .task_events(task.id)
            .await
            .unwrap()
            .iter()
            .map(|e| e.kind)
            .collect()
    }

    async fn inbox_of(&self, r: &Resolved) -> Vec<axle::domain::Message> {
        self.store
            .inbox(
                Recipient::Agent {
                    agent: r.agent.id,
                    session: r.session.id,
                },
                &InboxFilter::default(),
                self.clock.now(),
            )
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.message)
            .collect()
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

fn not_approved(e: TaskError) -> PlanState {
    match e {
        TaskError::PlanNotApproved(state) => state,
        other => panic!("expected PlanNotApproved, got {other:?}"),
    }
}

store_matrix!(claiming_a_gated_task_starts_planning, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let gated = env.gated(project_of(&lead)).await;
    assert!(gated.requires_plan);
    assert_eq!(gated.plan_state, PlanState::None);

    let t = env.claimed(&lead, &gated).await;
    assert_eq!(t.status, TaskStatus::Planning);
    assert_eq!(t.plan_state, PlanState::Drafting);
    assert_eq!(t.lease_expires_at, Some(T0 + Duration::minutes(15)));
    assert_eq!(t.owner_session_id, Some(lead.session.id));

    // A task without the gate is claimed as before.
    let plain = env
        .svc
        .create(
            Caller::Human,
            NewTask {
                project_id: project_of(&lead),
                title: "plain".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let p = env.claimed(&lead, &plain).await;
    assert_eq!(p.status, TaskStatus::Claimed);
    assert_eq!(p.plan_state, PlanState::None);
});

store_matrix!(planning_refuses_work_but_allows_talk, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let gated = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &gated).await;

    let done = Completion {
        summary: "did it".into(),
        ..Completion::default()
    };
    assert_eq!(
        not_approved(env.svc.complete(&lead, gated.id, done).await.unwrap_err()),
        PlanState::Drafting
    );
    not_approved(env.svc.to_review(&lead, gated.id, None).await.unwrap_err());
    not_approved(env.svc.block(&lead, gated.id, "stuck").await.unwrap_err());
    let child = env
        .svc
        .create(
            Caller::Agent(&lead),
            NewTask {
                project_id: project_of(&lead),
                parent_id: Some(gated.id),
                title: "child".into(),
                ..NewTask::default()
            },
        )
        .await;
    not_approved(child.unwrap_err());
    assert_eq!(env.task(&gated).await.status, TaskStatus::Planning);

    // Renewing, editing and posting still work.
    env.clock.advance(Duration::minutes(5));
    let renewed = env.svc.renew(&lead, gated.id).await.unwrap();
    assert_eq!(renewed.lease_expires_at, Some(T0 + Duration::minutes(20)));
    assert_eq!(
        env.svc.renew_by_heartbeat(lead.session.id).await.unwrap(),
        1,
        "heartbeats renew a drafting plan's lease"
    );
    env.svc
        .edit(&lead, gated.id, None, Some("clarified".into()))
        .await
        .unwrap();
});

store_matrix!(plan_options_are_explicit_or_parsed, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let gated = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &gated).await;
    let text = "Pick one.\n\nOption A: keep it small\nOption B: go big\n";

    // Without explicit options, the plan text's options are used.
    let (_, plan) = env
        .svc
        .propose_plan(&lead, gated.id, text.into(), None)
        .await
        .unwrap();
    assert_eq!(plan.options, ["A — keep it small", "B — go big"]);
    // An empty set is the same as none.
    let (_, plan) = env
        .svc
        .propose_plan(&lead, gated.id, text.into(), Some(vec![]))
        .await
        .unwrap();
    assert_eq!(plan.options, ["A — keep it small", "B — go big"]);

    // Explicit options win, trimmed.
    let (_, plan) = env
        .svc
        .propose_plan(
            &lead,
            gated.id,
            text.into(),
            Some(vec![" Path 1 — small ".into(), "Path 2 — big".into()]),
        )
        .await
        .unwrap();
    assert_eq!(plan.options, ["Path 1 — small", "Path 2 — big"]);
    let stored = env.store.task_thread(gated.id).await.unwrap();
    assert_eq!(
        env.store
            .get_message(stored.last().unwrap().id)
            .await
            .unwrap()
            .unwrap()
            .options,
        ["Path 1 — small", "Path 2 — big"]
    );

    // An invalid explicit set is refused, and the plan under review stays.
    for bad in [
        vec!["only one".to_string()],
        (1..=5).map(|i| format!("path {i}")).collect(),
        vec!["x".repeat(81), "y".into()],
        vec!["same".into(), "Same".into()],
        vec!["two\nlines".into(), "ok".into()],
    ] {
        assert!(
            matches!(
                env.svc
                    .propose_plan(&lead, gated.id, "replacement".into(), Some(bad.clone()))
                    .await,
                Err(TaskError::Message(MessageError::BadOptions(_)))
            ),
            "{bad:?}"
        );
    }
    let thread = env.store.task_thread(gated.id).await.unwrap();
    assert_eq!(thread.last().unwrap().id, plan.id);
});

store_matrix!(a_plan_records_the_model_it_was_written_on, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let gated = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &gated).await;
    let latest = || async {
        env.store
            .latest_task_events(&[gated.id], TaskEventKind::PlanSubmitted)
            .await
            .unwrap()
            .pop()
            .unwrap()
    };
    // Without a model: accepted, nothing recorded, flagged as not reported.
    let (_, first) = env
        .svc
        .propose_plan(&lead, gated.id, "plan one".into(), None)
        .await
        .unwrap();
    let e = latest().await;
    assert_eq!(e.payload, None);
    assert_eq!(
        axle::ui::needs::plan_model_words(Some(&e), &first),
        "Model not reported"
    );
    // With one (trimmed): read back from the event, for that plan only.
    let (_, second) = env
        .svc
        .propose_plan_on(
            &lead,
            gated.id,
            "plan two".into(),
            None,
            Some(" claude-opus-5-5 ".into()),
            Vec::new(),
        )
        .await
        .unwrap();
    let e = latest().await;
    assert_eq!(e.payload.as_ref().unwrap()["model"], "claude-opus-5-5");
    assert_eq!(
        axle::ui::needs::plan_model_words(Some(&e), &second),
        "Planned on claude-opus-5-5"
    );
    assert_eq!(
        axle::ui::needs::plan_model_words(Some(&e), &first),
        "Model not reported"
    );
    // A model that is not one short line is refused.
    assert!(matches!(
        env.svc
            .propose_plan_on(
                &lead,
                gated.id,
                "p".into(),
                None,
                Some("a\nb".into()),
                Vec::new(),
            )
            .await,
        Err(TaskError::InvalidField { field: "model", .. })
    ));
});

store_matrix!(proposing_a_plan_submits_it_to_the_human, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let other = env.session("linux").await;
    let gated = env.gated(project_of(&lead)).await;

    // Not while open, and only the owner.
    assert!(matches!(
        env.svc
            .propose_plan(&lead, gated.id, "plan".into(), None)
            .await,
        Err(TaskError::NotPlanning(TaskStatus::Open))
    ));
    env.claimed(&lead, &gated).await;
    assert!(matches!(
        env.svc
            .propose_plan(&other, gated.id, "plan".into(), None)
            .await,
        Err(TaskError::NotOwner)
    ));
    assert!(matches!(
        env.svc
            .propose_plan(&lead, gated.id, "  ".into(), None)
            .await,
        Err(TaskError::EmptyPlan)
    ));

    let (t, plan) = env
        .svc
        .propose_plan(&lead, gated.id, "1. infra: x\n2. web_app: y".into(), None)
        .await
        .unwrap();
    assert_eq!(t.status, TaskStatus::Planning);
    assert_eq!(t.plan_state, PlanState::Submitted);
    assert_eq!(t.lease_expires_at, None, "a submitted plan has no lease");
    assert_eq!(plan.kind, MessageKind::Plan);
    assert_eq!(plan.to, Address::Human);
    assert_eq!(plan.importance, Importance::High);
    assert_eq!(plan.task_id, Some(gated.id));

    let thread = env.store.task_thread(gated.id).await.unwrap();
    assert_eq!(thread.last().unwrap().id, plan.id);
    assert_eq!(thread.last().unwrap().kind, MessageKind::Plan);
    let human = env
        .store
        .inbox(Recipient::Human, &InboxFilter::default(), env.clock.now())
        .await
        .unwrap();
    assert!(human.iter().any(|i| i.message.id == plan.id));
    assert!(
        env.kinds(&gated)
            .await
            .contains(&TaskEventKind::PlanSubmitted)
    );

    // A second plan supersedes the first; both stay in the thread.
    let (_, second) = env
        .svc
        .propose_plan(&lead, gated.id, "revised".into(), None)
        .await
        .unwrap();
    let plans: Vec<_> = env
        .store
        .task_thread(gated.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.kind == MessageKind::Plan)
        .collect();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans.last().unwrap().id, second.id);
});

fn spec(name: &str, run: &str) -> axle::service::specs::Spec {
    axle::service::specs::Spec {
        name: name.into(),
        given: "a task".into(),
        when: "it runs".into(),
        then: "it passes".into(),
        run: run.into(),
    }
}

impl Env {
    /// A gated task claimed by `lead`, its plan (with one spec `a`) approved.
    async fn approved_with_specs(&self, lead: &Resolved) -> Task {
        let gated = self.gated(project_of(lead)).await;
        self.claimed(lead, &gated).await;
        let (_, plan) = self
            .svc
            .propose_plan_on(
                lead,
                gated.id,
                "the plan".into(),
                None,
                None,
                vec![spec("a", "cargo test a")],
            )
            .await
            .unwrap();
        self.svc.approve_plan(gated.id, plan.id).await.unwrap()
    }

    /// `by` proposes `specs` for `task` through `task_propose_plan`'s service call.
    async fn propose_specs(
        &self,
        by: &Resolved,
        task: &Task,
        specs: Vec<axle::service::specs::Spec>,
    ) -> Result<axle::service::tasks::Proposal, TaskError> {
        self.svc
            .propose_plan_auto(
                by,
                task.id,
                "the run was wrong".into(),
                None,
                None,
                specs,
                None,
                Vec::new(),
            )
            .await
    }

    async fn approved_names(&self, task: &Task) -> Vec<String> {
        let events = self.store.task_events(task.id).await.unwrap();
        axle::service::specs::approved(&events)
            .map(axle::service::specs::of)
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.run)
            .collect()
    }
}

fn proposal_of(p: axle::service::tasks::Proposal) -> (Task, axle::domain::TaskEvent) {
    match p {
        axle::service::tasks::Proposal::SpecChange { task, proposal } => (task, proposal),
        other => panic!("expected a spec change, got {other:?}"),
    }
}

store_matrix!(
    a_claimed_task_without_a_plan_can_submit_one,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let lead = env.session("mac").await;
        let plain = env
            .svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: project_of(&lead),
                    title: "plain".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        env.claimed(&lead, &plain).await;
        let (t, plan) = env
            .svc
            .propose_plan_on(
                &lead,
                plain.id,
                "a plan after all".into(),
                None,
                None,
                vec![spec("a", "cargo test a")],
            )
            .await
            .unwrap();
        assert_eq!(t.status, TaskStatus::Planning);
        assert_eq!(t.plan_state, PlanState::Submitted);
        assert_eq!(t.lease_expires_at, None, "a submitted plan has no lease");
        let t = env.svc.approve_plan(plain.id, plan.id).await.unwrap();
        assert_eq!(t.status, TaskStatus::Claimed);
        assert_eq!(t.plan_state, PlanState::Approved);
        assert_eq!(env.approved_names(&t).await, ["cargo test a"]);
        // With its plan approved, a plain re-plan is refused: specs change through a proposal.
        assert!(matches!(
            env.svc
                .propose_plan(&lead, plain.id, "again".into(), None)
                .await,
            Err(TaskError::NotPlanning(TaskStatus::Claimed))
        ));
    }
);

store_matrix!(spec_change_is_proposed_by_the_holder_only, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let other = env.session("linux").await;
    let task = env.approved_with_specs(&lead).await;
    let before = env.task(&task).await;

    assert!(matches!(
        env.propose_specs(&other, &task, vec![spec("a", "cargo test b")])
            .await,
        Err(TaskError::NotOwner)
    ));
    // The full new list, different from the approved one.
    assert!(matches!(
        env.propose_specs(&lead, &task, vec![spec("a", "cargo test a")])
            .await,
        Err(TaskError::InvalidSpecs(_))
    ));
    assert!(matches!(
        env.propose_specs(&lead, &task, Vec::new()).await,
        Err(TaskError::InvalidSpecs(_))
    ));
    assert!(
        env.kinds(&task)
            .await
            .iter()
            .all(|k| *k != TaskEventKind::SpecChangeProposed)
    );

    env.clock.advance(Duration::minutes(1));
    let (t, proposal) = proposal_of(
        env.propose_specs(&lead, &task, vec![spec("a", "cargo test b")])
            .await
            .unwrap(),
    );
    // Still claimed by the holder, the lease kept, the approved specs unchanged.
    assert_eq!(t.status, TaskStatus::Claimed);
    assert_eq!(t.plan_state, PlanState::Approved);
    assert_eq!(t.owner_session_id, Some(lead.session.id));
    assert_eq!(t.lease_expires_at, before.lease_expires_at);
    assert_eq!(proposal.kind, TaskEventKind::SpecChangeProposed);
    assert_eq!(env.approved_names(&task).await, ["cargo test a"]);
    let events = env.store.task_events(task.id).await.unwrap();
    assert_eq!(
        axle::service::specs::pending_change(&events).map(|e| e.id),
        Some(proposal.id)
    );
    assert_eq!(
        axle::service::specs::reason_of(&proposal),
        "the run was wrong"
    );
});

store_matrix!(spec_change_decision_moves_or_keeps_specs, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let task = env.approved_with_specs(&lead).await;

    let (_, first) = proposal_of(
        env.propose_specs(&lead, &task, vec![spec("a", "cargo test b")])
            .await
            .unwrap(),
    );
    let t = env
        .svc
        .decide_spec_change(task.id, first.id, true, Some("good catch"))
        .await
        .unwrap();
    assert_eq!(t.status, TaskStatus::Claimed);
    assert_eq!(env.approved_names(&task).await, ["cargo test b"]);
    let told = env.inbox_of(&lead).await;
    let last = told
        .iter()
        .find(|m| m.subject.as_deref() == Some("spec change approved"))
        .unwrap();
    assert!(last.body.contains("good catch"));
    // Decided: deciding it again is stale.
    assert!(matches!(
        env.svc
            .decide_spec_change(task.id, first.id, false, None)
            .await,
        Err(TaskError::SpecChangeStale)
    ));

    // A newer proposal replaces a pending one; the replaced one is stale.
    let (_, second) = proposal_of(
        env.propose_specs(&lead, &task, vec![spec("a", "cargo test c")])
            .await
            .unwrap(),
    );
    let (_, third) = proposal_of(
        env.propose_specs(
            &lead,
            &task,
            vec![spec("a", "cargo test b"), spec("d", "cargo test d")],
        )
        .await
        .unwrap(),
    );
    assert!(matches!(
        env.svc
            .decide_spec_change(task.id, second.id, true, None)
            .await,
        Err(TaskError::SpecChangeStale)
    ));
    // Rejected: the last approved change holds.
    env.svc
        .decide_spec_change(task.id, third.id, false, None)
        .await
        .unwrap();
    assert_eq!(env.approved_names(&task).await, ["cargo test b"]);
    assert!(
        env.inbox_of(&lead)
            .await
            .iter()
            .any(|m| m.subject.as_deref() == Some("spec change rejected"))
    );
    let kinds = env.kinds(&task).await;
    assert!(kinds.contains(&TaskEventKind::SpecChangeApproved));
    assert!(kinds.contains(&TaskEventKind::SpecChangeRejected));
});

store_matrix!(a_submitted_plan_lease_does_not_expire, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let other = env.session("linux").await;
    let gated = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &gated).await;
    env.svc
        .propose_plan(&lead, gated.id, "plan".into(), None)
        .await
        .unwrap();

    env.clock.advance(Duration::hours(6));
    assert!(matches!(
        env.svc.claim(&other, gated.id).await.unwrap(),
        ClaimOutcome::AlreadyOwned { until: None, .. }
    ));
    assert!(
        env.svc
            .claim_next(&other, project_of(&other))
            .await
            .unwrap()
            .is_none()
    );
    // Neither a heartbeat nor an explicit renewal starts a lease on it.
    env.store
        .touch_tool_call(lead.session.id, env.clock.now())
        .await
        .unwrap();
    assert_eq!(
        env.svc.renew_by_heartbeat(lead.session.id).await.unwrap(),
        0
    );
    let renewed = env.svc.renew(&lead, gated.id).await.unwrap();
    assert_eq!(renewed.lease_expires_at, None);
    assert_eq!(renewed.plan_state, PlanState::Submitted);
    let t = env.task(&gated).await;
    assert_eq!(t.owner_session_id, Some(lead.session.id));
    assert_eq!(t.status, TaskStatus::Planning);
});

store_matrix!(
    approving_a_plan_starts_the_work,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let lead = env.session("mac").await;
        let gated = env.gated(project_of(&lead)).await;
        env.claimed(&lead, &gated).await;
        assert!(matches!(
            env.svc.approve_plan(gated.id, MessageId::new()).await,
            Err(TaskError::NoPlanToReview(PlanState::Drafting))
        ));
        let (_, plan) = env
            .svc
            .propose_plan(&lead, gated.id, "plan".into(), None)
            .await
            .unwrap();

        env.clock.advance(Duration::minutes(30));
        let t = env.svc.approve_plan(gated.id, plan.id).await.unwrap();
        assert_eq!(t.status, TaskStatus::Claimed);
        assert_eq!(t.plan_state, PlanState::Approved);
        assert_eq!(
            t.lease_expires_at,
            Some(T0 + Duration::minutes(45)),
            "approval starts a fresh lease"
        );
        assert!(
            env.kinds(&gated)
                .await
                .contains(&TaskEventKind::PlanApproved)
        );

        let mail = env.inbox_of(&lead).await;
        let approval = mail
            .iter()
            .find(|m| m.to == Address::Session(lead.session.id))
            .expect("the owner session is told");
        assert_eq!(approval.kind, MessageKind::System);
        assert_eq!(approval.from, Actor::Human);
        assert_eq!(approval.task_id, Some(gated.id));

        // Approving twice is refused; the work can now finish.
        assert!(matches!(
            env.svc.approve_plan(gated.id, plan.id).await,
            Err(TaskError::InvalidTransition { .. })
        ));
        env.svc
            .complete(
                &lead,
                gated.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
    }
);

store_matrix!(requesting_changes_keeps_planning, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let other = env.session("linux").await;
    let gated = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &gated).await;
    let (_, plan) = env
        .svc
        .propose_plan(&lead, gated.id, "plan".into(), None)
        .await
        .unwrap();
    assert!(matches!(
        env.svc.request_plan_changes(gated.id, plan.id, " ").await,
        Err(TaskError::NoteRequired)
    ));

    let t = env
        .svc
        .request_plan_changes(gated.id, plan.id, "split the web_app part")
        .await
        .unwrap();
    assert_eq!(t.status, TaskStatus::Planning);
    assert_eq!(t.plan_state, PlanState::ChangesRequested);
    assert_eq!(t.lease_expires_at, Some(T0 + Duration::minutes(15)));
    let mail = env.inbox_of(&lead).await;
    assert!(
        mail.iter().any(
            |m| m.body == "split the web_app part" && m.to == Address::Session(lead.session.id)
        )
    );
    not_approved(
        env.svc
            .complete(&lead, gated.id, Completion::default())
            .await
            .unwrap_err(),
    );

    // The normal lease applies again: once it lapses another agent may take it over, and
    // it stays in planning with the request still standing.
    env.clock.advance(Duration::minutes(16));
    let taken = env.claimed(&other, &gated).await;
    assert_eq!(taken.status, TaskStatus::Planning);
    assert_eq!(taken.plan_state, PlanState::ChangesRequested);
    assert_eq!(taken.owner_session_id, Some(other.session.id));
    env.svc
        .propose_plan(&other, gated.id, "revised".into(), None)
        .await
        .unwrap();
});

store_matrix!(release_resets_the_plan_but_keeps_the_gate, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let gated = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &gated).await;
    env.svc
        .propose_plan(&lead, gated.id, "plan".into(), None)
        .await
        .unwrap();

    let t = env.svc.release(&lead, gated.id, None).await.unwrap();
    assert_eq!(t.status, TaskStatus::Open);
    assert_eq!(t.plan_state, PlanState::None);
    assert!(t.requires_plan);
    assert_eq!(t.owner_session_id, None);
    let again = env.claimed(&lead, &gated).await;
    assert_eq!(again.status, TaskStatus::Planning);
    assert_eq!(again.plan_state, PlanState::Drafting);
    assert_eq!(
        env.store
            .task_thread(gated.id)
            .await
            .unwrap()
            .iter()
            .filter(|m| m.kind == MessageKind::Plan)
            .count(),
        1,
        "old plans stay in the thread"
    );

    // The human may force-release or cancel a planning task.
    let t = env.svc.force_release(gated.id).await.unwrap();
    assert_eq!(
        (t.status, t.plan_state),
        (TaskStatus::Open, PlanState::None)
    );
    env.claimed(&lead, &gated).await;
    let t = env.svc.cancel(Caller::Human, gated.id).await.unwrap();
    assert_eq!(t.status, TaskStatus::Cancelled);
});

store_matrix!(an_approved_plan_survives_a_reopen, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let other = env.session("linux").await;
    let gated = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &gated).await;
    let (_, plan) = env
        .svc
        .propose_plan(&lead, gated.id, "plan".into(), None)
        .await
        .unwrap();
    env.svc.approve_plan(gated.id, plan.id).await.unwrap();

    // A release keeps the approval: the next claim goes straight to work.
    let t = env.svc.release(&lead, gated.id, None).await.unwrap();
    assert_eq!(
        (t.status, t.plan_state),
        (TaskStatus::Open, PlanState::Approved)
    );
    let again = env.claimed(&lead, &gated).await;
    assert_eq!(
        (again.status, again.plan_state),
        (TaskStatus::Claimed, PlanState::Approved)
    );

    // So does a force release, and another agent's claim.
    let t = env.svc.force_release(gated.id).await.unwrap();
    assert_eq!(
        (t.status, t.plan_state),
        (TaskStatus::Open, PlanState::Approved)
    );
    let taken = env.claimed(&other, &gated).await;
    assert_eq!(
        (taken.status, taken.plan_state),
        (TaskStatus::Claimed, PlanState::Approved)
    );

    // And an unblock that reopens the task because its owner's session ended.
    let blocker = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &blocker).await;
    env.svc
        .block_with(
            &other,
            gated.id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some("waiting".into()),
                waiting_on: Some(WaitingOn::Task(blocker.id)),
                unblock: None,
                until: None,
            },
        )
        .await
        .unwrap();
    let (_, p) = env
        .svc
        .propose_plan(&lead, blocker.id, "plan".into(), None)
        .await
        .unwrap();
    env.svc.approve_plan(blocker.id, p.id).await.unwrap();
    env.clock.advance(Duration::minutes(10));
    env.svc
        .complete(&lead, blocker.id, Completion::default())
        .await
        .unwrap();
    let t = env.task(&gated).await;
    assert_eq!(
        (t.status, t.plan_state, t.owner_session_id),
        (TaskStatus::Open, PlanState::Approved, None)
    );
    let fresh = env.session("mac").await;
    let last = env.claimed(&fresh, &gated).await;
    assert_eq!(
        (last.status, last.plan_state),
        (TaskStatus::Claimed, PlanState::Approved)
    );
});

store_matrix!(
    projects_are_appended_by_creator_owner_or_human,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.session("mac").await;
        let owner = env.session("linux").await;
        let stranger = env.session("pi").await;
        let web_app = env.session_in(OTHER, "mac").await;
        let third = env.session_in("github.com/reyemtech/third", "mac").await;
        let home = project_of(&creator);
        let task = env
            .svc
            .create(
                Caller::Agent(&creator),
                NewTask {
                    project_id: home,
                    title: "cross-project".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        env.claimed(&owner, &task).await;

        assert!(matches!(
            env.svc
                .add_projects(Caller::Agent(&stranger), task.id, &[project_of(&web_app)])
                .await,
            Err(TaskError::NotOwner)
        ));
        assert!(matches!(
            env.svc
                .add_projects(Caller::Human, task.id, &[ProjectId::new()])
                .await,
            Err(TaskError::UnknownProject)
        ));

        let t = env
            .svc
            .add_projects(Caller::Agent(&creator), task.id, &[project_of(&web_app)])
            .await
            .unwrap();
        assert!(t.version > task.version);
        assert_eq!(
            env.store.task_projects(task.id).await.unwrap(),
            vec![project_of(&web_app)]
        );
        let note = env.store.task_thread(task.id).await.unwrap();
        let note = note.last().unwrap();
        assert_eq!(note.kind, MessageKind::System);
        assert!(note.body.contains("web-app"), "{}", note.body);
        let added = env
            .store
            .task_events(task.id)
            .await
            .unwrap()
            .into_iter()
            .find(|e| e.kind == TaskEventKind::ProjectsAdded)
            .unwrap();
        assert_eq!(
            added.payload.unwrap()["added_projects"][0],
            project_of(&web_app).to_string()
        );

        // Already listed (or the home project): a no-op with no new event.
        let events = env.kinds(&task).await.len();
        env.svc
            .add_projects(
                Caller::Agent(&owner),
                task.id,
                &[project_of(&web_app), home],
            )
            .await
            .unwrap();
        assert_eq!(env.kinds(&task).await.len(), events);

        // The owner and the human may add too.
        env.svc
            .add_projects(Caller::Agent(&owner), task.id, &[project_of(&third)])
            .await
            .unwrap();
        assert_eq!(env.store.task_projects(task.id).await.unwrap().len(), 2);

        // A child in the added project is now valid; a child cannot take projects.
        let child = env
            .svc
            .create(
                Caller::Agent(&owner),
                NewTask {
                    project_id: project_of(&web_app),
                    parent_id: Some(task.id),
                    title: "web_app part".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            env.svc
                .add_projects(Caller::Human, child.id, &[project_of(&third)])
                .await,
            Err(TaskError::ChildExtraProjects)
        ));
        let _ = Eligibility::default();
    }
);

store_matrix!(
    a_decision_names_the_plan_it_saw,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let lead = env.session("mac").await;
        let gated = env.gated(project_of(&lead)).await;
        env.claimed(&lead, &gated).await;
        let (_, a) = env
            .svc
            .propose_plan(&lead, gated.id, "plan A".into(), None)
            .await
            .unwrap();
        let (_, b) = env
            .svc
            .propose_plan(&lead, gated.id, "plan B".into(), None)
            .await
            .unwrap();

        // Deciding on a plan that is no longer the latest is refused and changes nothing.
        assert!(matches!(
            env.svc.approve_plan(gated.id, a.id).await,
            Err(TaskError::PlanChanged)
        ));
        assert!(matches!(
            env.svc.request_plan_changes(gated.id, a.id, "nope").await,
            Err(TaskError::PlanChanged)
        ));
        let t = env.task(&gated).await;
        assert_eq!(
            (t.status, t.plan_state),
            (TaskStatus::Planning, PlanState::Submitted)
        );

        let t = env.svc.approve_plan(gated.id, b.id).await.unwrap();
        assert_eq!(t.status, TaskStatus::Claimed);
    }
);

store_matrix!(
    superseded_and_decided_plans_leave_the_human_inbox,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let lead = env.session("mac").await;
        let gated = env.gated(project_of(&lead)).await;
        env.claimed(&lead, &gated).await;
        let human = |env: &Env| {
            let store = env.store.clone();
            let now = env.clock.now();
            async move {
                store
                    .inbox(Recipient::Human, &InboxFilter::default(), now)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|i| i.message.id)
                    .collect::<Vec<_>>()
            }
        };
        let (_, a) = env
            .svc
            .propose_plan(&lead, gated.id, "plan A".into(), None)
            .await
            .unwrap();
        assert_eq!(human(&env).await, vec![a.id]);
        let (_, b) = env
            .svc
            .propose_plan(&lead, gated.id, "plan B".into(), None)
            .await
            .unwrap();
        assert_eq!(
            human(&env).await,
            vec![b.id],
            "the superseded plan is archived"
        );
        env.svc
            .request_plan_changes(gated.id, b.id, "smaller")
            .await
            .unwrap();
        assert!(human(&env).await.is_empty(), "the decided plan is archived");
        let (_, c) = env
            .svc
            .propose_plan(&lead, gated.id, "plan C".into(), None)
            .await
            .unwrap();
        env.svc.approve_plan(gated.id, c.id).await.unwrap();
        assert!(human(&env).await.is_empty());
    }
);

store_matrix!(human_attention_is_a_read_only_peek, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let gated = env.gated(project_of(&lead)).await;
    env.claimed(&lead, &gated).await;
    let (_, plan) = env
        .svc
        .propose_plan(&lead, gated.id, "plan".into(), None)
        .await
        .unwrap();
    let messages =
        axle::service::messages::MessageService::new(env.store.clone(), env.clock.clone());
    let send = |to: Address, importance: Importance, body: &'static str| {
        let messages = &messages;
        let from = Actor::Agent(lead.agent.id, lead.session.id);
        async move {
            messages
                .send(
                    &from,
                    axle::service::messages::NewMessage {
                        to,
                        subject: None,
                        body: body.into(),
                        importance,
                        reply_to: None,
                    },
                )
                .await
                .unwrap()
        }
    };
    let urgent = send(Address::Human, Importance::Urgent, "urgent").await;
    send(Address::Human, Importance::Normal, "normal").await;
    // A high post in the thread of a task the human created is due to the human too.
    let thread = send(Address::Task(gated.id), Importance::High, "thread").await;

    let peek = env
        .store
        .human_attention(100, &AttentionThresholds::all(Importance::High))
        .await
        .unwrap();
    let ids: Vec<_> = peek.iter().map(|m| m.id).collect();
    assert_eq!(
        ids,
        vec![urgent.id, thread.id],
        "plans and normal mail are left out"
    );
    assert!(!ids.contains(&plan.id));
    let receipts = env.store.message_receipts(&[urgent.id]).await.unwrap();
    assert_eq!(receipts[0].delivered, 0, "peeking delivers nothing");
});

store_matrix!(
    urgent_thread_mail_is_found_behind_older_attention,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let lead = env.session("mac").await;
        let gated = env.gated(project_of(&lead)).await;
        let quiet = env.gated(project_of(&lead)).await;
        let messages =
            axle::service::messages::MessageService::new(env.store.clone(), env.clock.clone());
        let from = Actor::Agent(lead.agent.id, lead.session.id);
        let send = |to: Address, importance: Importance| {
            let messages = &messages;
            let from = &from;
            async move {
                messages
                    .send(
                        from,
                        axle::service::messages::NewMessage {
                            to,
                            subject: None,
                            body: "x".into(),
                            importance,
                            reply_to: None,
                        },
                    )
                    .await
                    .unwrap()
            }
        };
        // More older high-importance mail than any attention page holds.
        for _ in 0..205 {
            send(Address::Human, Importance::High).await;
        }
        send(Address::Human, Importance::Urgent).await;
        send(Address::Task(quiet.id), Importance::High).await;
        let urgent = send(Address::Task(gated.id), Importance::Urgent).await;
        let page = env
            .store
            .human_attention(200, &AttentionThresholds::all(Importance::High))
            .await
            .unwrap();
        assert!(!page.iter().any(|m| m.id == urgent.id), "beyond the page");

        let tasks = env.store.urgent_attention_tasks().await.unwrap();
        assert_eq!(
            tasks,
            vec![gated.id],
            "only threads with urgent mail for the human"
        );
    }
);

store_matrix!(a_human_reply_archives_the_original, |store: Arc<
    dyn Store,
>| async move {
    use axle::service::messages::{MessageError, MessageService, NewMessage};
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let other = env.session("linux").await;
    let messages = MessageService::new(env.store.clone(), env.clock.clone());
    let original = messages
        .send(
            &Actor::Agent(lead.agent.id, lead.session.id),
            NewMessage {
                to: Address::Human,
                subject: None,
                body: "help".into(),
                importance: Importance::Urgent,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    let reply = |to: Address| NewMessage {
        to,
        subject: None,
        body: "on it".into(),
        importance: Importance::Normal,
        reply_to: Some(original.id),
    };
    assert!(matches!(
        messages
            .send_as_human(reply(Address::Agent(other.agent.id)))
            .await,
        Err(MessageError::MismatchedReply)
    ));
    assert_eq!(
        env.store
            .human_attention(10, &AttentionThresholds::all(Importance::High))
            .await
            .unwrap()
            .len(),
        1
    );
    messages
        .send_as_human(reply(Address::Agent(lead.agent.id)))
        .await
        .unwrap();
    assert!(
        env.store
            .human_attention(10, &AttentionThresholds::all(Importance::High))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(env.inbox_of(&lead).await.iter().any(|m| m.body == "on it"));
});

/// PostgreSQL, READ COMMITTED: an approval that queues behind a resubmission's row lock must
/// see the resubmitted plan once the lock is released, not the plan its snapshot started with.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approval_queued_behind_a_resubmission_is_refused_on_postgres() {
    let (store, schema) = common::pg_store().await;
    let raw = schema.pool().await;
    let outcome = common::catch_body(async move {
        let env = Env::new(store);
        let lead = env.session("mac").await;
        let gated = env.gated(project_of(&lead)).await;
        env.claimed(&lead, &gated).await;
        let (_, a) = env
            .svc
            .propose_plan(&lead, gated.id, "plan A".into(), None)
            .await
            .unwrap();

        // The resubmission, held open: it has locked the task row and written plan B.
        let mut resubmit = raw.begin().await.unwrap();
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *resubmit)
            .await
            .unwrap();
        sqlx::query("UPDATE tasks SET version = version + 1 WHERE id = $1")
            .bind(gated.id.as_uuid())
            .execute(&mut *resubmit)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, project_id, to_kind, task_id, body, created_at, kind)
             VALUES ($1, $2, 'human', $3, 'plan B', now(), 'plan')",
        )
        .bind(MessageId::new().as_uuid())
        .bind(gated.project_id.as_uuid())
        .bind(gated.id.as_uuid())
        .execute(&mut *resubmit)
        .await
        .unwrap();

        // The human approves plan A, the one they saw; it queues on the row lock.
        let svc = env.svc.clone();
        let id = gated.id;
        let approval = tokio::spawn(async move { svc.approve_plan(id, a.id).await });
        let mut waited = 0;
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_one(&raw)
            .await
            .unwrap();
            if blocked > 0 {
                break;
            }
            waited += 1;
            assert!(
                waited < 500,
                "the approval never queued behind the resubmission"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        resubmit.commit().await.unwrap();

        assert!(matches!(
            approval.await.unwrap(),
            Err(TaskError::PlanChanged)
        ));
        let t = env.task(&gated).await;
        assert_eq!(
            (t.status, t.plan_state),
            (TaskStatus::Planning, PlanState::Submitted)
        );
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

// ---- automatic approval of low-risk plans (`work.plan_auto_approve`) ----

mod auto {
    use super::*;
    use axle::domain::{Message, TaskSize};
    use axle::service::plan_auto::KIND;
    use axle::service::sizing::NewEstimate;
    use axle::service::tasks::{PlanAutoState, PlanAutoView};
    use axle::settings::SettingScope;
    use axle::store::QueuedEffect;
    use serde_json::json;

    pub const REASON: &str = "Corrects one example in docs/cli.md.";
    pub const PLAN: &str = "Correct the `axl status` example in docs/cli.md.";

    impl Env {
        pub async fn set(&self, key: &str, value: serde_json::Value) {
            self.store
                .put_setting(
                    SettingScope::User,
                    key,
                    Some(&value),
                    "human",
                    self.clock.now(),
                )
                .await
                .unwrap();
        }

        /// Automatic approval at `mode`, with `docs/**` low risk for plans.
        pub async fn auto(&self, mode: &str) {
            self.set("work.plan_auto_approve", json!(mode)).await;
            self.set("work.plan_low", json!(["docs/**"])).await;
        }

        /// A small owner task with the plan gate, claimed by `lead` with `paths` declared.
        pub async fn small(&self, lead: &Resolved, paths: &[&str]) -> Task {
            self.small_as(lead, Caller::Human, TaskSize::S, paths).await
        }

        pub async fn small_as(
            &self,
            lead: &Resolved,
            by: Caller<'_>,
            size: TaskSize,
            paths: &[&str],
        ) -> Task {
            let task = self
                .svc
                .create(
                    by,
                    NewTask {
                        project_id: project_of(lead),
                        title: "Fix the CLI docs example".into(),
                        body: "The status example is out of date.".into(),
                        requires_plan: Some(true),
                        estimate: NewEstimate {
                            size: Some(size),
                            ..NewEstimate::default()
                        },
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
            self.claimed(lead, &task).await;
            if !paths.is_empty() {
                let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
                self.svc.declare_paths(lead, task.id, &paths).await.unwrap();
            }
            self.task(&task).await
        }

        pub async fn submit(
            &self,
            lead: &Resolved,
            task: &Task,
            plan: &str,
            reason: Option<&str>,
        ) -> (Task, Message, PlanAutoState) {
            self.svc
                .propose_plan_auto(
                    lead,
                    task.id,
                    plan.into(),
                    None,
                    None,
                    Vec::new(),
                    reason.map(str::to_string),
                    Vec::new(),
                )
                .await
                .unwrap()
                .into_plan()
                .unwrap()
        }

        pub async fn job(&self, plan: &Message) -> Option<QueuedEffect> {
            self.store
                .effects_by_key(KIND, &[plan.id.to_string()])
                .await
                .unwrap()
                .into_iter()
                .next()
        }

        pub async fn view(&self, task: &Task) -> Option<PlanAutoView> {
            self.svc
                .plan_auto_views(&[task.id])
                .await
                .unwrap()
                .remove(&task.id)
                .map(|(_, v)| v)
        }

        /// Plan notifications for the human about `task`.
        pub async fn plan_notices(&self, task: &Task) -> usize {
            self.store
                .task_thread(task.id)
                .await
                .unwrap()
                .iter()
                .filter(|m| m.kind == MessageKind::Plan && m.to == Address::Human)
                .count()
        }

        pub async fn approvals(&self, task: &Task) -> usize {
            self.kinds(task)
                .await
                .iter()
                .filter(|k| **k == TaskEventKind::PlanApproved)
                .count()
        }

        /// A thread post by `from` the owner sees (high importance on an owner task).
        pub async fn ask(&self, from: &Resolved, task: &Task, body: &str) -> Message {
            axle::service::messages::MessageService::new(self.store.clone(), self.clock.clone())
                .send(
                    &Actor::Agent(from.agent.id, from.session.id),
                    axle::service::messages::NewMessage {
                        to: Address::Task(task.id),
                        subject: None,
                        body: body.into(),
                        importance: Importance::High,
                        reply_to: None,
                    },
                )
                .await
                .unwrap()
        }
    }

    pub fn manual(state: &PlanAutoState) -> Vec<String> {
        match state {
            PlanAutoState::Manual(r) => r.clone(),
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    pub fn has(reasons: &[String], word: &str) -> bool {
        reasons.iter().any(|r| r.contains(word))
    }
}

use auto::{PLAN, REASON, has, manual};
use axle::domain::TaskSize;
use axle::service::tasks::{PlanAutoState, PlanAutoStop, PlanAutoView};

store_matrix!(plan_auto_gates_off_is_the_default, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    env.set("work.plan_low", serde_json::json!(["docs/**"]))
        .await;
    let lead = env.session("mac").await;
    let task = env.small(&lead, &["docs/cli.md"]).await;
    let (_, plan, state) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
    assert_eq!(state, PlanAutoState::Off);
    assert!(env.job(&plan).await.is_none(), "off queues nothing");
    assert_eq!(env.plan_notices(&task).await, 1);
    assert_eq!(
        plan.subject.as_deref(),
        Some("Plan: Fix the CLI docs example")
    );
    env.clock.advance(Duration::hours(2));
    assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0);
    let t = env.task(&task).await;
    assert_eq!(
        (t.status, t.plan_state),
        (TaskStatus::Planning, PlanState::Submitted)
    );
});

store_matrix!(plan_auto_gates_queue_at_the_chosen_time, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    for (mode, minutes) in [("5m", 5), ("15m", 15), ("1h", 60)] {
        env.auto(mode).await;
        let task = env.small(&lead, &["docs/cli.md"]).await;
        let (t, plan, state) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
        let due = env.clock.now() + Duration::minutes(minutes);
        assert_eq!(
            state,
            PlanAutoState::Pending {
                due,
                mode: mode.into()
            },
            "{mode}"
        );
        assert_eq!(t.plan_state, PlanState::Submitted);
        let job = env.job(&plan).await.expect("an eligible plan is queued");
        assert_eq!((job.state.as_str(), job.next_attempt_at), ("pending", due));
        assert_eq!(env.plan_notices(&task).await, 1, "{mode}: one owner notice");
        assert!(
            plan.subject
                .as_deref()
                .is_some_and(|s| s.contains("auto-approves at")),
            "{mode}: the notice names the deadline"
        );
        assert!(matches!(
            env.view(&task).await,
            Some(PlanAutoView::Pending { due: d, retry_at: None, .. }) if d == due
        ));
        let ev = env
            .store
            .latest_task_events(&[task.id], TaskEventKind::PlanSubmitted)
            .await
            .unwrap()
            .remove(0);
        let auto = &ev.payload.as_ref().unwrap()["auto"];
        assert_eq!(auto["eligible"], true);
        assert_eq!(auto["reason"], REASON);
        assert_eq!(auto["paths"][0]["rule"], "docs/**");
    }
    // Immediate decides in the same request.
    env.auto("immediate").await;
    let task = env.small(&lead, &["docs/cli.md"]).await;
    let (t, plan, state) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
    assert_eq!(state, PlanAutoState::Approved);
    assert_eq!(t.status, TaskStatus::Claimed);
    assert!(t.sanctioned);
    assert_eq!(env.job(&plan).await.unwrap().state, "done");
    assert_eq!(env.plan_notices(&task).await, 1);
    assert_eq!(env.approvals(&task).await, 1);
});

store_matrix!(plan_auto_gates_each_failure_stays_manual, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    env.auto("15m").await;
    let lead = env.session("mac").await;
    // An agent whose home is another project.
    let peer = env.session_in(OTHER, "mini").await;
    // No planner reason: every plan is checked, so an eligible one is queued.
    let task = env.small(&lead, &["docs/cli.md"]).await;
    let (_, plan, state) = env.submit(&lead, &task, PLAN, None).await;
    assert!(matches!(state, PlanAutoState::Pending { .. }), "{state:?}");
    assert!(env.job(&plan).await.is_some());

    let check = |paths: &'static [&'static str],
                 size: TaskSize,
                 by_agent: bool,
                 plan: &'static str,
                 reason: &'static str,
                 question: bool,
                 expect: &'static str| {
        let env = &env;
        let lead = &lead;
        let peer = &peer;
        async move {
            let by = if by_agent {
                Caller::Agent(peer)
            } else {
                Caller::Human
            };
            let task = env.small_as(lead, by, size, paths).await;
            if question {
                env.ask(lead, &task, "Should I also update the README?")
                    .await;
            }
            let (_, msg, state) = env.submit(lead, &task, plan, Some(reason)).await;
            let reasons = manual(&state);
            assert!(has(&reasons, expect), "{expect}: {reasons:?}");
            assert!(env.job(&msg).await.is_none(), "{expect}: nothing queued");
            assert_eq!(env.plan_notices(&task).await, 1, "{expect}: one notice");
            assert!(
                matches!(env.view(&task).await, Some(PlanAutoView::Manual(r)) if has(&r, expect)),
                "{expect}: the owner sees why"
            );
        }
    };
    check(
        &["docs/cli.md"],
        TaskSize::S,
        false,
        PLAN,
        "",
        false,
        "reason is invalid",
    )
    .await;
    check(
        &["docs/cli.md"],
        TaskSize::S,
        false,
        PLAN,
        "a\nb",
        false,
        "reason is invalid",
    )
    .await;
    check(
        &["docs/cli.md"],
        TaskSize::M,
        false,
        PLAN,
        REASON,
        false,
        "XS or S",
    )
    .await;
    check(
        &["docs/cli.md"],
        TaskSize::S,
        true,
        PLAN,
        REASON,
        false,
        "not filed by the owner",
    )
    .await;
    check(
        &["docs/cli.md"],
        TaskSize::S,
        false,
        PLAN,
        REASON,
        true,
        "open question",
    )
    .await;
    check(
        &[],
        TaskSize::S,
        false,
        PLAN,
        REASON,
        false,
        "declares no paths",
    )
    .await;
    check(
        &["src/lib.rs"],
        TaskSize::S,
        false,
        PLAN,
        REASON,
        false,
        "default tier is high",
    )
    .await;
    check(
        &["src/store/x.rs"],
        TaskSize::S,
        false,
        PLAN,
        REASON,
        false,
        "high-risk",
    )
    .await;
    check(
        &["migrations/**"],
        TaskSize::S,
        false,
        PLAN,
        REASON,
        false,
        "migration",
    )
    .await;
    // The registry path fails the setting gate even under an explicit low rule.
    env.set("work.plan_low", serde_json::json!(["docs/**", "src/**"]))
        .await;
    check(
        &["src/settings.rs"],
        TaskSize::S,
        false,
        PLAN,
        REASON,
        false,
        "add a setting",
    )
    .await;
    env.set("work.plan_low", serde_json::json!(["docs/**"]))
        .await;
    // Inferred options: lettered paths in the plan text.
    check(
        &["docs/cli.md"],
        TaskSize::S,
        false,
        "A) Fix the example only\nB) Rewrite the page",
        REASON,
        false,
        "options",
    )
    .await;

    // A project whose merge default is low admits an unmatched path.
    env.set(
        "delivery.auto_merge_tiers",
        serde_json::json!({"high": [], "low": [], "default": "low"}),
    )
    .await;
    let task = env
        .small_as(&lead, Caller::Human, TaskSize::S, &["src/lib.rs"])
        .await;
    let (_, _, state) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
    assert!(matches!(state, PlanAutoState::Pending { .. }), "{state:?}");
    // An explicit low tier rule counts; XS too.
    env.set(
        "delivery.auto_merge_tiers",
        serde_json::json!({"high": ["src/store/**"], "low": ["src/ui/**"], "default": "low"}),
    )
    .await;
    let task = env
        .small_as(&lead, Caller::Human, TaskSize::Xs, &["src/ui/needs.rs"])
        .await;
    let (_, _, state) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
    assert!(matches!(state, PlanAutoState::Pending { .. }), "{state:?}");
});

// Only declared paths decide: negated migration and setting words pass, and a literal file
// is high risk only when a high glob matches it, not merely overlaps it.
store_matrix!(
    plan_auto_gates_literal_paths_and_negated_words,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.auto("15m").await;
        env.set(
            "delivery.auto_merge_tiers",
            serde_json::json!({"high": ["**/*secret*"], "low": [], "default": "high"}),
        )
        .await;
        let lead = env.session("mac").await;
        let plan_text = "No migration; no new query, setting or migration.";
        let task = env.small(&lead, &["docs/web-ui.md"]).await;
        let (_, _, state) = env.submit(&lead, &task, plan_text, None).await;
        assert!(matches!(state, PlanAutoState::Pending { .. }), "{state:?}");
        let task = env.small(&lead, &["docs/secrets.md"]).await;
        let (_, msg, state) = env.submit(&lead, &task, plan_text, None).await;
        let reasons = manual(&state);
        assert!(has(&reasons, "high-risk"), "{reasons:?}");
        assert!(env.job(&msg).await.is_none());
    }
);

store_matrix!(
    plan_auto_gates_dotted_directories_against_wildcard_high_paths,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.auto("15m").await;
        env.set(
            "delivery.auto_merge_tiers",
            serde_json::json!({
                "high": ["vendor.v1/**/*secret*"],
                "low": ["vendor.v1/**"],
                "default": "high"
            }),
        )
        .await;
        let lead = env.session("mac").await;
        let task = env.small(&lead, &["vendor.v1"]).await;
        let (_, message, state) = env
            .submit(
                &lead,
                &task,
                "Check the vendor package layout.",
                Some("The current package directory needs validation."),
            )
            .await;
        assert!(has(&manual(&state), "high-risk"), "{state:?}");
        assert!(env.job(&message).await.is_none());
    }
);

store_matrix!(plan_auto_gates_unrequested_plan_is_queued, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    env.auto("15m").await;
    let lead = env.session("mac").await;
    let task = env.small(&lead, &["docs/cli.md"]).await;
    let (_, plan, state) = env.submit(&lead, &task, PLAN, None).await;
    let due = env.clock.now() + Duration::minutes(15);
    assert_eq!(
        state,
        PlanAutoState::Pending {
            due,
            mode: "15m".into()
        }
    );
    let job = env.job(&plan).await.expect("queued without an opt-in");
    assert_eq!((job.state.as_str(), job.next_attempt_at), ("pending", due));
    let ev = env
        .store
        .latest_task_events(&[task.id], TaskEventKind::PlanSubmitted)
        .await
        .unwrap()
        .remove(0);
    let auto = &ev.payload.as_ref().unwrap()["auto"];
    assert_eq!(auto["why"], "Touches only docs/cli.md (docs/**)");
    assert!(
        auto.get("reason").is_none(),
        "the summary is never the reason"
    );
    assert!(matches!(
        env.view(&task).await,
        Some(PlanAutoView::Pending { why, .. }) if why == "Touches only docs/cli.md (docs/**)"
    ));
    // The decision runs the gates again on the same inputs and approves.
    env.clock.advance(Duration::minutes(15));
    assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 1);
    let note = env
        .store
        .latest_task_events(&[task.id], TaskEventKind::PlanApproved)
        .await
        .unwrap()
        .remove(0);
    assert!(
        note.note
            .as_deref()
            .is_some_and(|n| n.contains("docs/cli.md (docs/**)")),
        "{:?}",
        note.note
    );
    assert_eq!(
        note.payload.as_ref().unwrap()["auto"]["why"],
        "Touches only docs/cli.md (docs/**)"
    );
});

store_matrix!(plan_auto_gates_own_agent_task_is_queued, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    env.auto("15m").await;
    let lead = env.session("mac").await;
    // Filed by an agent whose home project is the task's.
    let task = env
        .small_as(&lead, Caller::Agent(&lead), TaskSize::S, &["docs/cli.md"])
        .await;
    assert!(matches!(task.created_by, Actor::Agent(..)));
    let (_, plan, state) = env.submit(&lead, &task, PLAN, None).await;
    assert!(matches!(state, PlanAutoState::Pending { .. }), "{state:?}");
    assert!(env.job(&plan).await.is_some());
    env.clock.advance(Duration::minutes(15));
    assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 1);
    let t = env.task(&task).await;
    assert_eq!(
        (t.status, t.plan_state),
        (TaskStatus::Claimed, PlanState::Approved)
    );
    assert_eq!(env.approvals(&task).await, 1);
});

store_matrix!(
    plan_auto_gates_peer_and_foreign_tasks_stay_manual,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.auto("15m").await;
        let lead = env.session("mac").await;
        let foreign = env.session_in(OTHER, "mini").await;
        let expect = "not filed by the owner or by an agent in its own project";

        // A peer request, raised while the peer works on its own task, approved by the owner.
        let origin = env.gated(project_of(&foreign)).await;
        env.claimed(&foreign, &origin).await;
        let asked = env
            .svc
            .request(
                &foreign,
                axle::service::tasks::NewRequest {
                    project_id: project_of(&lead),
                    title: "Fix the CLI docs example".into(),
                    body: "The status example is out of date.".into(),
                    eligibility: Default::default(),
                    importance: Default::default(),
                    parent_id: None,
                    priority: Default::default(),
                },
            )
            .await
            .unwrap()
            .task;
        assert!(asked.request_depth > 0);
        assert!(!asked.request_chain.is_empty());
        assert!(asked.request_dedupe_key.is_some());
        let (requested, _) = env
            .svc
            .approve_request(asked.id, asked.version)
            .await
            .unwrap();
        env.claimed(&lead, &requested).await;
        env.svc
            .declare_paths(&lead, requested.id, &["docs/cli.md".to_string()])
            .await
            .unwrap();
        let requested = env.task(&requested).await;

        // A task another project's agent filed here.
        let filed = env
            .small_as(
                &lead,
                Caller::Agent(&foreign),
                TaskSize::S,
                &["docs/cli.md"],
            )
            .await;

        for task in [requested, filed] {
            let (_, msg, state) = env.submit(&lead, &task, PLAN, None).await;
            let reasons = manual(&state);
            assert!(has(&reasons, expect), "{reasons:?}");
            assert!(env.job(&msg).await.is_none(), "nothing queued");
            let ev = env
                .store
                .latest_task_events(&[task.id], TaskEventKind::PlanSubmitted)
                .await
                .unwrap()
                .remove(0);
            let codes = ev.payload.as_ref().unwrap()["auto"]["codes"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            assert!(codes.contains("not_owner_task"), "{codes}");
        }
    }
);

store_matrix!(
    plan_auto_races_never_early_once_and_after_restart,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        env.auto("5m").await;
        let lead = env.session("mac").await;
        let task = env.small(&lead, &["docs/cli.md"]).await;
        let (_, plan, _) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
        env.clock
            .advance(Duration::minutes(5) - Duration::seconds(1));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0, "never early");
        assert_eq!(env.task(&task).await.status, TaskStatus::Planning);

        // A restart: a new service on the same database keeps the original deadline.
        let restarted = Arc::new(TaskService::new(
            store.clone(),
            env.clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        env.clock.advance(Duration::seconds(1));
        // Two workers at once: exactly one approves.
        let (a, b) = tokio::join!(env.svc.tick_plan_auto(), restarted.tick_plan_auto());
        assert_eq!(a.unwrap() + b.unwrap(), 1);
        let t = env.task(&task).await;
        assert_eq!(
            (t.status, t.plan_state),
            (TaskStatus::Claimed, PlanState::Approved)
        );
        assert_eq!(t.owner_session_id, Some(lead.session.id));
        assert!(t.lease_expires_at.is_some_and(|l| l > env.clock.now()));
        assert_eq!(env.approvals(&task).await, 1);
        let approved = env
            .store
            .latest_task_events(&[task.id], TaskEventKind::PlanApproved)
            .await
            .unwrap()
            .remove(0);
        assert!(approved.note_by_axle(), "the audit is Axle's");
        assert_eq!(approved.payload.as_ref().unwrap()["auto"]["mode"], "5m");
        let told = env.inbox_of(&lead).await;
        assert_eq!(
            told.iter()
                .filter(|m| m.body.contains("Axle auto-approved"))
                .count(),
            1,
            "the builder gets one approval message"
        );
        env.clock.advance(Duration::minutes(5));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0, "approves once");
        assert_eq!(env.job(&plan).await.unwrap().state, "done");
        // A Stop after the approval explains the outcome.
        assert_eq!(
            env.svc.stop_plan_auto(task.id, plan.id).await.unwrap(),
            PlanAutoStop::AlreadyApproved
        );
    }
);

store_matrix!(plan_auto_races_expired_lease_is_recovered, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    env.auto("5m").await;
    let lead = env.session("mac").await;
    let task = env.small(&lead, &["docs/cli.md"]).await;
    let (_, plan, _) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
    env.clock.advance(Duration::minutes(5));
    // A worker claims the job and dies before deciding.
    let held = env
        .store
        .claim_effects_of_kind(
            axle::service::plan_auto::KIND,
            axle::store::EffectClaim {
                now: env.clock.now(),
                lease: axle::service::plan_auto::LEASE,
                limit: 10,
            },
        )
        .await
        .unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(
        env.svc.tick_plan_auto().await.unwrap(),
        0,
        "the lease is live"
    );
    env.clock.advance(axle::service::plan_auto::LEASE);
    assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 1, "recovered");
    assert_eq!(env.approvals(&task).await, 1);
    assert_eq!(env.job(&plan).await.unwrap().state, "done");
});

store_matrix!(
    plan_auto_races_stop_and_manual_decisions_win,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.auto("15m").await;
        let lead = env.session("mac").await;

        // Stop before the deadline: the plan stays submitted, and a retry never rearms it.
        let task = env.small(&lead, &["docs/cli.md"]).await;
        let (_, plan, _) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
        assert_eq!(
            env.svc.stop_plan_auto(task.id, plan.id).await.unwrap(),
            PlanAutoStop::Stopped
        );
        assert_eq!(
            env.svc.stop_plan_auto(task.id, plan.id).await.unwrap(),
            PlanAutoStop::NothingPending,
            "a second Stop is harmless"
        );
        let other = env.small(&lead, &["docs/cli.md"]).await;
        assert_eq!(
            env.svc.stop_plan_auto(other.id, plan.id).await.unwrap(),
            PlanAutoStop::NothingPending,
            "a Stop names its own task's plan"
        );
        assert_eq!(env.view(&task).await, Some(PlanAutoView::Stopped));
        let job = env.job(&plan).await.unwrap();
        assert!(
            !env.store
                .retry_dead_effect(job.id, env.clock.now())
                .await
                .unwrap()
        );
        env.clock.advance(Duration::hours(1));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0);
        let t = env.task(&task).await;
        assert_eq!(
            (t.status, t.plan_state),
            (TaskStatus::Planning, PlanState::Submitted)
        );
        // Manual review is still there.
        env.svc.approve_plan(task.id, plan.id).await.unwrap();
        assert_eq!(env.approvals(&task).await, 1);

        // A manual approval, a request for changes or a cancellation committed first wins.
        for decision in ["approve", "changes", "cancel"] {
            let task = env.small(&lead, &["docs/cli.md"]).await;
            let (_, plan, _) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
            match decision {
                "approve" => {
                    env.svc.approve_plan(task.id, plan.id).await.unwrap();
                }
                "changes" => {
                    env.svc
                        .request_plan_changes(task.id, plan.id, "shorter")
                        .await
                        .unwrap();
                }
                _ => {
                    env.svc.cancel(Caller::Human, task.id).await.unwrap();
                }
            }
            env.clock.advance(Duration::minutes(15));
            assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0, "{decision}");
            assert_eq!(
                env.approvals(&task).await,
                usize::from(decision == "approve"),
                "{decision}"
            );
            assert_eq!(
                env.job(&plan).await.unwrap().state,
                "cancelled",
                "{decision}"
            );
        }
    }
);

store_matrix!(
    plan_auto_races_replacement_and_changed_gates,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.auto("15m").await;
        let lead = env.session("mac").await;

        // A replacement gets its own fresh window and notice; the old job never approves it.
        let task = env.small(&lead, &["docs/cli.md"]).await;
        let (_, first, _) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
        env.clock.advance(Duration::minutes(10));
        let (_, second, state) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
        let due = env.clock.now() + Duration::minutes(15);
        assert!(matches!(state, PlanAutoState::Pending { due: d, .. } if d == due));
        assert_eq!(
            env.svc.stop_plan_auto(task.id, first.id).await.unwrap(),
            PlanAutoStop::NothingPending,
            "a stale Stop leaves the new plan alone"
        );
        env.clock.advance(Duration::minutes(5));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0);
        assert_eq!(env.job(&first).await.unwrap().state, "cancelled");
        assert_eq!(env.job(&second).await.unwrap().state, "pending");
        env.clock.advance(Duration::minutes(10));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 1);
        assert_eq!(env.approvals(&task).await, 1);

        // A gate that fails at the deadline leaves it manual; clearing it later rearms nothing.
        let task = env.small(&lead, &["docs/cli.md"]).await;
        let (_, plan, _) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
        let question = env.ask(&lead, &task, "Which wording do you prefer?").await;
        env.clock.advance(Duration::minutes(15));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0);
        assert!(matches!(
            env.view(&task).await,
            Some(PlanAutoView::Manual(r)) if has(&r, "open question")
        ));
        env.store
            .ack_messages(
                axle::store::Recipient::Human,
                &[question.id],
                env.clock.now(),
            )
            .await
            .unwrap();
        env.clock.advance(Duration::minutes(15));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0, "never rearmed");
        assert_eq!(env.job(&plan).await.unwrap().state, "cancelled");

        // A changed timing setting leaves it manual too.
        let task = env.small(&lead, &["docs/cli.md"]).await;
        env.submit(&lead, &task, PLAN, Some(REASON)).await;
        env.set("work.plan_auto_approve", serde_json::json!("1h"))
            .await;
        env.clock.advance(Duration::hours(1));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0);
        assert!(matches!(
            env.view(&task).await,
            Some(PlanAutoView::Manual(r)) if has(&r, "setting changed")
        ));
        // So does a bigger size (the task changed after submission).
        let task = env.small(&lead, &["docs/cli.md"]).await;
        env.submit(&lead, &task, PLAN, Some(REASON)).await;
        axle::service::sizing::SizingService::new(env.store.clone(), env.clock.clone())
            .revise_estimate(Caller::Human, task.id, TaskSize::L, "bigger")
            .await
            .unwrap();
        env.clock.advance(Duration::hours(1));
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0);
        assert_eq!(env.task(&task).await.status, TaskStatus::Planning);
    }
);

store_matrix!(
    plan_auto_races_exhausted_retries_stay_manual,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.auto("5m").await;
        let lead = env.session("mac").await;
        let task = env.small(&lead, &["docs/cli.md"]).await;
        let (_, plan, _) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
        env.clock.advance(Duration::minutes(5));
        // Workers that die every time use up the attempts.
        for _ in 0..axle::service::plan_auto::MAX_ATTEMPTS {
            env.store
                .claim_effects_of_kind(
                    axle::service::plan_auto::KIND,
                    axle::store::EffectClaim {
                        now: env.clock.now(),
                        lease: axle::service::plan_auto::LEASE,
                        limit: 10,
                    },
                )
                .await
                .unwrap();
            env.clock.advance(axle::service::plan_auto::LEASE);
        }
        assert_eq!(env.svc.tick_plan_auto().await.unwrap(), 0);
        let job = env.job(&plan).await.unwrap();
        assert_eq!(job.state, "dead");
        assert!(matches!(
            env.view(&task).await,
            Some(PlanAutoView::Manual(_))
        ));
        assert!(
            !env.store
                .retry_dead_effect(job.id, env.clock.now())
                .await
                .unwrap(),
            "an Effects retry never rearms a plan decision"
        );
        let t = env.task(&task).await;
        assert_eq!(
            (t.status, t.plan_state),
            (TaskStatus::Planning, PlanState::Submitted)
        );
    }
);

store_matrix!(
    plan_auto_races_config_file_change_mid_decision,
    |store: Arc<dyn Store>| async move {
        use crate::common::pausing_store::PausingStore;
        let paused = PausingStore::new(store);
        let env = Env::new(paused.clone());
        env.auto("5m").await;
        let lead = env.session("mac").await;
        let task = env.small(&lead, &["docs/cli.md"]).await;
        let (_, plan, _) = env.submit(&lead, &task, PLAN, Some(REASON)).await;
        env.clock.advance(Duration::minutes(5));
        // The decision has read the gates; an owner-approved config file lands before it commits.
        let mut hold = paused.pause_at("approve_plan_auto");
        let svc = env.svc.clone();
        let tick = tokio::spawn(async move { svc.tick_plan_auto().await });
        hold.reached().await;
        env.clock.advance(Duration::seconds(1));
        env.store
            .put_config_snapshot(&axle::store::ConfigSnapshotWrite {
                id: uuid::Uuid::now_v7(),
                project_id: None,
                source_id: None,
                commit_sha: "abc123".into(),
                path: ".axle/settings.toml".into(),
                blob_sha: None,
                parsed_json: Some(serde_json::json!({})),
                errors: serde_json::json!([]),
                state: "applied".into(),
                created_at: env.clock.now(),
            })
            .await
            .unwrap();
        hold.resume();
        assert_eq!(
            tick.await.unwrap().unwrap(),
            0,
            "the stale policy never approves"
        );
        let t = env.task(&task).await;
        assert_eq!(
            (t.status, t.plan_state),
            (TaskStatus::Planning, PlanState::Submitted)
        );
        assert_eq!(env.approvals(&task).await, 0);
        assert_ne!(env.job(&plan).await.unwrap().state, "done");
    }
);

// ------------------------------------------------------------ reprioritize orders

use axle::domain::Priority;
use axle::service::rank::{self, OrderItem};

fn item(id: &Task, priority: Option<Priority>, reason: &str) -> OrderItem {
    OrderItem {
        id: id.id,
        priority,
        reason: reason.into(),
    }
}

/// A human task in `project`, open or parked, a minute after the one before.
async fn plain(env: &Env, project: ProjectId, title: &str, backlog: bool) -> Task {
    env.clock.advance(Duration::minutes(1));
    env.svc
        .create(
            Caller::Human,
            NewTask {
                project_id: project,
                title: title.into(),
                body: "work".into(),
                backlog,
                ..NewTask::default()
            },
        )
        .await
        .unwrap()
}

/// The planning task held by `lead`, and the order plan `order` submitted on it.
async fn order_plan(
    env: &Env,
    lead: &Resolved,
    carrier: &Task,
    order: Vec<OrderItem>,
) -> Result<axle::domain::Message, TaskError> {
    env.svc
        .propose_plan_auto(
            lead,
            carrier.id,
            "Most valuable first.".into(),
            None,
            Some("claude-opus".into()),
            Vec::new(),
            None,
            order,
        )
        .await
        .map(|p| p.into_plan().unwrap().1)
}

async fn queue_ids(env: &Env, project: ProjectId) -> Vec<axle::domain::TaskId> {
    rank::queue(&*env.store, Some(project))
        .await
        .unwrap()
        .into_iter()
        .flat_map(|g| g.picks.into_iter().map(|p| p.task.id))
        .collect()
}

async fn order_applied(env: &Env, carrier: &Task) -> Vec<axle::domain::TaskEvent> {
    env.store
        .task_events(carrier.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == TaskEventKind::OrderApplied)
        .collect()
}

store_matrix!(
    an_order_proposal_is_validated,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let lead = env.session("mac").await;
        let project = project_of(&lead);
        let elsewhere = project_of(&env.session_in(OTHER, "mac").await);
        let carrier = env.gated(project).await;
        env.claimed(&lead, &carrier).await;
        let a = plain(&env, project, "a", false).await;
        let b = plain(&env, project, "b", false).await;
        let hot = plain(&env, project, "hot", false).await;
        env.svc
            .set_priority(Caller::Human, hot.id, Priority::Urgent)
            .await
            .unwrap();
        let foreign = plain(&env, elsewhere, "foreign", false).await;

        for bad in [
            vec![item(&a, None, "first"), item(&foreign, None, "not ours")],
            vec![item(&a, Some(Priority::Urgent), "now")],
            vec![item(&hot, Some(Priority::High), "calm down")],
            vec![item(&a, None, "first"), item(&a, None, "again")],
            vec![item(&a, None, "two\nlines")],
            vec![item(&a, None, &"x".repeat(241))],
            vec![item(&carrier, None, "not open")],
            // The Queue orders by priority first: a raised task may not follow a lower one.
            vec![
                item(&a, None, "normal"),
                item(&b, Some(Priority::High), "high"),
            ],
        ] {
            let e = order_plan(&env, &lead, &carrier, bad).await.unwrap_err();
            assert!(matches!(e, TaskError::InvalidOrder(_)), "{e:?}");
        }
        // A reorder never goes with auto_ok.
        let e = env
            .svc
            .propose_plan_auto(
                &lead,
                carrier.id,
                "plan".into(),
                None,
                None,
                Vec::new(),
                Some("low risk".into()),
                vec![item(&a, None, "first")],
            )
            .await
            .unwrap_err();
        assert!(matches!(e, TaskError::InvalidOrder(_)), "{e:?}");
        assert!(
            !env.kinds(&carrier)
                .await
                .contains(&TaskEventKind::PlanSubmitted),
            "nothing stored"
        );

        let before: Vec<Task> = env.store.get_tasks(&[a.id, b.id, hot.id]).await.unwrap();
        order_plan(
            &env,
            &lead,
            &carrier,
            vec![
                item(&hot, None, "on fire"),
                item(&b, Some(Priority::High), "unblocks the release"),
                item(&a, None, "can wait"),
            ],
        )
        .await
        .unwrap();
        let events = env.store.task_events(carrier.id).await.unwrap();
        let submitted = events
            .iter()
            .rev()
            .find(|e| e.kind == TaskEventKind::PlanSubmitted)
            .unwrap();
        let order = &submitted.payload.as_ref().unwrap()["order"];
        assert_eq!(order.as_array().unwrap().len(), 3);
        assert_eq!(order[1]["id"], b.id.to_string());
        assert_eq!(order[1]["priority"], "high");
        assert_eq!(order[1]["group"], "queue");
        let after: Vec<Task> = env.store.get_tasks(&[a.id, b.id, hot.id]).await.unwrap();
        for (x, y) in before.iter().zip(&after) {
            assert_eq!((x.id, x.priority, &x.rank), (y.id, y.priority, &y.rank));
        }
    }
);

store_matrix!(approving_an_order_plan_applies_it, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let project = project_of(&lead);
    let carrier = env.gated(project).await;
    env.claimed(&lead, &carrier).await;
    let a = plain(&env, project, "a", false).await;
    let b = plain(&env, project, "b", false).await;
    let c = plain(&env, project, "c", false).await;
    assert_eq!(queue_ids(&env, project).await, [a.id, b.id, c.id]);
    let before: Vec<Task> = env.store.get_tasks(&[a.id, b.id, c.id]).await.unwrap();
    let a_events = env.store.task_events(a.id).await.unwrap();
    let plan = order_plan(
        &env,
        &lead,
        &carrier,
        vec![
            item(&c, Some(Priority::High), "the customer waits on it"),
            item(&b, None, "small"),
            item(&a, None, "can wait"),
        ],
    )
    .await
    .unwrap();

    let t = env.svc.approve_plan(carrier.id, plan.id).await.unwrap();
    assert_eq!(t.status, TaskStatus::Claimed);
    let c_now = env.task(&c).await;
    assert_eq!(c_now.priority, Priority::High);
    let changes: Vec<_> = env
        .store
        .task_events(c.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == TaskEventKind::PriorityChanged)
        .collect();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].actor, Actor::Human);
    assert_eq!(
        changes[0].payload.as_ref().unwrap()["previous_priority"],
        "normal"
    );
    assert_eq!(queue_ids(&env, project).await, [c.id, b.id, a.id]);
    let after: Vec<Task> = env.store.get_tasks(&[a.id, b.id, c.id]).await.unwrap();
    for (x, y) in before.iter().zip(&after) {
        assert_eq!((x.id, x.created_at), (y.id, y.created_at));
    }
    assert_eq!(env.store.task_events(a.id).await.unwrap(), a_events);
    let applied = order_applied(&env, &carrier).await;
    assert_eq!(applied.len(), 1);
    let p = applied[0].payload.as_ref().unwrap();
    assert_eq!(p["applied"].as_array().unwrap().len(), 3);
    assert_eq!(p["applied"][0]["priority"]["from"], "normal");
    assert_eq!(p["applied"][0]["priority"]["to"], "high");
    assert!(p["skipped"].as_array().unwrap().is_empty());
    assert!(env.inbox_of(&lead).await.iter().any(|m| {
        m.body
            .contains("Axle applied the order; call task_complete")
    }));
    // Completing finds the order applied and does not apply it again.
    env.svc
        .complete(&lead, carrier.id, Completion::default())
        .await
        .unwrap();
    assert_eq!(order_applied(&env, &carrier).await.len(), 1);
});

store_matrix!(an_applied_order_skips_tasks_no_longer_open, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let worker = env.session("linux").await;
    let project = project_of(&lead);
    let carrier = env.gated(project).await;
    env.claimed(&lead, &carrier).await;
    let a = plain(&env, project, "a", false).await;
    let b = plain(&env, project, "b", false).await;
    let c = plain(&env, project, "c", false).await;
    let plan = order_plan(
        &env,
        &lead,
        &carrier,
        vec![
            item(&a, Some(Priority::High), "first"),
            item(&b, None, "second"),
            item(&c, Some(Priority::Low), "third"),
        ],
    )
    .await
    .unwrap();
    env.claimed(&worker, &b).await;
    env.svc
        .set_priority(Caller::Human, c.id, Priority::Urgent)
        .await
        .unwrap();

    env.svc.approve_plan(carrier.id, plan.id).await.unwrap();
    assert_eq!(env.task(&a).await.priority, Priority::High);
    assert_eq!(
        env.task(&c).await.priority,
        Priority::Urgent,
        "urgent stands"
    );
    assert_eq!(env.task(&b).await.status, TaskStatus::Claimed);
    let applied = order_applied(&env, &carrier).await;
    assert_eq!(applied.len(), 1);
    let p = applied[0].payload.as_ref().unwrap();
    let skipped: Vec<String> = p["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(skipped, [b.id.to_string(), c.id.to_string()]);
    assert_eq!(p["applied"].as_array().unwrap().len(), 1);
    assert_eq!(p["applied"][0]["id"], a.id.to_string());
});

store_matrix!(rejecting_an_order_plan_changes_nothing, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let project = project_of(&lead);
    let carrier = env.gated(project).await;
    env.claimed(&lead, &carrier).await;
    let a = plain(&env, project, "a", false).await;
    let b = plain(&env, project, "b", false).await;
    let order = vec![
        item(&b, Some(Priority::High), "first"),
        item(&a, None, "second"),
    ];
    let snapshot = async || env.store.get_tasks(&[a.id, b.id]).await.unwrap();
    let before = snapshot().await;
    let plan = order_plan(&env, &lead, &carrier, order.clone())
        .await
        .unwrap();
    env.svc
        .request_plan_changes(carrier.id, plan.id, "keep a first")
        .await
        .unwrap();
    assert_eq!(snapshot().await, before);
    assert!(order_applied(&env, &carrier).await.is_empty());

    order_plan(&env, &lead, &carrier, order).await.unwrap();
    env.svc.cancel(Caller::Human, carrier.id).await.unwrap();
    assert_eq!(snapshot().await, before);
    assert!(order_applied(&env, &carrier).await.is_empty());
    assert_eq!(queue_ids(&env, project).await, [a.id, b.id]);
});

store_matrix!(
    an_approved_backlog_order_reranks_the_backlog,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let lead = env.session("mac").await;
        let project = project_of(&lead);
        let carrier = env.gated(project).await;
        env.claimed(&lead, &carrier).await;
        let p1 = plain(&env, project, "p1", true).await;
        let p2 = plain(&env, project, "p2", true).await;
        let p3 = plain(&env, project, "p3", true).await;
        let open = plain(&env, project, "open", false).await;
        let plan = order_plan(
            &env,
            &lead,
            &carrier,
            vec![
                item(&p3, Some(Priority::High), "most asked for"),
                item(&p2, None, "next"),
            ],
        )
        .await
        .unwrap();
        env.svc.approve_plan(carrier.id, plan.id).await.unwrap();
        let mut backlog = env.store.get_tasks(&[p1.id, p2.id, p3.id]).await.unwrap();
        rank::backlog_order(&mut backlog);
        // Left out, p1 follows the named ones.
        assert_eq!(
            backlog.iter().map(|t| t.id).collect::<Vec<_>>(),
            [p3.id, p2.id, p1.id]
        );
        let prio = |t: &Task| backlog.iter().find(|x| x.id == t.id).unwrap().priority;
        assert_eq!(prio(&p3), Priority::High);
        assert_eq!(prio(&p2), Priority::Normal);
        assert_eq!(prio(&p1), Priority::Normal);
        // The Queue was not part of the order.
        assert_eq!(env.task(&open).await.rank, None);
    }
);

store_matrix!(an_order_plan_stays_manual_under_plan_auto, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    env.set("work.plan_low", serde_json::json!(["docs/**"]))
        .await;
    env.auto("5m").await;
    let lead = env.session("mac").await;
    let project = project_of(&lead);
    // Otherwise eligible: small, owner-filed, only low-risk paths.
    let carrier = env.small(&lead, &["docs/cli.md"]).await;
    let a = plain(&env, project, "a", false).await;
    let b = plain(&env, project, "b", false).await;
    let proposed = env
        .svc
        .propose_plan_auto(
            &lead,
            carrier.id,
            PLAN.into(),
            None,
            None,
            Vec::new(),
            None,
            vec![item(&b, None, "first"), item(&a, None, "second")],
        )
        .await
        .unwrap();
    let (_, plan, state) = proposed.into_plan().unwrap();
    match state {
        PlanAutoState::Manual(reasons) => assert!(
            reasons
                .iter()
                .any(|r| r == "A reorder always needs the owner."),
            "{reasons:?}"
        ),
        other => panic!("expected manual, got {other:?}"),
    }
    assert!(env.job(&plan).await.is_none(), "nothing queued");
    env.clock.advance(Duration::hours(2));
    env.svc.tick_plan_auto().await.unwrap();
    assert_eq!(env.task(&carrier).await.plan_state, PlanState::Submitted);
});

use crate::common::pausing_store::PausingStore;

/// The target ranks the approval of `carrier`'s order recorded, by task.
async fn target_ranks(env: &Env, carrier: &Task) -> std::collections::HashMap<String, String> {
    let approved = env
        .store
        .latest_task_events(&[carrier.id], TaskEventKind::PlanApproved)
        .await
        .unwrap();
    approved[0].payload.as_ref().unwrap()["order_target"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["id"].as_str().unwrap().to_string(),
                t["rank"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Three open tasks and an order plan moving C to the top, raised to high.
async fn three_and_an_order(
    env: &Env,
    lead: &Resolved,
) -> (Task, axle::domain::Message, [Task; 3]) {
    let project = project_of(lead);
    let carrier = env.gated(project).await;
    env.claimed(lead, &carrier).await;
    let a = plain(env, project, "a", false).await;
    let b = plain(env, project, "b", false).await;
    let c = plain(env, project, "c", false).await;
    let plan = order_plan(
        env,
        lead,
        &carrier,
        vec![
            item(&c, Some(Priority::High), "first"),
            item(&b, None, "second"),
            item(&a, None, "third"),
        ],
    )
    .await
    .unwrap();
    (carrier, plan, [a, b, c])
}

/// After a failed write the order is not marked applied; completing applies the same target
/// again, and the result is that of a clean apply.
async fn retry_converges(failing: &'static str, store: Arc<dyn Store>) {
    let paused = PausingStore::new(store);
    let env = Env::new(paused.clone());
    let lead = env.session("mac").await;
    let project = project_of(&lead);
    let (carrier, plan, [a, b, c]) = three_and_an_order(&env, &lead).await;

    paused.fail_once(failing);
    env.svc.approve_plan(carrier.id, plan.id).await.unwrap();
    assert!(
        order_applied(&env, &carrier).await.is_empty(),
        "{failing}: not marked applied"
    );

    env.svc
        .complete(&lead, carrier.id, Completion::default())
        .await
        .unwrap();
    assert_eq!(order_applied(&env, &carrier).await.len(), 1, "{failing}");
    assert_eq!(
        queue_ids(&env, project).await,
        [c.id, b.id, a.id],
        "{failing}"
    );
    assert_eq!(env.task(&c).await.priority, Priority::High);
    let changes = env
        .store
        .task_events(c.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == TaskEventKind::PriorityChanged)
        .count();
    assert_eq!(changes, 1, "{failing}: the priority is set once");
    let target = target_ranks(&env, &carrier).await;
    for t in [&a, &b, &c] {
        assert_eq!(
            env.task(t).await.rank.as_deref(),
            target.get(&t.id.to_string()).map(String::as_str),
            "{failing}: the target rank"
        );
    }
}

store_matrix!(
    a_failed_rank_write_is_applied_again_on_completion,
    |store: Arc<dyn Store>| async move {
        retry_converges("set_task_ranks", store).await;
    }
);

store_matrix!(
    a_failed_priority_write_is_applied_again_on_completion,
    |store: Arc<dyn Store>| async move {
        retry_converges("set_task_priority", store).await;
    }
);

store_matrix!(
    a_task_made_urgent_during_the_apply_keeps_urgent,
    |store: Arc<dyn Store>| async move {
        let paused = PausingStore::new(store);
        let env = Env::new(paused.clone());
        let lead = env.session("mac").await;
        let (carrier, plan, [_a, _b, c]) = three_and_an_order(&env, &lead).await;

        // The order's priority write is held after the apply read C as normal; meanwhile the
        // human makes C urgent.
        let mut hold = paused.pause_at("set_task_priority");
        let svc = env.svc.clone();
        let carrier_id = carrier.id;
        let approving = tokio::spawn(async move { svc.approve_plan(carrier_id, plan.id).await });
        hold.reached().await;
        env.svc
            .set_priority(Caller::Human, c.id, Priority::Urgent)
            .await
            .unwrap();
        hold.resume();
        approving.await.unwrap().unwrap();

        assert_eq!(
            env.task(&c).await.priority,
            Priority::Urgent,
            "urgent stands"
        );
        let applied = order_applied(&env, &carrier).await;
        assert_eq!(applied.len(), 1);
        let skipped = &applied[0].payload.as_ref().unwrap()["skipped"];
        assert_eq!(skipped, &serde_json::json!([c.id]));
    }
);

store_matrix!(a_queue_order_follows_dependency_bands, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let project = project_of(&lead);
    let carrier = env.gated(project).await;
    env.claimed(&lead, &carrier).await;
    let blocker = plain(&env, project, "blocker", false).await;
    let free = plain(&env, project, "free", false).await;
    env.svc
        .create(
            Caller::Human,
            NewTask {
                project_id: project,
                title: "waits".into(),
                body: "work".into(),
                blocked_by: vec![blocker.id],
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    // Same priority: the task others wait on comes first in the Queue, so it must here.
    let e = order_plan(
        &env,
        &lead,
        &carrier,
        vec![item(&free, None, "first"), item(&blocker, None, "second")],
    )
    .await
    .unwrap_err();
    assert!(matches!(e, TaskError::InvalidOrder(_)), "{e:?}");
    order_plan(
        &env,
        &lead,
        &carrier,
        vec![
            item(&blocker, None, "unblocks one"),
            item(&free, None, "then"),
        ],
    )
    .await
    .unwrap();
});
