//! Per-session turn state, guarded wake reservations and the wake queue.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, Address, Eligibility, Importance, Message, MessageId, MessageKind, PlanState, ProjectId,
    SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus, TurnState, WakeChannel,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::store::{
    BlockWrite, ClaimRequest, Claimant, LeaseUpdate, Reservation, Store, TaskInsert,
    TransitionRequest,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const SETUP: OffsetDateTime = datetime!(2026-11-28 8:50 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

/// A session of the agent `(PROJECT, host, claude-code)`, created at `SETUP`.
async fn session_on(store: &Arc<dyn Store>, host: &str) -> Resolved {
    IdentityService::resolve(
        &**store,
        &TestClock::new(SETUP),
        IdentityInput {
            project_key: Some(PROJECT.into()),
            host: host.into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap()
}

async fn session(store: &Arc<dyn Store>) -> Resolved {
    session_on(store, "host").await
}

fn turn_reminder_message(session: SessionId, project: ProjectId, at: OffsetDateTime) -> Message {
    Message {
        id: MessageId::new(),
        project_id: Some(project),
        from: Actor::Human,
        to: Address::Session(session),
        subject: Some("Autonomy: record task progress".into()),
        body: "Post a milestone or block with `waiting_on`.".into(),
        importance: Importance::Normal,
        task_id: None,
        reply_to: None,
        created_at: at,
        kind: MessageKind::System,
        options: Vec::new(),
    }
}

/// Makes `s` wakeable, idle since `idle_at` and heartbeating at `beat_at`.
async fn idle(
    store: &Arc<dyn Store>,
    s: SessionId,
    idle_at: OffsetDateTime,
    beat_at: OffsetDateTime,
) {
    store
        .report_turn(
            s,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            idle_at,
        )
        .await
        .unwrap();
    store.touch_heartbeat(s, beat_at).await.unwrap();
}

/// A reservation of `session` at `now` with the spec's windows (live 90 s, idle 5 s,
/// reserved for 2 minutes).
fn reservation(session: SessionId, task: Option<TaskId>, now: OffsetDateTime) -> Reservation {
    Reservation {
        session,
        task,
        now,
        until: now + Duration::minutes(2),
        live_since: now - Duration::seconds(90),
        idle_before: now - Duration::seconds(5),
        new_job: true,
        claim_cap: 1,
        allow_unsanctioned: false,
    }
}

fn task_in(project: ProjectId, title: &str, sanctioned: bool) -> Task {
    Task {
        id: TaskId::new(),
        project_id: project,
        parent_id: None,
        title: title.into(),
        body: String::new(),
        status: TaskStatus::Open,
        owner_session_id: None,
        owner_agent_id: None,
        lease_expires_at: None,
        lease_epoch: 0,
        lease_ttl: None,
        eligibility: Eligibility::default(),
        created_by: Actor::Human,
        created_at: SETUP,
        updated_at: SETUP,
        done_at: None,
        acked_at: None,
        version: 0,
        expected_prs: None,
        requires_plan: false,
        plan_state: PlanState::None,
        sanctioned,
        request_depth: 0,
        origin_task_id: None,
        request_chain: Vec::new(),
        request_dedupe_key: None,
        rank: None,
        plan_only: false,
        docs: Vec::new(),
        priority: axle::domain::Priority::Normal,
        size: axle::store::TaskSize::default(),
        requirements: axle::store::TaskRequirements::default(),
        delivery_stage: None,
        block: None,
    }
}

async fn insert(store: &Arc<dyn Store>, project: ProjectId, title: &str, sanctioned: bool) -> Task {
    insert_row(store, task_in(project, title, sanctioned)).await
}

async fn insert_row(store: &Arc<dyn Store>, task: Task) -> Task {
    insert_row_with_projects(store, task, &[]).await
}

async fn insert_row_with_projects(store: &Arc<dyn Store>, task: Task, extra: &[ProjectId]) -> Task {
    let event = TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task.id,
        at: task.created_at,
        actor: task.created_by,
        kind: TaskEventKind::Created,
        note: None,
        payload: None,
    };
    let first = Message {
        id: MessageId::new(),
        project_id: Some(task.project_id),
        from: task.created_by,
        to: Address::Task(task.id),
        subject: Some(task.title.clone()),
        body: String::new(),
        importance: Importance::Normal,
        task_id: Some(task.id),
        reply_to: None,
        created_at: task.created_at,
        kind: MessageKind::Message,
        options: Vec::new(),
    };
    assert_eq!(
        store
            .insert_task(&task, extra, None, None, &event, &first, &[])
            .await
            .unwrap(),
        TaskInsert::Inserted {
            sanctioned: task.sanctioned
        }
    );
    task
}

/// Records a `queued` event on an open task at `at`.
async fn queue(store: &Arc<dyn Store>, task: TaskId, at: OffsetDateTime) {
    let req = TransitionRequest {
        end_live_run: false,
        task,
        from: vec![TaskStatus::Open],
        to: None,
        owner: None,
        lease: LeaseUpdate::Keep,
        clear_owner: false,
        now: at,
        token: None,
        event: TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at,
            actor: Actor::Human,
            kind: TaskEventKind::Queued,
            note: None,
            payload: None,
        },
        plan_from: None,
        plan_to: None,
        message: None,
        latest_plan: None,
        archive_plans: false,
        lease_epoch: None,
        version: None,
        sanctioned: None,
        block: None,
        unblock: None,
        plan_only: None,
    };
    assert!(store.transition_task(&req).await.unwrap().is_some());
}

/// `who` claims `task` at `now` with a 15-minute lease.
async fn claim(store: &Arc<dyn Store>, who: &Resolved, task: TaskId, now: OffsetDateTime) {
    let req = ClaimRequest {
        claimant: Claimant {
            agent: who.agent.id,
            session: who.session.id,
            token: who.session.token_id,
            project: who.project.as_ref().map(|p| p.id),
            harness: "claude-code".into(),
            host: who.agent.host.clone(),
        },
        now,
        live_since: now - Duration::seconds(90),
        default_ttl: Duration::minutes(15),
        event_id: uuid::Uuid::now_v7(),
    };
    let attempt = store.claim_task(task, &req).await.unwrap();
    assert!(attempt.claimed.is_some(), "claim of {task} applied");
}

async fn transition_held(
    store: &Arc<dyn Store>,
    who: &Resolved,
    task: TaskId,
    status: TaskStatus,
    now: OffsetDateTime,
) {
    let (kind, block) = if status == TaskStatus::Blocked {
        (
            TaskEventKind::Blocked,
            Some(BlockWrite {
                ask: None,
                options: None,
                question_revision: None,
                question_since: None,
                reason: Some("waiting".into()),
                ..BlockWrite::default()
            }),
        )
    } else {
        (TaskEventKind::Review, None)
    };
    let req = TransitionRequest {
        end_live_run: false,
        task,
        from: vec![TaskStatus::Claimed],
        to: Some(status),
        owner: Some(who.session.id),
        lease: LeaseUpdate::Clear,
        clear_owner: false,
        now,
        token: None,
        event: TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at: now,
            actor: Actor::Agent(who.agent.id, who.session.id),
            kind,
            note: Some("waiting".into()),
            payload: None,
        },
        plan_from: None,
        plan_to: None,
        message: None,
        latest_plan: None,
        archive_plans: false,
        lease_epoch: None,
        version: None,
        sanctioned: None,
        block,
        unblock: None,
        plan_only: None,
    };
    assert!(store.transition_task(&req).await.unwrap().is_some());
}

async fn make_planning(store: &Arc<dyn Store>, who: &Resolved, task: TaskId, now: OffsetDateTime) {
    let req = TransitionRequest {
        end_live_run: false,
        task,
        from: vec![TaskStatus::Claimed],
        to: Some(TaskStatus::Planning),
        owner: Some(who.session.id),
        lease: LeaseUpdate::Keep,
        clear_owner: false,
        now,
        token: None,
        event: TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at: now,
            actor: Actor::Agent(who.agent.id, who.session.id),
            kind: TaskEventKind::PlanSubmitted,
            note: None,
            payload: None,
        },
        plan_from: None,
        plan_to: Some(PlanState::Drafting),
        message: None,
        latest_plan: None,
        archive_plans: false,
        lease_epoch: None,
        version: None,
        sanctioned: None,
        block: None,
        unblock: None,
        plan_only: None,
    };
    assert!(store.transition_task(&req).await.unwrap().is_some());
}

store_matrix!(racing_reservers_reserve_a_session_once, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store).await;
    let project = s.project.as_ref().unwrap().id;
    idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
    let mut tasks = Vec::new();
    for i in 0..16 {
        tasks.push(insert(&store, project, &format!("t{i}"), true).await.id);
    }

    let mut racers = Vec::new();
    for task in tasks {
        let store = store.clone();
        let session = s.session.id;
        racers.push(tokio::spawn(async move {
            store
                .reserve_session(&reservation(session, Some(task), T0))
                .await
                .unwrap()
        }));
    }
    let mut won = 0;
    for r in racers {
        if r.await.unwrap() {
            won += 1;
        }
    }
    assert_eq!(won, 1);

    let got = store.get_session(s.session.id).await.unwrap().unwrap();
    assert!(got.wake_task_id.is_some());
    assert_eq!(got.wake_until, Some(T0 + Duration::minutes(2)));
    assert_eq!(got.last_woken_at, Some(T0));
});

store_matrix!(two_sessions_of_one_agent_reserve_apart, |store: Arc<
    dyn Store,
>| async move {
    let s1 = session(&store).await;
    let s2 = session(&store).await;
    assert_eq!(s1.agent.id, s2.agent.id);
    let project = s1.project.as_ref().unwrap().id;
    let t1 = insert(&store, project, "t1", true).await;
    let t2 = insert(&store, project, "t2", true).await;
    for s in [&s1, &s2] {
        idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
    }

    assert!(
        store
            .reserve_session(&reservation(s1.session.id, Some(t1.id), T0))
            .await
            .unwrap()
    );
    assert!(
        store
            .reserve_session(&reservation(s2.session.id, Some(t2.id), T0))
            .await
            .unwrap()
    );
    let got1 = store.get_session(s1.session.id).await.unwrap().unwrap();
    let got2 = store.get_session(s2.session.id).await.unwrap().unwrap();
    assert_eq!(got1.wake_task_id, Some(t1.id));
    assert_eq!(got2.wake_task_id, Some(t2.id));
});

store_matrix!(
    stale_or_unknown_sessions_are_never_reserved,
    |store: Arc<dyn Store>| async move {
        let idle_long = T0 - Duration::minutes(1);

        let stale = session(&store).await;
        idle(
            &store,
            stale.session.id,
            idle_long,
            T0 - Duration::seconds(91),
        )
        .await;

        let unknown = session(&store).await;
        store
            .report_turn(
                unknown.session.id,
                None,
                Some(WakeChannel::ClaudeSocket),
                idle_long,
            )
            .await
            .unwrap();
        store.touch_heartbeat(unknown.session.id, T0).await.unwrap();

        let just_idle = session(&store).await;
        idle(&store, just_idle.session.id, T0 - Duration::seconds(4), T0).await;

        let unreachable = session(&store).await;
        store
            .report_turn(
                unreachable.session.id,
                Some(TurnState::Idle),
                None,
                idle_long,
            )
            .await
            .unwrap();
        store
            .touch_heartbeat(unreachable.session.id, T0)
            .await
            .unwrap();

        let busy = session(&store).await;
        idle(&store, busy.session.id, idle_long, T0).await;
        store
            .report_turn(
                busy.session.id,
                Some(TurnState::Busy),
                None,
                T0 - Duration::seconds(30),
            )
            .await
            .unwrap();

        for s in [&stale, &unknown, &just_idle, &unreachable, &busy] {
            assert!(
                !store
                    .reserve_session(&reservation(s.session.id, None, T0))
                    .await
                    .unwrap()
            );
            let got = store.get_session(s.session.id).await.unwrap().unwrap();
            assert_eq!(got.wake_until, None);
            assert_eq!(got.last_woken_at, None);
        }

        let free = session(&store).await;
        idle(
            &store,
            free.session.id,
            T0 - Duration::seconds(5),
            T0 - Duration::seconds(89),
        )
        .await;
        assert!(
            store
                .reserve_session(&reservation(free.session.id, None, T0))
                .await
                .unwrap()
        );
    }
);

store_matrix!(lease_blocks_new_job_not_own_task, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store).await;
    let project = s.project.as_ref().unwrap().id;
    let held = insert(&store, project, "held", true).await;
    let other = insert(&store, project, "other", true).await;
    claim(&store, &s, held.id, T0 - Duration::minutes(2)).await;
    idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;

    assert!(
        !store
            .reserve_session(&reservation(s.session.id, Some(other.id), T0))
            .await
            .unwrap()
    );
    let own = Reservation {
        new_job: false,
        claim_cap: 1,
        allow_unsanctioned: false,
        ..reservation(s.session.id, Some(held.id), T0)
    };
    assert!(store.reserve_session(&own).await.unwrap());
});

store_matrix!(
    reservation_expires_and_frees,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let project = s.project.as_ref().unwrap().id;
        let t = insert(&store, project, "t", true).await;
        idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
        assert!(
            store
                .reserve_session(&reservation(s.session.id, Some(t.id), T0))
                .await
                .unwrap()
        );

        let later = datetime!(2026-11-28 9:01:59 UTC);
        store.touch_heartbeat(s.session.id, later).await.unwrap();
        assert!(
            !store
                .reserve_session(&reservation(s.session.id, Some(t.id), later))
                .await
                .unwrap(),
            "still reserved"
        );
        assert!(store.expire_reservations(later).await.unwrap().is_empty());

        let at = datetime!(2026-11-28 9:02 UTC);
        assert_eq!(
            store.expire_reservations(at).await.unwrap(),
            vec![(s.session.id, Some(t.id))]
        );
        let got = store.get_session(s.session.id).await.unwrap().unwrap();
        assert_eq!(got.wake_task_id, None);
        assert_eq!(got.wake_until, None);
        assert_eq!(got.last_woken_at, Some(T0));
        assert!(store.expire_reservations(at).await.unwrap().is_empty());

        assert!(
            store
                .reserve_session(&reservation(s.session.id, Some(t.id), at))
                .await
                .unwrap()
        );
    }
);

store_matrix!(busy_report_clears_taskless_reservation, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store).await;
    let id = s.session.id;
    idle(&store, id, T0 - Duration::minutes(1), T0).await;
    assert!(
        store
            .reserve_session(&reservation(id, None, T0))
            .await
            .unwrap()
    );

    // An idle report changes nothing (same state, so `turn_state_at` stays).
    assert_eq!(
        store
            .report_turn(id, Some(TurnState::Idle), None, T0 + Duration::seconds(5))
            .await
            .unwrap(),
        None
    );
    let got = store.get_session(id).await.unwrap().unwrap();
    assert_eq!(got.turn_state_at, Some(T0 - Duration::minutes(1)));
    assert!(got.wake_until.is_some());

    let busy_at = T0 + Duration::seconds(10);
    assert_eq!(
        store
            .report_turn(id, Some(TurnState::Busy), None, busy_at)
            .await
            .unwrap(),
        Some(id)
    );
    let got = store.get_session(id).await.unwrap().unwrap();
    assert_eq!(got.turn_state, TurnState::Busy);
    assert_eq!(got.turn_state_at, Some(busy_at));
    assert_eq!(got.wake_channel, WakeChannel::ClaudeSocket);
    assert_eq!(got.wake_until, None);
    assert_eq!(got.wake_task_id, None);
    assert_eq!(got.last_woken_at, Some(T0));

    // A reservation for a task survives a busy report: the claim clears it.
    let project = s.project.as_ref().unwrap().id;
    let t = insert(&store, project, "t", true).await;
    let later = T0 + Duration::minutes(5);
    idle(&store, id, later - Duration::minutes(1), later).await;
    assert!(
        store
            .reserve_session(&reservation(id, Some(t.id), later))
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .report_turn(
                id,
                Some(TurnState::Busy),
                None,
                later + Duration::seconds(1)
            )
            .await
            .unwrap(),
        None
    );
    let got = store.get_session(id).await.unwrap().unwrap();
    assert_eq!(got.wake_task_id, Some(t.id));
    assert_eq!(store.clear_task_reservations(t.id).await.unwrap(), vec![id]);
    let got = store.get_session(id).await.unwrap().unwrap();
    assert_eq!(got.wake_task_id, None);
    assert_eq!(got.wake_until, None);

    assert!(matches!(
        store
            .report_turn(SessionId::new(), Some(TurnState::Busy), None, later)
            .await,
        Err(axle::store::StoreError::NotFound("session"))
    ));
});

store_matrix!(
    queue_is_fifo_by_queued_event,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let project = s.project.as_ref().unwrap().id;
        let t1 = insert(&store, project, "t1", true).await;
        let t2 = insert(&store, project, "t2", true).await;
        let unsanctioned = insert(&store, project, "not sanctioned", false).await;
        queue(&store, t2.id, T0).await;
        queue(&store, t1.id, T0 + Duration::minutes(1)).await;
        queue(&store, unsanctioned.id, T0 - Duration::minutes(5)).await;
        // Claimed at 8:50 with a 15-minute lease: back in the queue at 9:05.
        let lapsed = insert(&store, project, "lapsed", true).await;
        claim(&store, &s, lapsed.id, SETUP).await;
        let held = insert(&store, project, "held", true).await;
        claim(&store, &s, held.id, T0 + Duration::minutes(9)).await;

        let now = T0 + Duration::minutes(10);
        let ids = |tasks: Vec<Task>| tasks.into_iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(
            ids(store.list_queued(now).await.unwrap()),
            vec![t2.id, t1.id, lapsed.id]
        );
        assert_eq!(
            ids(store.list_queued(T0 + Duration::minutes(2)).await.unwrap()),
            vec![t2.id, t1.id],
            "lease not yet expired"
        );

        let free = session_on(&store, "other-host").await;
        idle(&store, free.session.id, now - Duration::minutes(1), now).await;
        assert!(
            store
                .reserve_session(&reservation(free.session.id, Some(t2.id), now))
                .await
                .unwrap()
        );
        assert_eq!(
            ids(store.list_queued(now).await.unwrap()),
            vec![t1.id, lapsed.id]
        );
        // Once the reservation lapses the task is queued again.
        assert_eq!(
            ids(store.list_queued(now + Duration::minutes(2)).await.unwrap())[0],
            t2.id
        );
        assert_eq!(
            store.clear_task_reservations(t2.id).await.unwrap(),
            vec![free.session.id]
        );
        assert_eq!(
            ids(store.list_queued(now).await.unwrap()),
            vec![t2.id, t1.id, lapsed.id]
        );
    }
);

store_matrix!(wake_candidates_least_recently_woken_first, |store: Arc<
    dyn Store,
>| async move {
    let project_task = |s: &Resolved| s.project.as_ref().unwrap().id;

    // Woken at 8:55 (reserved until 8:57), idle the longest.
    let woken = session_on(&store, "woken").await;
    let at = datetime!(2026-11-28 8:55 UTC);
    idle(&store, woken.session.id, SETUP, at).await;
    assert!(
        store
            .reserve_session(&reservation(woken.session.id, None, at))
            .await
            .unwrap()
    );
    // Never woken: idle since 8:58 and since 8:56.
    let recent = session_on(&store, "recent").await;
    idle(
        &store,
        recent.session.id,
        datetime!(2026-11-28 8:58 UTC),
        T0,
    )
    .await;
    let longer = session_on(&store, "longer").await;
    idle(
        &store,
        longer.session.id,
        datetime!(2026-11-28 8:56 UTC),
        T0,
    )
    .await;
    store.touch_heartbeat(woken.session.id, T0).await.unwrap();

    // Not candidates: reserved now, busy, stale, unreachable.
    let reserved = session_on(&store, "reserved").await;
    idle(&store, reserved.session.id, SETUP, T0).await;
    let t = insert(&store, project_task(&reserved), "t", true).await;
    assert!(
        store
            .reserve_session(&reservation(reserved.session.id, Some(t.id), T0))
            .await
            .unwrap()
    );
    let busy = session_on(&store, "busy").await;
    idle(&store, busy.session.id, SETUP, T0).await;
    store
        .report_turn(
            busy.session.id,
            Some(TurnState::Busy),
            None,
            SETUP + Duration::minutes(1),
        )
        .await
        .unwrap();
    let stale = session_on(&store, "stale").await;
    idle(&store, stale.session.id, SETUP, T0 - Duration::seconds(91)).await;
    let unreachable = session_on(&store, "unreachable").await;
    store
        .report_turn(unreachable.session.id, Some(TurnState::Idle), None, SETUP)
        .await
        .unwrap();
    store
        .touch_heartbeat(unreachable.session.id, T0)
        .await
        .unwrap();

    let got = store
        .wake_candidates(T0 - Duration::seconds(90), T0 - Duration::seconds(5), T0)
        .await
        .unwrap();
    let order: Vec<_> = got.iter().map(|(_, s)| s.id).collect();
    assert_eq!(
        order,
        vec![longer.session.id, recent.session.id, woken.session.id]
    );
    let (agent, _) = &got[0];
    assert_eq!(agent.id, longer.agent.id);
    assert_eq!(agent.host, "longer");
});

/// Cancels the open task `id` through the store.
async fn cancel_task(store: &Arc<dyn Store>, id: TaskId) {
    let req = TransitionRequest {
        end_live_run: false,
        task: id,
        from: vec![TaskStatus::Open],
        to: Some(TaskStatus::Cancelled),
        owner: None,
        lease: LeaseUpdate::Clear,
        clear_owner: true,
        now: T0,
        token: None,
        event: TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: id,
            at: T0,
            actor: Actor::Human,
            kind: TaskEventKind::Cancelled,
            note: None,
            payload: None,
        },
        plan_from: None,
        plan_to: None,
        message: None,
        latest_plan: None,
        archive_plans: false,
        lease_epoch: None,
        version: None,
        sanctioned: None,
        block: None,
        unblock: None,
        plan_only: None,
    };
    assert!(store.transition_task(&req).await.unwrap().is_some());
}

store_matrix!(
    a_new_job_reserves_only_for_a_still_routable_task,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let other = session_on(&store, "other").await;
        let project = s.project.as_ref().unwrap().id;
        idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
        let claimed = insert(&store, project, "claimed meanwhile", true).await;
        claim(&store, &other, claimed.id, T0 - Duration::seconds(30)).await;
        let cancelled = insert(&store, project, "cancelled meanwhile", true).await;
        cancel_task(&store, cancelled.id).await;
        let unsanctioned = insert(&store, project, "not sanctioned", false).await;
        for (task, what) in [
            (claimed.id, "claimed"),
            (cancelled.id, "cancelled"),
            (unsanctioned.id, "unsanctioned"),
        ] {
            assert!(
                !store
                    .reserve_session(&reservation(s.session.id, Some(task), T0))
                    .await
                    .unwrap(),
                "{what} task reserved a session"
            );
        }
        let open = insert(&store, project, "open", true).await;
        assert!(
            store
                .reserve_session(&reservation(s.session.id, Some(open.id), T0))
                .await
                .unwrap()
        );
    }
);

store_matrix!(new_job_reservation_blocks_only_live_claims, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store).await;
    let project = s.project.as_ref().unwrap().id;
    idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;

    for status in [TaskStatus::Blocked, TaskStatus::Review] {
        let held = insert(&store, project, "held without lease", true).await;
        claim(&store, &s, held.id, T0 - Duration::minutes(1)).await;
        transition_held(&store, &s, held.id, status, T0).await;
        let offered = insert(&store, project, "offer", true).await;
        assert!(
            store
                .reserve_session(&reservation(s.session.id, Some(offered.id), T0))
                .await
                .unwrap(),
            "{status:?} task with no lease must not block a new job"
        );
        assert!(
            store
                .clear_session_reservation(s.session.id, Some(offered.id))
                .await
                .unwrap()
        );
    }

    // A plan being drafted is not a build: its live lease does not block a new job.
    let planning = insert(&store, project, "plan with live lease", true).await;
    claim(&store, &s, planning.id, T0 - Duration::minutes(1)).await;
    make_planning(&store, &s, planning.id, T0).await;
    let offered = insert(&store, project, "offer beside a plan", true).await;
    assert!(
        store
            .reserve_session(&reservation(s.session.id, Some(offered.id), T0))
            .await
            .unwrap(),
        "a live planning task must not block a new job"
    );
    assert!(
        store
            .clear_session_reservation(s.session.id, Some(offered.id))
            .await
            .unwrap()
    );

    let held = insert(&store, project, "held with live lease", true).await;
    claim(&store, &s, held.id, T0 - Duration::minutes(1)).await;
    let offered = insert(&store, project, "offer blocked by live lease", true).await;
    assert!(
        !store
            .reserve_session(&reservation(s.session.id, Some(offered.id), T0))
            .await
            .unwrap(),
        "a live claimed task must block a new job"
    );

    let expired_session = session_on(&store, "expired-owner").await;
    idle(
        &store,
        expired_session.session.id,
        T0 - Duration::minutes(1),
        T0,
    )
    .await;
    let expired = insert(&store, project, "held with expired lease", true).await;
    claim(
        &store,
        &expired_session,
        expired.id,
        T0 - Duration::minutes(16),
    )
    .await;
    let offered = insert(&store, project, "offer after lease lapse", true).await;
    assert!(
        store
            .reserve_session(&reservation(
                expired_session.session.id,
                Some(offered.id),
                T0
            ))
            .await
            .unwrap(),
        "an expired claimed lease must not block a new job"
    );
});

// Three plans being drafted leave a session free for a new job even at a claim cap of 1.
store_matrix!(
    a_live_planning_lease_does_not_count_toward_the_claim_cap,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let project = s.project.as_ref().unwrap().id;
        idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
        for title in ["plan 1", "plan 2", "plan 3"] {
            let t = insert(&store, project, title, true).await;
            claim(&store, &s, t.id, T0 - Duration::minutes(1)).await;
            make_planning(&store, &s, t.id, T0).await;
        }
        let offered = insert(&store, project, "offer", true).await;
        assert!(
            store
                .reserve_session(&reservation(s.session.id, Some(offered.id), T0))
                .await
                .unwrap()
        );
    }
);

async fn child_of(store: &Arc<dyn Store>, parent: &Task) -> Task {
    insert_row(
        store,
        Task {
            parent_id: Some(parent.id),
            ..task_in(parent.project_id, "child", true)
        },
    )
    .await
}

async fn delegate_build(store: &Arc<dyn Store>, s: &Resolved, task: TaskId) {
    let call_id = task.to_string();
    let dispatch = store
        .record_delegation(&axle::store::DelegationDispatch {
            session: s.session.id,
            agent: s.agent.id,
            project: s.agent.project_id,
            call_id: Some(&call_id),
            description: "build",
            brief: "",
            model: None,
            subagent_type: None,
            isolation: None,
            task_hints: &[axle::store::TaskHint::Full(task)],
            launch: None,
            now: T0,
        })
        .await
        .unwrap();
    assert_eq!(dispatch.task_id, Some(task));
}

store_matrix!(
    coordinator_parent_idle_does_not_count_without_recent_work,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let project = s.agent.project_id.unwrap();
        let held = insert(&store, project, "parent", true).await;
        let closed = child_of(&store, &held).await;
        cancel_task(&store, closed.id).await;
        let unrelated = insert(&store, project, "unrelated", true).await;
        claim(&store, &s, held.id, T0).await;
        idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
        let offer = reservation(s.session.id, Some(unrelated.id), T0);
        assert!(
            !store.reserve_session(&offer).await.unwrap(),
            "only closed children"
        );
        child_of(&store, &held).await;
        assert!(
            store.reserve_session(&offer).await.unwrap(),
            "unfinished direct child"
        );
    }
);

store_matrix_raw!(
    legacy_push_with_only_an_agent_clock_does_not_consume_a_build_slot,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let s = session(&store).await;
        let project = s.agent.project_id.unwrap();
        let parent = insert(&store, project, "parent", true).await;
        child_of(&store, &parent).await;
        let offer = insert(&store, project, "unrelated", true).await;
        claim(&store, &s, parent.id, T0).await;
        idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
        raw.execute(&format!(
            "UPDATE tasks SET pushed_at = '2026-11-29T09:00:00.000000Z' WHERE id = '{}'",
            parent.id
        ))
        .await;
        assert!(
            store
                .reserve_session(&reservation(s.session.id, Some(offer.id), T0))
                .await
                .unwrap()
        );
    }
);

store_matrix!(
    coordinator_parent_counts_active_delegation_and_recent_push,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let project = s.agent.project_id.unwrap();
        let held = insert(&store, project, "parent", true).await;
        child_of(&store, &held).await;
        let unrelated = insert(&store, project, "unrelated", true).await;
        claim(&store, &s, held.id, T0).await;
        idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
        let offer = reservation(s.session.id, Some(unrelated.id), T0);
        let cutoff = T0 - Duration::minutes(15);
        store
            .record_workspace(&axle::store::WorkspaceWrite {
                session: s.session.id,
                actor: Actor::Agent(s.agent.id, s.session.id),
                host: "host",
                path: "/parent",
                branch: Some("feature"),
                now: cutoff - Duration::minutes(1),
                token: None,
                explicit: Some((held.id, s.agent.id)),
            })
            .await
            .unwrap();
        for (offset, counts) in [(0, false), (1, true)] {
            let observed_server = cutoff + Duration::seconds(offset);
            assert_eq!(
                store
                    .record_push(&axle::store::PushWrite {
                        session: s.session.id,
                        path: "/parent",
                        branch: "feature",
                        head: "abc",
                        unpushed: false,
                        watched: false,
                        observed: observed_server + Duration::hours(2),
                        observed_server,
                    })
                    .await
                    .unwrap(),
                [held.id]
            );
            assert_eq!(store.reserve_session(&offer).await.unwrap(), !counts);
            if !counts {
                assert!(
                    store
                        .clear_session_reservation(s.session.id, offer.task)
                        .await
                        .unwrap()
                );
            }
        }
        let later = T0 + Duration::seconds(2);
        let offer = reservation(s.session.id, Some(unrelated.id), later);
        assert_eq!(
            store
                .record_push(&axle::store::PushWrite {
                    session: s.session.id,
                    path: "/parent",
                    branch: "feature",
                    head: "abc",
                    unpushed: true,
                    watched: true,
                    observed: later + Duration::hours(2),
                    observed_server: later,
                })
                .await
                .unwrap(),
            [held.id],
            "a dirty-watch report is not another push"
        );
        assert!(store.reserve_session(&offer).await.unwrap());
        assert!(
            store
                .clear_session_reservation(s.session.id, offer.task)
                .await
                .unwrap()
        );
        delegate_build(&store, &s, held.id).await;
        assert!(!store.reserve_session(&offer).await.unwrap());
    }
);

store_matrix!(idle_leaf_still_counts_toward_build_cap, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store).await;
    let project = s.agent.project_id.unwrap();
    let held = insert(&store, project, "leaf", true).await;
    let unrelated = insert(&store, project, "unrelated", true).await;
    claim(&store, &s, held.id, T0 - Duration::minutes(14)).await;
    idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
    assert!(
        !store
            .reserve_session(&reservation(s.session.id, Some(unrelated.id), T0))
            .await
            .unwrap()
    );
    let expired = T0 + Duration::minutes(1);
    assert!(
        store
            .reserve_session(&reservation(s.session.id, Some(unrelated.id), expired))
            .await
            .unwrap()
    );
});

store_matrix!(
    build_claims_respect_the_autonomy_project_and_session_scope,
    |store: Arc<dyn Store>| async move {
        let worker = session(&store).await;
        let other = session_on(&store, "other").await;
        let home = worker.agent.project_id.unwrap();
        let foreign = store
            .upsert_project("github.com/acme/foreign", "foreign", T0)
            .await
            .unwrap()
            .id;
        // A worker can claim a foreign project's task when the worker's project participates.
        let held =
            insert_row_with_projects(&store, task_in(foreign, "shared leaf", true), &[home]).await;
        claim(&store, &worker, held.id, T0).await;
        assert_eq!(
            store
                .build_claims(&[worker.session.id], None, T0)
                .await
                .unwrap(),
            [(worker.session.id, held.id)]
        );
        assert_eq!(
            store
                .build_claims(&[worker.session.id], Some(foreign), T0)
                .await
                .unwrap(),
            [(worker.session.id, held.id)]
        );
        assert!(
            store
                .build_claims(&[worker.session.id], Some(home), T0)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .build_claims(&[other.session.id], None, T0)
                .await
                .unwrap()
                .is_empty()
        );
        let next = insert(&store, home, "local offer", true).await;
        idle(&store, worker.session.id, T0 - Duration::minutes(1), T0).await;
        assert!(
            !store
                .reserve_session(&reservation(worker.session.id, Some(next.id), T0))
                .await
                .unwrap()
        );
    }
);

store_matrix!(new_job_reserves_below_the_claim_cap, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store).await;
    let project = s.project.as_ref().unwrap().id;
    idle(&store, s.session.id, T0 - Duration::minutes(1), T0).await;
    let capped = |session, task, cap| Reservation {
        claim_cap: cap,
        ..reservation(session, Some(task), T0)
    };
    for held in 1..=3 {
        let t = insert(&store, project, "held", true).await;
        claim(&store, &s, t.id, T0 - Duration::minutes(1)).await;
        let offered = insert(&store, project, "offer", true).await;
        let reserved = store
            .reserve_session(&capped(s.session.id, offered.id, 3))
            .await
            .unwrap();
        assert_eq!(reserved, held < 3, "{held} live claims under a cap of 3");
        if reserved {
            assert!(
                store
                    .clear_session_reservation(s.session.id, Some(offered.id))
                    .await
                    .unwrap()
            );
        }
    }

    // A coordinator holding the offered task's parent and grandparent, plus one other claim:
    // only the other claim counts against a cap of 2.
    let c = session_on(&store, "coordinator").await;
    idle(&store, c.session.id, T0 - Duration::minutes(1), T0).await;
    let grandparent = insert(&store, project, "grandparent", true).await;
    let parent = insert_row(
        &store,
        Task {
            parent_id: Some(grandparent.id),
            ..task_in(project, "parent", true)
        },
    )
    .await;
    let child = insert_row(
        &store,
        Task {
            parent_id: Some(parent.id),
            ..task_in(project, "child", true)
        },
    )
    .await;
    let other = insert(&store, project, "other", true).await;
    for t in [grandparent.id, parent.id, other.id] {
        claim(&store, &c, t, T0 - Duration::minutes(1)).await;
    }
    delegate_build(&store, &c, parent.id).await;
    delegate_build(&store, &c, grandparent.id).await;
    let unrelated = insert(&store, project, "unrelated", true).await;
    assert!(
        !store
            .reserve_session(&capped(c.session.id, unrelated.id, 2))
            .await
            .unwrap(),
        "three live claims reach a cap of 2"
    );
    assert!(
        store
            .reserve_session(&capped(c.session.id, child.id, 2))
            .await
            .unwrap(),
        "the parent and grandparent claims never count"
    );
});

store_matrix!(
    clear_session_reservation_clears_only_its_own,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let id = s.session.id;
        let project = s.project.as_ref().unwrap().id;
        let t = insert(&store, project, "t", true).await;
        let other = insert(&store, project, "other", true).await;

        // Nothing reserved: nothing to clear.
        assert!(!store.clear_session_reservation(id, None).await.unwrap());

        // A task-less reservation is cleared whether or not the report names a task.
        for task in [None, Some(t.id)] {
            idle(&store, id, T0 - Duration::minutes(1), T0).await;
            assert!(
                store
                    .reserve_session(&reservation(id, None, T0))
                    .await
                    .unwrap()
            );
            assert!(store.clear_session_reservation(id, task).await.unwrap());
            let got = store.get_session(id).await.unwrap().unwrap();
            assert_eq!(got.wake_until, None);
            assert_eq!(got.wake_task_id, None);
        }

        // A reservation for `t` is cleared by `t`, but not by another task or by no task.
        idle(&store, id, T0 - Duration::minutes(1), T0).await;
        assert!(
            store
                .reserve_session(&reservation(id, Some(t.id), T0))
                .await
                .unwrap()
        );
        assert!(
            !store
                .clear_session_reservation(id, Some(other.id))
                .await
                .unwrap()
        );
        assert!(!store.clear_session_reservation(id, None).await.unwrap());
        assert_eq!(
            store.get_session(id).await.unwrap().unwrap().wake_task_id,
            Some(t.id)
        );
        // Another session's report never touches it.
        assert!(
            !store
                .clear_session_reservation(SessionId::new(), Some(t.id))
                .await
                .unwrap()
        );
        assert!(
            store
                .clear_session_reservation(id, Some(t.id))
                .await
                .unwrap()
        );
        let got = store.get_session(id).await.unwrap().unwrap();
        assert_eq!(got.wake_until, None);
        assert_eq!(got.wake_task_id, None);
    }
);

store_matrix!(
    steer_reservation_is_atomic_fresh_and_acknowledged,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let id = s.session.id;
        let until = T0 + Duration::minutes(2);
        let live_since = T0 - Duration::seconds(90);

        // An idle session on a non-steerable channel cannot be reserved.
        store
            .report_turn(
                id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                T0,
            )
            .await
            .unwrap();
        store.touch_heartbeat(id, T0).await.unwrap();
        assert!(
            !store
                .reserve_session_steer(id, T0, live_since, until)
                .await
                .unwrap()
        );
        store
            .report_turn(
                id,
                Some(TurnState::Busy),
                Some(WakeChannel::CodexAppServer),
                T0,
            )
            .await
            .unwrap();
        store.touch_heartbeat(id, T0).await.unwrap();

        // Concurrent API instances have one winner for the shared session row.
        let (first, second) = tokio::join!(
            store.reserve_session_steer(id, T0, live_since, until),
            store.reserve_session_steer(id, T0, live_since, until),
        );
        assert_ne!(first.unwrap(), second.unwrap());
        assert!(
            !store
                .reserve_session_steer(id, T0 + Duration::seconds(1), live_since, until)
                .await
                .unwrap(),
            "a live reservation is not taken over"
        );

        assert!(store.clear_session_steer(id).await.unwrap());
        assert!(!store.clear_session_steer(id).await.unwrap());
        assert!(
            !store
                .reserve_session_steer(
                    id,
                    T0 + Duration::seconds(1),
                    T0 + Duration::seconds(1),
                    until,
                )
                .await
                .unwrap(),
            "a stale heartbeat cannot be steered"
        );
        assert!(
            store
                .reserve_session_steer(id, T0 + Duration::seconds(1), live_since, until)
                .await
                .unwrap()
        );
    }
);

store_matrix!(
    accepted_busy_to_idle_reports_include_the_busy_start_once,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let id = s.session.id;
        let busy_at = T0 + Duration::seconds(2);
        let idle_at = T0 + Duration::seconds(9);
        store
            .report_turn_at(id, Some(TurnState::Busy), None, Some(busy_at), busy_at)
            .await
            .unwrap();
        let ended = store
            .report_turn_at(id, Some(TurnState::Idle), None, Some(idle_at), idle_at)
            .await
            .unwrap();
        assert_eq!(ended.busy_since, Some(busy_at));
        let repeated = store
            .report_turn_at(id, Some(TurnState::Idle), None, Some(idle_at), idle_at)
            .await
            .unwrap();
        assert_eq!(repeated.busy_since, None);
    }
);

store_matrix!(
    atomic_turn_reminder_rechecks_task_posts_and_ownership,
    |store: Arc<dyn Store>| async move {
        let session = session(&store).await;
        let project = session.project.as_ref().unwrap().id;
        let task = insert(&store, project, "progressed task", true).await;
        claim(&store, &session, task.id, T0).await;
        let busy_since = T0 + Duration::seconds(1);
        let post_at = busy_since + Duration::seconds(1);
        let post = Message {
            id: MessageId::new(),
            project_id: Some(project),
            from: Actor::Agent(session.agent.id, session.session.id),
            to: Address::Task(task.id),
            subject: None,
            body: "Progress posted during the turn".into(),
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: post_at,
            kind: MessageKind::Message,
            options: Vec::new(),
        };
        store.insert_message(&post, None).await.unwrap();
        let reminder = turn_reminder_message(session.session.id, project, post_at);
        assert!(
            store
                .insert_autonomy_turn_reminder(
                    session.session.id,
                    busy_since,
                    post_at,
                    15,
                    &[task.id],
                    &reminder
                )
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(
    turn_reminder_is_once_per_turn_and_cooldown_limited,
    |store: Arc<dyn Store>| async move {
        let session = session(&store).await;
        let id = session.session.id;
        let project = session.project.as_ref().unwrap().id;
        let task = insert(&store, project, "reminder task", true).await;
        claim(&store, &session, task.id, T0).await;
        let busy1 = T0 + Duration::seconds(1);
        let first = turn_reminder_message(id, project, busy1);
        assert!(
            store
                .insert_autonomy_turn_reminder(id, busy1, busy1, 15, &[task.id], &first)
                .await
                .unwrap()
                .is_some()
        );
        let repeated = turn_reminder_message(id, project, busy1 + Duration::minutes(1));
        assert!(
            store
                .insert_autonomy_turn_reminder(
                    id,
                    busy1,
                    busy1 + Duration::minutes(1),
                    15,
                    &[task.id],
                    &repeated
                )
                .await
                .unwrap()
                .is_none()
        );
        let busy2 = busy1 + Duration::minutes(10);
        let rate_limited = turn_reminder_message(id, project, busy2);
        assert!(
            store
                .insert_autonomy_turn_reminder(id, busy2, busy2, 15, &[task.id], &rate_limited)
                .await
                .unwrap()
                .is_none()
        );
        let busy3 = busy1 + Duration::minutes(15);
        let after_cooldown = turn_reminder_message(id, project, busy3);
        assert!(
            store
                .insert_autonomy_turn_reminder(id, busy3, busy3, 15, &[task.id], &after_cooldown)
                .await
                .unwrap()
                .is_some()
        );
    }
);

store_matrix!(
    turn_report_older_than_the_stored_one_is_ignored,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let id = s.session.id;
        idle(&store, id, T0 - Duration::minutes(1), T0).await;
        assert!(
            store
                .reserve_session(&reservation(id, None, T0))
                .await
                .unwrap()
        );

        // The harness clock: the hook went busy at `busy_at`, after the heartbeat had read
        // the idle file written at `idle_at`.
        let idle_at = datetime!(2026-11-28 8:59:58 UTC);
        let busy_at = datetime!(2026-11-28 9:00:01 UTC);
        let recv = T0 + Duration::seconds(2);
        assert_eq!(
            store
                .report_turn_at(id, Some(TurnState::Busy), None, Some(busy_at), recv)
                .await
                .unwrap(),
            Some(id)
        );

        // The stale idle report lands later: its state is ignored, its channel is not.
        assert_eq!(
            store
                .report_turn_at(
                    id,
                    Some(TurnState::Idle),
                    Some(WakeChannel::ClaudeMonitor),
                    Some(idle_at),
                    recv + Duration::seconds(1),
                )
                .await
                .unwrap(),
            None
        );
        let got = store.get_session(id).await.unwrap().unwrap();
        assert_eq!(got.turn_state, TurnState::Busy);
        assert_eq!(got.turn_state_at, Some(recv));
        assert_eq!(got.wake_channel, WakeChannel::ClaudeMonitor);

        // A stale busy report does not clear a reservation either.
        let later = T0 + Duration::minutes(5);
        store
            .report_turn_at(
                id,
                Some(TurnState::Idle),
                None,
                Some(busy_at + Duration::seconds(10)),
                later - Duration::minutes(1),
            )
            .await
            .unwrap();
        store.touch_heartbeat(id, later).await.unwrap();
        assert!(
            store
                .reserve_session(&reservation(id, None, later))
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .report_turn_at(id, Some(TurnState::Busy), None, Some(busy_at), later)
                .await
                .unwrap(),
            None
        );
        let got = store.get_session(id).await.unwrap().unwrap();
        assert_eq!(got.turn_state, TurnState::Idle);
        assert!(got.wake_until.is_some());

        // A newer report, and one with no time (an older client), both apply.
        store
            .report_turn_at(
                id,
                Some(TurnState::Busy),
                None,
                Some(busy_at + Duration::seconds(11)),
                later + Duration::seconds(1),
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_session(id).await.unwrap().unwrap().turn_state,
            TurnState::Busy
        );
        store
            .report_turn(
                id,
                Some(TurnState::Idle),
                None,
                later + Duration::seconds(2),
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_session(id).await.unwrap().unwrap().turn_state,
            TurnState::Idle
        );
    }
);

store_matrix_raw!(
    exact_duplicate_turn_report_preserves_session_fields,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let s = session(&store).await;
        let id = s.session.id;
        let reported_at = T0 - Duration::seconds(1);
        let first_received_at = T0;
        store
            .report_turn_at(
                id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                Some(reported_at),
                first_received_at,
            )
            .await
            .unwrap();
        let before = store.get_session(id).await.unwrap().unwrap();
        let reported_before = raw
            .text(&format!(
                "SELECT CAST(turn_reported_at AS TEXT) FROM sessions WHERE id = '{id}'"
            ))
            .await;

        assert_eq!(
            store
                .report_turn_at(
                    id,
                    Some(TurnState::Idle),
                    None,
                    Some(reported_at),
                    first_received_at + Duration::seconds(1),
                )
                .await
                .unwrap(),
            None
        );
        let after = store.get_session(id).await.unwrap().unwrap();
        let reported_after = raw
            .text(&format!(
                "SELECT CAST(turn_reported_at AS TEXT) FROM sessions WHERE id = '{id}'"
            ))
            .await;
        assert_eq!(after.turn_state, before.turn_state);
        assert_eq!(after.turn_state_at, before.turn_state_at);
        assert_eq!(reported_after, reported_before);
        assert_eq!(after.wake_channel, WakeChannel::ClaudeSocket);
    }
);

store_matrix!(
    equal_time_busy_report_clears_taskless_reservation,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let id = s.session.id;
        let reported_at = T0 - Duration::seconds(1);
        store
            .report_turn_at(
                id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                Some(reported_at),
                T0 - Duration::minutes(1),
            )
            .await
            .unwrap();
        store.touch_heartbeat(id, T0).await.unwrap();
        assert!(
            store
                .reserve_session(&reservation(id, None, T0))
                .await
                .unwrap()
        );

        assert_eq!(
            store
                .report_turn_at(
                    id,
                    Some(TurnState::Busy),
                    None,
                    Some(reported_at),
                    T0 + Duration::seconds(1),
                )
                .await
                .unwrap(),
            Some(id),
            "an equal-time state change still applies and clears the taskless reservation"
        );
        let after = store.get_session(id).await.unwrap().unwrap();
        assert_eq!(after.turn_state, TurnState::Busy);
        assert_eq!(after.turn_state_at, Some(T0 + Duration::seconds(1)));
        assert_eq!(after.wake_until, None);
        assert_eq!(after.wake_task_id, None);
    }
);

#[tokio::test]
async fn duplicate_turn_report_does_not_wait_for_sqlite_writer() {
    let (store, file) = common::sqlite_store().await;
    let s = session(&store).await;
    let id = s.session.id;
    let reported_at = T0 - Duration::seconds(1) + Duration::nanoseconds(123);
    store
        .report_turn_at(
            id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            Some(reported_at),
            T0,
        )
        .await
        .unwrap();

    let raw = common::RawDb::sqlite(&file).await;
    let pool = match raw {
        common::RawDb::Sqlite(pool) => pool,
        #[cfg(feature = "pg-tests")]
        common::RawDb::Postgres(_) => unreachable!("sqlite_store returns an SQLite file"),
    };
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *conn)
        .await
        .unwrap();

    let result = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        store.report_turn_at(
            id,
            Some(TurnState::Idle),
            None,
            Some(reported_at),
            T0 + Duration::seconds(1),
        ),
    )
    .await;
    sqlx::query("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);
    pool.close().await;
    assert!(
        result.is_ok(),
        "an exact duplicate report should use the read-only fast path while another connection owns BEGIN IMMEDIATE"
    );
    assert_eq!(result.unwrap().unwrap(), None);
}

store_matrix!(reserve_unsanctioned_only_when_allowed, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store).await;
    let other = session(&store).await;
    let project = s.agent.project_id.unwrap();
    for x in [&s, &other] {
        idle(&store, x.session.id, T0 - Duration::minutes(1), T0).await;
    }
    let open = insert(&store, project, "unsanctioned", false).await;
    // Without the flag the routable rule asks for a sanctioned task.
    assert!(
        !store
            .reserve_session(&reservation(s.session.id, Some(open.id), T0))
            .await
            .unwrap()
    );
    let allowed = |session, task| Reservation {
        allow_unsanctioned: true,
        ..reservation(session, Some(task), T0)
    };
    assert!(
        store
            .reserve_session(&allowed(s.session.id, open.id))
            .await
            .unwrap()
    );
    // The rest of the rule still holds: a task reserved by another session is refused.
    assert!(
        !store
            .reserve_session(&allowed(other.session.id, open.id))
            .await
            .unwrap()
    );
    // So is a `requested` task.
    let mut requested = task_in(project, "requested", false);
    requested.status = TaskStatus::Requested;
    requested.request_depth = 1;
    let ev = TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: requested.id,
        at: SETUP,
        actor: Actor::Human,
        kind: TaskEventKind::Created,
        note: None,
        payload: None,
    };
    let first = Message {
        id: MessageId::new(),
        project_id: Some(project),
        from: Actor::Human,
        to: Address::Task(requested.id),
        subject: None,
        body: String::new(),
        importance: Importance::Normal,
        task_id: Some(requested.id),
        reply_to: None,
        created_at: SETUP,
        kind: MessageKind::Message,
        options: Vec::new(),
    };
    store
        .insert_task(&requested, &[], None, None, &ev, &first, &[])
        .await
        .unwrap();
    assert!(
        !store
            .reserve_session(&allowed(other.session.id, requested.id))
            .await
            .unwrap()
    );
});
