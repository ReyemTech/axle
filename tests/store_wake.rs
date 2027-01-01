use crate::common;

use std::path::Path;
use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Address, AgentId, Eligibility, Importance, LinkKind, Message, MessageId, MessageKind,
    PlanState, ProjectId, ProjectWakeSettings, ServerSettings, SessionId, Task, TaskEvent,
    TaskEventKind, TaskId, TaskStatus, TurnState, WaitingOn, WakeAttempt, WakeChannel, WakeKind,
    WakeOutcome, WakeTrigger,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::store::{
    AttemptQuery, ClaimRequest, Claimant, Cover, LeaseUpdate, Store, TaskFilter, TaskInsert,
    TransitionRequest,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

async fn agent(store: &Arc<dyn Store>, clock: &TestClock) -> Resolved {
    IdentityService::resolve(
        &**store,
        clock,
        IdentityInput {
            project_key: Some(PROJECT.into()),
            host: "host".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap()
}

/// A task as the service would build it, for `insert_task`.
fn task_in(project: ProjectId, title: &str, now: OffsetDateTime) -> Task {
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
        created_at: now,
        updated_at: now,
        done_at: None,
        acked_at: None,
        version: 0,
        expected_prs: None,
        requires_plan: false,
        plan_state: PlanState::None,
        sanctioned: false,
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

async fn insert(store: &Arc<dyn Store>, task: &Task) {
    assert_eq!(
        insert_covered(store, task, None).await,
        TaskInsert::Inserted {
            sanctioned: task.sanctioned
        }
    );
}

async fn insert_covered(
    store: &Arc<dyn Store>,
    task: &Task,
    cover: Option<SessionId>,
) -> TaskInsert {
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
    store
        .insert_task(
            task,
            &[],
            cover.map(|session| Cover {
                session,
                uncovered_requires_plan: true,
            }),
            None,
            &event,
            &first,
            &[],
        )
        .await
        .unwrap()
}

store_matrix!(
    requested_task_round_trips,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let project = a.project.as_ref().unwrap().id;
        let origin = task_in(project, "origin", T0);
        insert(&store, &origin).await;

        let mut requested = task_in(project, "please do this", T0);
        requested.status = TaskStatus::Requested;
        requested.request_depth = 1;
        requested.origin_task_id = Some(origin.id);
        requested.request_chain = vec![project];
        requested.request_dedupe_key = Some("k".into());
        insert(&store, &requested).await;

        let got = store.get_task(requested.id).await.unwrap().unwrap();
        assert_eq!(got, requested);
        assert!(!got.sanctioned);

        let listed = store
            .list_tasks(&TaskFilter {
                status: Some(TaskStatus::Requested),
                ..TaskFilter::default()
            })
            .await
            .unwrap();
        assert_eq!(listed, vec![requested]);
    }
);

store_matrix!(
    sanctioned_and_chain_round_trip,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let project = a.project.as_ref().unwrap().id;
        let other = store
            .upsert_project("github.com/reyemtech/other", "other", T0)
            .await
            .unwrap()
            .id;
        let mut t = task_in(project, "chained", T0);
        t.sanctioned = true;
        t.request_chain = vec![project, other];
        insert(&store, &t).await;
        assert_eq!(store.get_task(t.id).await.unwrap().unwrap(), t);
    }
);

store_matrix!(covered_child_rechecks_parent_in_insert, |store: Arc<
    dyn Store,
>| async move {
    // The covering rule is re-checked under the insert's lock: a child built from a
    // snapshot of a parent its creator no longer holds is written pull-only, and with the
    // plan gate it would have had without the cover (the step's `requires_plan: false` only
    // holds while it is covered).
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let b = agent(&store, &clock).await;
    let project = a.project.as_ref().unwrap().id;
    let mut held = task_in(project, "held", T0);
    held.status = TaskStatus::Claimed;
    held.owner_agent_id = Some(a.agent.id);
    held.owner_session_id = Some(a.session.id);
    held.lease_expires_at = Some(T0 + Duration::minutes(30));
    held.sanctioned = true;
    insert(&store, &held).await;
    // Released (or force-released) after the snapshot: open, no holder.
    let mut released = task_in(project, "released", T0);
    released.sanctioned = true;
    insert(&store, &released).await;
    // Cancelled after the snapshot, still naming its last holder.
    let mut cancelled = held.clone();
    cancelled.id = TaskId::new();
    cancelled.status = TaskStatus::Cancelled;
    insert(&store, &cancelled).await;
    // Held, but behind an unapproved plan gate.
    let mut gated = held.clone();
    gated.id = TaskId::new();
    gated.requires_plan = true;
    gated.plan_state = PlanState::Submitted;
    gated.status = TaskStatus::Review;
    insert(&store, &gated).await;
    // Held, but no longer sanctioned.
    let mut unsanctioned = held.clone();
    unsanctioned.id = TaskId::new();
    unsanctioned.sanctioned = false;
    insert(&store, &unsanctioned).await;

    let child = |parent: TaskId| {
        let mut c = task_in(project, "child", T0);
        c.parent_id = Some(parent);
        c.sanctioned = true;
        c
    };
    let cases = [
        (held.id, Some(a.session.id), true),
        (held.id, Some(b.session.id), false),
        (released.id, Some(a.session.id), false),
        (cancelled.id, Some(a.session.id), false),
        (gated.id, Some(a.session.id), false),
        (unsanctioned.id, Some(a.session.id), false),
        // No covering rule (the human's Start now): `sanctioned` is written as given.
        (released.id, None, true),
    ];
    for (parent, cover, sanctioned) in cases {
        let c = child(parent);
        assert_eq!(
            insert_covered(&store, &c, cover).await,
            TaskInsert::Inserted { sanctioned },
            "parent {parent}, cover {cover:?}"
        );
        let got = store.get_task(c.id).await.unwrap().unwrap();
        assert_eq!(
            got.sanctioned, sanctioned,
            "parent {parent}, cover {cover:?}"
        );
        assert_eq!(
            got.requires_plan,
            cover.is_some() && !sanctioned,
            "parent {parent}, cover {cover:?}"
        );
    }
});

store_matrix!(
    requested_is_not_claimable,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let project = a.project.as_ref().unwrap().id;
        let mut requested = task_in(project, "please do this", T0);
        requested.status = TaskStatus::Requested;
        requested.request_depth = 1;
        insert(&store, &requested).await;

        let req = ClaimRequest {
            claimant: Claimant {
                agent: a.agent.id,
                session: a.session.id,
                token: a.session.token_id,
                project: Some(project),
                harness: "claude-code".into(),
                host: "host".into(),
            },
            now: T0 + Duration::minutes(1),
            live_since: T0,
            default_ttl: Duration::minutes(15),
            event_id: uuid::Uuid::now_v7(),
        };
        let attempt = store.claim_task(requested.id, &req).await.unwrap();
        assert!(attempt.claimed.is_none());
        assert_eq!(attempt.previous.unwrap().status, TaskStatus::Requested);
        assert!(
            store
                .claim_next_task(project, &req)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.get_task(requested.id).await.unwrap().unwrap().status,
            TaskStatus::Requested
        );
    }
);

store_matrix!(new_session_has_unknown_turn_and_no_channel, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let s = store.get_session(a.session.id).await.unwrap().unwrap();
    assert_eq!(s.turn_state, TurnState::Unknown);
    assert_eq!(s.turn_state_at, None);
    assert_eq!(s.wake_channel, WakeChannel::None);
    assert_eq!(s.wake_task_id, None);
    assert_eq!(s.wake_until, None);
    assert_eq!(s.last_woken_at, None);
    assert_eq!(s.run_id, None);
    let _ = clock.now();
});

store_matrix!(wake_settings_default_then_upsert, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let project = a.project.as_ref().unwrap().id;
    assert_eq!(
        store.wake_settings(project).await.unwrap(),
        ProjectWakeSettings::defaults(project)
    );
    let mut s = ProjectWakeSettings::defaults(project);
    s.headless_enabled = true;
    s.headless_harness = Some("claude-code".into());
    s.max_concurrent_runs = 2;
    s.daily_run_cap = 9;
    s.max_run_minutes = 45;
    s.max_budget_usd = Some(2.5);
    store.put_wake_settings(&s, T0).await.unwrap();
    assert_eq!(store.wake_settings(project).await.unwrap(), s);
    s.headless_enabled = false;
    s.max_budget_usd = None;
    store
        .put_wake_settings(&s, T0 + Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(store.wake_settings(project).await.unwrap(), s);
});

store_matrix!(server_settings_default_then_upsert, |store: Arc<
    dyn Store,
>| async move {
    assert_eq!(
        store.server_settings().await.unwrap(),
        ServerSettings::default()
    );
    let s = ServerSettings {
        wake_paused: true,
        headless_paused: false,
    };
    store.put_server_settings(&s, T0).await.unwrap();
    assert_eq!(store.server_settings().await.unwrap(), s);
    let s = ServerSettings {
        wake_paused: false,
        headless_paused: true,
    };
    store
        .put_server_settings(&s, T0 + Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(store.server_settings().await.unwrap(), s);
});

fn attempt(
    session: SessionId,
    trigger: WakeTrigger,
    outcome: WakeOutcome,
    at: OffsetDateTime,
) -> WakeAttempt {
    WakeAttempt {
        id: uuid::Uuid::now_v7(),
        kind: WakeKind::Wake,
        trigger,
        task_id: None,
        session_id: Some(session),
        from_agent_id: None,
        runner_id: None,
        run_id: None,
        outcome,
        detail: None,
        pr_url: None,
        at,
    }
}

store_matrix!(attempt_counts_filter_by_window_and_trigger, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let session = a.session.id;
    for (trigger, at) in [
        (WakeTrigger::HumanPost, T0),
        (WakeTrigger::HumanPost, T0 + Duration::minutes(59)),
        (WakeTrigger::PeerPost, T0 + Duration::minutes(59)),
    ] {
        let mut row = attempt(session, trigger, WakeOutcome::Sent, at);
        if trigger == WakeTrigger::PeerPost {
            row.from_agent_id = Some(a.agent.id);
        }
        store.insert_wake_attempt(&row).await.unwrap();
    }
    // Not `sent`, and another kind: neither counts.
    store
        .insert_wake_attempt(&attempt(
            session,
            WakeTrigger::HumanPost,
            WakeOutcome::Failed,
            T0 + Duration::minutes(59),
        ))
        .await
        .unwrap();
    let mut headless = attempt(
        session,
        WakeTrigger::HumanPost,
        WakeOutcome::Sent,
        T0 + Duration::minutes(59),
    );
    headless.kind = WakeKind::Headless;
    store.insert_wake_attempt(&headless).await.unwrap();

    let q = AttemptQuery {
        kind: WakeKind::Wake,
        outcome: WakeOutcome::Sent,
        session: Some(session),
        task: None,
        from_agent: None,
        triggers: None,
        since: T0,
        per_prompt: false,
    };
    assert_eq!(store.count_wake_attempts(&q).await.unwrap(), 3);
    let since_930 = AttemptQuery {
        since: T0 + Duration::minutes(30),
        ..q.clone()
    };
    assert_eq!(store.count_wake_attempts(&since_930).await.unwrap(), 2);
    let peer_only = AttemptQuery {
        triggers: Some(vec![WakeTrigger::PeerPost]),
        since: T0 + Duration::minutes(30),
        ..q.clone()
    };
    assert_eq!(store.count_wake_attempts(&peer_only).await.unwrap(), 1);
    let by_agent = AttemptQuery {
        from_agent: Some(a.agent.id),
        ..q.clone()
    };
    assert_eq!(store.count_wake_attempts(&by_agent).await.unwrap(), 1);
    let other_session = AttemptQuery {
        session: Some(SessionId::new()),
        ..q
    };
    assert_eq!(store.count_wake_attempts(&other_session).await.unwrap(), 0);
});

/// A request created by `by` in `project` at `at`.
async fn request_by(
    store: &Arc<dyn Store>,
    by: &Resolved,
    project: ProjectId,
    key: &str,
    at: OffsetDateTime,
) -> Task {
    let mut t = task_in(project, key, at);
    t.status = TaskStatus::Requested;
    t.created_by = Actor::Agent(by.agent.id, by.session.id);
    t.request_depth = 1;
    t.request_dedupe_key = Some(key.into());
    insert(store, &t).await;
    t
}

fn transition(id: TaskId, version: Option<i64>, sanctioned: Option<bool>) -> TransitionRequest {
    TransitionRequest {
        end_live_run: false,
        task: id,
        from: vec![TaskStatus::Requested],
        to: Some(TaskStatus::Open),
        owner: None,
        lease: LeaseUpdate::Clear,
        clear_owner: false,
        now: T0 + Duration::minutes(1),
        token: None,
        event: TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: id,
            at: T0 + Duration::minutes(1),
            actor: Actor::Human,
            kind: TaskEventKind::Released,
            note: None,
            payload: None,
        },
        plan_from: None,
        plan_to: None,
        message: None,
        latest_plan: None,
        archive_plans: false,
        version,
        lease_epoch: None,
        sanctioned,
        block: None,
        unblock: None,
        plan_only: None,
    }
}

/// Approves `id` (requested to open) through the store.
async fn approve(store: &Arc<dyn Store>, id: TaskId) {
    let done = store
        .transition_task(&transition(id, None, None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.task.status, TaskStatus::Open);
}

store_matrix!(
    find_request_within_window,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let project = a.project.as_ref().unwrap().id;
        let t = request_by(&store, &a, project, "k", T0).await;
        let window = Duration::minutes(10);
        // Looked up 9m59s later, the window reaches back to before the request.
        let found = store
            .find_request(
                a.agent.id,
                project,
                "k",
                T0 + Duration::seconds(599) - window,
            )
            .await
            .unwrap();
        assert_eq!(found.map(|f| f.id), Some(t.id));
        // At +10m the window starts after the request was created.
        assert!(
            store
                .find_request(a.agent.id, project, "k", T0 + Duration::seconds(1))
                .await
                .unwrap()
                .is_none()
        );
        // Wrong key, wrong project and wrong requester never match.
        assert!(
            store
                .find_request(a.agent.id, project, "other", T0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .find_request(a.agent.id, ProjectId::new(), "k", T0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .find_request(AgentId::new(), project, "k", T0)
                .await
                .unwrap()
                .is_none()
        );
        // Any status counts: an approved (open) request is still found.
        approve(&store, t.id).await;
        assert!(
            store
                .find_request(a.agent.id, project, "k", T0)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .count_requests_by(a.agent.id, T0 - Duration::hours(1))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .count_requests_by(a.agent.id, T0 + Duration::minutes(1))
                .await
                .unwrap(),
            0
        );
    }
);

store_matrix!(oldest_request_is_the_first_counted, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let project = a.project.as_ref().unwrap().id;
    let since = T0 - Duration::hours(1);
    assert_eq!(
        store.oldest_request_by(a.agent.id, since).await.unwrap(),
        None
    );
    request_by(&store, &a, project, "late", T0 + Duration::minutes(5)).await;
    request_by(&store, &a, project, "early", T0 + Duration::seconds(90)).await;
    // Plain tasks and other agents' requests are not counted.
    insert(&store, &task_in(project, "plain", T0)).await;
    let b = IdentityService::resolve(
        &*store,
        &clock,
        IdentityInput {
            project_key: Some(PROJECT.into()),
            host: "other-host".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    assert_ne!(b.agent.id, a.agent.id);
    request_by(&store, &b, project, "theirs", T0).await;
    assert_eq!(
        store.oldest_request_by(a.agent.id, since).await.unwrap(),
        Some(T0 + Duration::seconds(90))
    );
    assert_eq!(
        store
            .oldest_request_by(a.agent.id, T0 + Duration::minutes(2))
            .await
            .unwrap(),
        Some(T0 + Duration::minutes(5))
    );
    assert_eq!(
        store
            .oldest_request_by(a.agent.id, T0 + Duration::minutes(6))
            .await
            .unwrap(),
        None
    );
});

store_matrix!(pending_requests_count_only_requested, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let project = a.project.as_ref().unwrap().id;
    assert_eq!(store.count_pending_requests(project).await.unwrap(), 0);
    let first = request_by(&store, &a, project, "one", T0).await;
    request_by(&store, &a, project, "two", T0).await;
    insert(&store, &task_in(project, "plain open", T0)).await;
    assert_eq!(store.count_pending_requests(project).await.unwrap(), 2);
    assert_eq!(
        store
            .count_pending_requests(ProjectId::new())
            .await
            .unwrap(),
        0
    );
    approve(&store, first.id).await;
    assert_eq!(store.count_pending_requests(project).await.unwrap(), 1);
});

store_matrix!(
    transition_guarded_by_version,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let project = a.project.as_ref().unwrap().id;
        let t = request_by(&store, &a, project, "k", T0).await;
        assert!(!t.sanctioned);

        let stale = store
            .transition_task(&transition(t.id, Some(t.version + 5), Some(true)))
            .await
            .unwrap();
        assert!(stale.is_none());
        let unchanged = store.get_task(t.id).await.unwrap().unwrap();
        assert_eq!(unchanged.status, TaskStatus::Requested);
        assert!(!unchanged.sanctioned);

        let applied = store
            .transition_task(&transition(t.id, Some(t.version), Some(true)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(applied.task.status, TaskStatus::Open);
        assert!(applied.task.sanctioned);
        assert_eq!(applied.task.version, t.version + 1);
    }
);

store_matrix!(last_wake_sent_is_the_newest_sent_row, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let session = a.session.id;
    assert_eq!(store.last_wake_sent(session).await.unwrap(), None);

    let task = task_in(a.project.as_ref().unwrap().id, "t", T0);
    insert(&store, &task).await;
    let mut older = attempt(session, WakeTrigger::StartNow, WakeOutcome::Sent, T0);
    older.task_id = Some(task.id);
    let mut newer = attempt(
        session,
        WakeTrigger::HumanReply,
        WakeOutcome::Sent,
        T0 + Duration::minutes(1),
    );
    newer.from_agent_id = Some(a.agent.id);
    newer.detail = Some("d".into());
    // Not `sent`, another kind, another session: none of them count.
    let later_outcome = attempt(
        session,
        WakeTrigger::Queue,
        WakeOutcome::Expired,
        T0 + Duration::minutes(2),
    );
    let mut headless = attempt(
        session,
        WakeTrigger::Queue,
        WakeOutcome::Sent,
        T0 + Duration::minutes(3),
    );
    headless.kind = WakeKind::Headless;
    let other = agent(&store, &clock).await;
    let elsewhere = attempt(
        other.session.id,
        WakeTrigger::Queue,
        WakeOutcome::Sent,
        T0 + Duration::minutes(4),
    );
    for row in [&older, &newer, &later_outcome, &headless, &elsewhere] {
        store.insert_wake_attempt(row).await.unwrap();
    }
    assert_eq!(store.last_wake_sent(session).await.unwrap(), Some(newer));
    assert_eq!(
        store.last_wake_sent(other.session.id).await.unwrap(),
        Some(elsewhere)
    );
});

store_matrix!(append_task_event_leaves_the_task_alone, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let task = task_in(a.project.as_ref().unwrap().id, "t", T0);
    insert(&store, &task).await;
    let before = store.get_task(task.id).await.unwrap().unwrap();

    let event = TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task.id,
        at: T0 + Duration::seconds(5),
        actor: Actor::Human,
        kind: TaskEventKind::Routed,
        note: Some("n".into()),
        payload: Some(serde_json::json!({ "session_id": a.session.id.to_string() })),
    };
    store.append_task_event(&event).await.unwrap();

    assert_eq!(store.get_task(task.id).await.unwrap().unwrap(), before);
    let events = store.task_events(task.id).await.unwrap();
    assert_eq!(
        events.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![TaskEventKind::Created, TaskEventKind::Routed]
    );
    assert_eq!(events[1], event);
});

/// Copies every migration of `backend` before 0010 (wake-up) into a fresh directory.
fn old_migrations(backend: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("axle-mig-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations")
        .join(backend);
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if name.ends_with(".sql") && name.as_str() < "0010_" {
            std::fs::copy(entry.path(), dir.join(&name)).unwrap();
        }
    }
    dir
}

/// The blocked task `blocked` (waiting on `target`, with a follow-up link to it) kept its
/// block detail and its link through the 0010 migration.
async fn assert_kept_block(store: &dyn Store, blocked: TaskId, target: TaskId) {
    let task = store.get_task(blocked).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Blocked);
    let block = task.block.expect("block detail kept");
    assert_eq!(block.reason, "needs the schema");
    assert_eq!(block.since, Some(datetime!(2026-11-22 9:00 UTC)));
    assert_eq!(block.waiting_on, Some(WaitingOn::Task(target)));
    assert_eq!(block.unblock.as_deref(), Some("schema merged"));
    let links = store.task_links(blocked).await.unwrap();
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0].task_id, blocked);
    assert_eq!(links[0].target_id, target);
    assert_eq!(links[0].kind, LinkKind::FollowUp);
}

#[tokio::test]
async fn migrates_populated_tasks_table_sqlite() {
    use axle::store::sqlite::SqliteStore;
    use sqlx::Row;
    use sqlx::sqlite::SqlitePoolOptions;

    let path = std::env::temp_dir().join(format!("axle-test-{}.db", uuid::Uuid::now_v7()));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .unwrap();
    let dir = old_migrations("sqlite");
    sqlx::migrate::Migrator::new(dir.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();

    let project = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES (?, 'p', 'p', '2026-11-01T00:00:00.000000Z')",
    )
    .bind(&project)
    .execute(&pool)
    .await
    .unwrap();
    let parent = uuid::Uuid::now_v7().to_string();
    let done = uuid::Uuid::now_v7().to_string();
    let open = uuid::Uuid::now_v7().to_string();
    for (id, parent_id, status, done_at, acked_at) in [
        (&parent, None, "open", None, None),
        (
            &done,
            Some(&parent),
            "done",
            Some("2026-11-20T09:00:00.000000Z"),
            Some("2026-11-21T09:00:00.000000Z"),
        ),
        (&open, Some(&parent), "open", None, None),
    ] {
        sqlx::query(
            "INSERT INTO tasks (id, project_id, parent_id, title, status, requires_plan,
                                done_at, acked_at, created_at, updated_at)
             VALUES (?, ?, ?, 't', ?, 1, ?, ?, '2026-11-01T00:00:00.000000Z',
                     '2026-11-01T00:00:00.000000Z')",
        )
        .bind(id)
        .bind(&project)
        .bind(parent_id)
        .bind(status)
        .bind(done_at)
        .bind(acked_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    // A blocked task waiting on `open` (0006's columns) and a link to it (0007's table).
    let blocked = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO tasks (id, project_id, title, status, block_reason, blocked_at,
                            waiting_kind, waiting_task_id, waiting_text, unblock_text,
                            created_at, updated_at)
         VALUES (?, ?, 't', 'blocked', 'needs the schema', '2026-11-22T09:00:00.000000Z',
                 'task', ?, NULL, 'schema merged', '2026-11-01T00:00:00.000000Z',
                 '2026-11-01T00:00:00.000000Z')",
    )
    .bind(&blocked)
    .bind(&project)
    .bind(&open)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_links (task_id, target_id, kind, created_at)
         VALUES (?, ?, 'follow-up', '2026-11-22T09:00:00.000000Z')",
    )
    .bind(&blocked)
    .bind(&open)
    .execute(&pool)
    .await
    .unwrap();

    let store = SqliteStore::from_pool(pool.clone()).await.unwrap();
    let kept = store
        .get_task(done.parse::<uuid::Uuid>().unwrap().into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.status, TaskStatus::Done);
    assert_eq!(kept.parent_id.map(|p| p.to_string()), Some(parent.clone()));
    assert_eq!(kept.done_at, Some(datetime!(2026-11-20 9:00 UTC)));
    assert_eq!(kept.acked_at, Some(datetime!(2026-11-21 9:00 UTC)));
    assert!(kept.requires_plan);
    assert!(!kept.sanctioned);
    assert_eq!(kept.request_depth, 0);
    assert_eq!(kept.request_chain, Vec::<ProjectId>::new());
    assert_eq!(
        store
            .list_tasks(&TaskFilter::default())
            .await
            .unwrap()
            .len(),
        4
    );
    let blocked_id: TaskId = blocked.parse::<uuid::Uuid>().unwrap().into();
    let open_id: TaskId = open.parse::<uuid::Uuid>().unwrap().into();
    assert_kept_block(&store, blocked_id, open_id).await;
    let fk: Vec<sqlx::sqlite::SqliteRow> = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(fk.is_empty(), "foreign key violations after the rebuild");

    // The partial index and the new dedupe index survived the rebuild, and `requested` is
    // admitted by the new CHECK.
    let indexes: Vec<String> =
        sqlx::query("SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'tasks'")
            .fetch_all(&pool)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>("name"))
            .collect();
    for want in [
        "tasks_project_status",
        "tasks_parent",
        "tasks_owner_session",
        "tasks_done",
        "tasks_request_dedupe",
        "tasks_waiting_task",
    ] {
        assert!(
            indexes.iter().any(|i| i == want),
            "missing {want}: {indexes:?}"
        );
    }
    sqlx::query(
        "INSERT INTO tasks (scope_id, id, project_id, title, status, created_at, updated_at)
         VALUES ((SELECT id FROM scopes), ?, ?, 't', 'requested',
                 '2026-11-01T00:00:00.000000Z', '2026-11-01T00:00:00.000000Z')",
    )
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(&project)
    .execute(&pool)
    .await
    .unwrap();

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn migrates_populated_tasks_table_postgres() {
    use axle::store::postgres::PostgresStore;

    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = old_migrations("postgres");
    let outcome = common::catch_body({
        let pool = pool.clone();
        let dir = dir.clone();
        async move {
            sqlx::migrate::Migrator::new(dir.as_path())
                .await
                .unwrap()
                .run(&pool)
                .await
                .unwrap();

            let project = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($1, 'p', 'p', '2026-11-01T00:00:00Z')",
            )
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            let done = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO tasks (id, project_id, title, status, requires_plan, done_at,
                                    created_at, updated_at)
                 VALUES ($1, $2, 't', 'done', true, '2026-11-20T09:00:00Z',
                         '2026-11-01T00:00:00Z', '2026-11-01T00:00:00Z')",
            )
            .bind(done)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            // A blocked task waiting on another (0006's columns) and a link (0007's table).
            let target = uuid::Uuid::now_v7();
            let blocked = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
                 VALUES ($1, $2, 't', 'open', '2026-11-01T00:00:00Z', '2026-11-01T00:00:00Z')",
            )
            .bind(target)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO tasks (id, project_id, title, status, block_reason, blocked_at,
                                    waiting_kind, waiting_task_id, waiting_text, unblock_text,
                                    created_at, updated_at)
                 VALUES ($1, $2, 't', 'blocked', 'needs the schema', '2026-11-22T09:00:00Z',
                         'task', $3, NULL, 'schema merged', '2026-11-01T00:00:00Z',
                         '2026-11-01T00:00:00Z')",
            )
            .bind(blocked)
            .bind(project)
            .bind(target)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO task_links (task_id, target_id, kind, created_at)
                 VALUES ($1, $2, 'follow-up', '2026-11-22T09:00:00Z')",
            )
            .bind(blocked)
            .bind(target)
            .execute(&pool)
            .await
            .unwrap();

            let store = PostgresStore::from_pool(pool.clone()).await.unwrap();
            assert_kept_block(&store, blocked.into(), target.into()).await;
            let kept = store.get_task(done.into()).await.unwrap().unwrap();
            assert_eq!(kept.status, TaskStatus::Done);
            assert_eq!(kept.done_at, Some(datetime!(2026-11-20 9:00 UTC)));
            assert!(kept.requires_plan);
            assert!(!kept.sanctioned);
            assert_eq!(kept.request_depth, 0);
            assert_eq!(kept.request_chain, Vec::<ProjectId>::new());
            sqlx::query(
                "INSERT INTO tasks (scope_id, id, project_id, title, status, created_at,
                                    updated_at)
                 VALUES ((SELECT id FROM scopes), $1, $2, 't', 'requested',
                         '2026-11-01T00:00:00Z', '2026-11-01T00:00:00Z')",
            )
            .bind(uuid::Uuid::now_v7())
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
        }
    })
    .await;
    pool.close().await;
    let _ = std::fs::remove_dir_all(dir);
    schema.drop().await;
    common::resume(outcome);
}

store_matrix!(
    autonomy_triggers_round_trip,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let session = a.session.id;
        let triggers = [
            WakeTrigger::AutonomyResume,
            WakeTrigger::AutonomyPickup,
            WakeTrigger::AutonomyChain,
        ];
        for t in triggers {
            store
                .insert_wake_attempt(&attempt(session, t, WakeOutcome::Sent, T0))
                .await
                .unwrap();
        }
        for t in triggers {
            let q = AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: Some(session),
                task: None,
                from_agent: None,
                triggers: Some(vec![t]),
                since: T0,
                per_prompt: false,
            };
            assert_eq!(store.count_wake_attempts(&q).await.unwrap(), 1, "{t:?}");
        }
        let last = store.last_wake_sent(session).await.unwrap().unwrap();
        assert!(triggers.contains(&last.trigger));
        assert_eq!(WakeTrigger::AutonomyChain.as_str(), "autonomy_chain");
        assert_eq!(
            "autonomy_resume".parse::<WakeTrigger>().unwrap(),
            WakeTrigger::AutonomyResume
        );
        assert_eq!(
            "autonomy_nudged".parse::<TaskEventKind>().unwrap(),
            TaskEventKind::AutonomyNudged
        );
    }
);

store_matrix!(wake_attempts_newest_first_filtered, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let session = a.session.id;
    let project = a.project.as_ref().unwrap().id;
    let t = task_in(project, "nudged", T0);
    insert(&store, &t).await;
    let other = task_in(project, "other", T0);
    insert(&store, &other).await;
    let task = t.id;
    let row = |trigger, outcome, minute: i64, task: Option<TaskId>, detail: Option<&str>| {
        let mut r = attempt(session, trigger, outcome, T0 + Duration::minutes(minute));
        r.task_id = task;
        r.detail = detail.map(str::to_string);
        r
    };
    let rows = [
        row(
            WakeTrigger::AutonomyResume,
            WakeOutcome::Sent,
            0,
            Some(task),
            None,
        ),
        row(
            WakeTrigger::AutonomyResume,
            WakeOutcome::Sent,
            10,
            Some(task),
            None,
        ),
        row(
            WakeTrigger::AutonomyResume,
            WakeOutcome::Sent,
            20,
            Some(task),
            Some("coalesced"),
        ),
        row(
            WakeTrigger::AutonomyResume,
            WakeOutcome::Failed,
            30,
            Some(task),
            None,
        ),
        row(
            WakeTrigger::HumanPost,
            WakeOutcome::Sent,
            40,
            Some(task),
            None,
        ),
        row(
            WakeTrigger::AutonomyResume,
            WakeOutcome::Sent,
            50,
            Some(other.id),
            None,
        ),
    ];
    for r in &rows {
        store.insert_wake_attempt(r).await.unwrap();
    }
    let q = AttemptQuery {
        kind: WakeKind::Wake,
        outcome: WakeOutcome::Sent,
        session: Some(session),
        task: Some(task),
        from_agent: None,
        triggers: Some(vec![WakeTrigger::AutonomyResume]),
        since: T0,
        per_prompt: false,
    };
    let ids = |got: Vec<WakeAttempt>| got.into_iter().map(|r| r.id).collect::<Vec<_>>();
    // Newest first: trigger, task and outcome filter.
    assert_eq!(
        ids(store.wake_attempts(&q, 10).await.unwrap()),
        vec![rows[2].id, rows[1].id, rows[0].id]
    );
    // The same rows the count counts.
    assert_eq!(store.count_wake_attempts(&q).await.unwrap(), 3);
    // `per_prompt` skips the coalesced row.
    let per_prompt = AttemptQuery {
        per_prompt: true,
        ..q.clone()
    };
    assert_eq!(
        ids(store.wake_attempts(&per_prompt, 10).await.unwrap()),
        vec![rows[1].id, rows[0].id]
    );
    // `since` and `limit`.
    let since = AttemptQuery {
        since: T0 + Duration::minutes(5),
        ..q.clone()
    };
    assert_eq!(
        ids(store.wake_attempts(&since, 10).await.unwrap()),
        vec![rows[2].id, rows[1].id]
    );
    assert_eq!(
        ids(store.wake_attempts(&q, 1).await.unwrap()),
        vec![rows[2].id]
    );
    // Every trigger, any task.
    let all = AttemptQuery {
        task: None,
        triggers: None,
        ..q
    };
    assert_eq!(
        ids(store.wake_attempts(&all, 10).await.unwrap()),
        vec![rows[5].id, rows[4].id, rows[2].id, rows[1].id, rows[0].id]
    );
    // Same instant: the id breaks the tie, newest id first.
    let same = [
        row(
            WakeTrigger::AutonomyPickup,
            WakeOutcome::Sent,
            60,
            None,
            None,
        ),
        row(
            WakeTrigger::AutonomyPickup,
            WakeOutcome::Sent,
            60,
            None,
            None,
        ),
    ];
    for r in &same {
        store.insert_wake_attempt(r).await.unwrap();
    }
    let pickups = AttemptQuery {
        task: None,
        triggers: Some(vec![WakeTrigger::AutonomyPickup]),
        since: T0,
        kind: WakeKind::Wake,
        outcome: WakeOutcome::Sent,
        session: Some(session),
        from_agent: None,
        per_prompt: false,
    };
    assert_eq!(
        ids(store.wake_attempts(&pickups, 10).await.unwrap()),
        vec![same[1].id, same[0].id]
    );
});

store_matrix!(retained_wake_attempts_filter_and_limit, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let session = a.session.id;
    let project = a.project.unwrap().id;
    let task = task_in(project, "retained wakes", T0);
    let other_task = task_in(project, "other retained wakes", T0);
    insert(&store, &task).await;
    insert(&store, &other_task).await;
    let task_id = task.id;
    let other_task_id = other_task.id;
    let row = |s, t, outcome, minute| {
        let mut r = attempt(
            s,
            WakeTrigger::HumanPost,
            outcome,
            T0 + Duration::minutes(minute),
        );
        r.task_id = Some(t);
        r
    };
    let rows = [
        row(session, task_id, WakeOutcome::Sent, 1),
        row(session, task_id, WakeOutcome::Failed, 2),
        row(session, other_task_id, WakeOutcome::Held, 3),
        row(session, task_id, WakeOutcome::Refused, 4),
    ];
    for r in &rows {
        store.insert_wake_attempt(r).await.unwrap();
    }
    let ids = |got: Vec<WakeAttempt>| got.into_iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(
        ids(store
            .retained_wake_attempts(Some(task_id), Some(session), 10)
            .await
            .unwrap()),
        vec![rows[3].id, rows[1].id, rows[0].id]
    );
    assert_eq!(
        ids(store
            .retained_wake_attempts(Some(task_id), None, 10)
            .await
            .unwrap()),
        vec![rows[3].id, rows[1].id, rows[0].id]
    );
    assert_eq!(
        ids(store
            .retained_wake_attempts(None, Some(session), 1)
            .await
            .unwrap()),
        vec![rows[3].id]
    );
});

store_matrix!(
    wake_due_at_tracks_timers,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let project = a.project.as_ref().unwrap().id;
        let session = a.session.id;
        assert_eq!(store.wake_due_at(T0).await.unwrap(), None, "idle");

        // Open, unsanctioned and lapsed tasks add nothing.
        let mut open = task_in(project, "open", T0);
        open.sanctioned = true;
        insert(&store, &open).await;
        let mut unsanctioned = task_in(project, "unsanctioned", T0);
        unsanctioned.status = TaskStatus::Claimed;
        unsanctioned.owner_session_id = Some(session);
        unsanctioned.owner_agent_id = Some(a.agent.id);
        unsanctioned.lease_expires_at = Some(T0 + Duration::minutes(1));
        insert(&store, &unsanctioned).await;
        let mut lapsed = task_in(project, "lapsed", T0);
        lapsed.sanctioned = true;
        lapsed.status = TaskStatus::Claimed;
        lapsed.owner_session_id = Some(session);
        lapsed.owner_agent_id = Some(a.agent.id);
        lapsed.lease_expires_at = Some(T0 - Duration::minutes(1));
        insert(&store, &lapsed).await;
        assert_eq!(store.wake_due_at(T0).await.unwrap(), None);

        // A receiver lease alone.
        let receiver = store
            .claim_receiver(axle::store::ClaimReceiver {
                session,
                receiver: "w1".into(),
                until: T0 + Duration::minutes(30),
                replace: false,
                now: T0,
            })
            .await
            .unwrap();
        assert!(
            matches!(receiver, axle::store::ReceiverClaim::Held { .. }),
            "{receiver:?}"
        );
        assert_eq!(
            store.wake_due_at(T0).await.unwrap(),
            Some(T0 + Duration::minutes(30))
        );
        assert!(store.release_receiver(session, "w1").await.unwrap());
        assert_eq!(store.wake_due_at(T0).await.unwrap(), None);

        // A reservation alone.
        store
            .report_turn(
                session,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                T0 - Duration::minutes(1),
            )
            .await
            .unwrap();
        store.touch_heartbeat(session, T0).await.unwrap();
        let reservation = axle::store::Reservation {
            session,
            task: None,
            now: T0,
            until: T0 + Duration::minutes(2),
            live_since: T0 - Duration::seconds(90),
            idle_before: T0 - Duration::seconds(5),
            new_job: false,
            claim_cap: 1,
            allow_unsanctioned: false,
        };
        assert!(store.reserve_session(&reservation).await.unwrap());
        assert_eq!(
            store.wake_due_at(T0).await.unwrap(),
            Some(T0 + Duration::minutes(2))
        );
        // Already due is still reported, until a tick clears it.
        assert_eq!(
            store.wake_due_at(T0 + Duration::minutes(5)).await.unwrap(),
            Some(T0 + Duration::minutes(2))
        );
        assert!(
            store
                .clear_session_reservation(session, None)
                .await
                .unwrap()
        );
        assert_eq!(store.wake_due_at(T0).await.unwrap(), None);

        // A claimed task's lease alone.
        let mut claimed = task_in(project, "claimed", T0);
        claimed.sanctioned = true;
        claimed.status = TaskStatus::Claimed;
        claimed.owner_session_id = Some(session);
        claimed.owner_agent_id = Some(a.agent.id);
        claimed.lease_expires_at = Some(T0 + Duration::minutes(10));
        insert(&store, &claimed).await;
        assert_eq!(
            store.wake_due_at(T0).await.unwrap(),
            Some(T0 + Duration::minutes(10))
        );
        // Once it lapsed, `tick` places it whenever a session is free: no timer.
        assert_eq!(
            store.wake_due_at(T0 + Duration::minutes(10)).await.unwrap(),
            None
        );

        // All three: the earliest wins.
        store
            .claim_receiver(axle::store::ClaimReceiver {
                session,
                receiver: "w1".into(),
                until: T0 + Duration::minutes(30),
                replace: false,
                now: T0,
            })
            .await
            .unwrap();
        assert!(
            store
                .reserve_session(&axle::store::Reservation {
                    until: T0 + Duration::minutes(4),
                    ..reservation
                })
                .await
                .unwrap()
        );
        assert_eq!(
            store.wake_due_at(T0).await.unwrap(),
            Some(T0 + Duration::minutes(4))
        );
    }
);

/// An agent on its own `host` (so each call is a distinct agent) with one session.
async fn agent_on(store: &Arc<dyn Store>, clock: &TestClock, host: &str) -> Resolved {
    IdentityService::resolve(
        &**store,
        clock,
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

/// A timestamp as both backends store and compare it (SQLite compares the text).
fn ts_lit(t: OffsetDateTime) -> String {
    t.format(time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z"
    ))
    .unwrap()
}

/// One fixture row of the count-parity test, as stored (sender already resolved).
struct Row {
    kind: WakeKind,
    outcome: WakeOutcome,
    session: SessionId,
    task: Option<TaskId>,
    from: Option<AgentId>,
    trigger: WakeTrigger,
    detail: Option<&'static str>,
    at: OffsetDateTime,
}

store_matrix_raw!(
    attempt_counts_match_every_filter_combination,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = TestClock::new(T0);
        let a = agent_on(&store, &clock, "host-a").await;
        let b = agent_on(&store, &clock, "host-b").await;
        let c = agent_on(&store, &clock, "host-c").await;
        let (agent_a, agent_b, agent_c) = (a.agent.id, b.agent.id, c.agent.id);
        let (s1, s2) = (a.session.id, c.session.id);
        let project = a.project.as_ref().unwrap().id;
        let t1 = task_in(project, "one", T0);
        let t2 = task_in(project, "two", T0);
        insert(&store, &t1).await;
        insert(&store, &t2).await;
        let (t1, t2) = (t1.id, t2.id);
        let m = |n: i64| T0 + Duration::minutes(n);
        let sent = WakeOutcome::Sent;
        let wake = WakeKind::Wake;
        use WakeTrigger::{AutonomyPickup, HumanPost, PeerPost};
        // Logged while `a` is its own agent: rows from `a` keep `a`.
        let before = [
            Row {
                kind: wake,
                outcome: sent,
                session: s1,
                task: Some(t1),
                from: Some(agent_a),
                trigger: PeerPost,
                detail: None,
                at: m(0),
            },
            Row {
                kind: wake,
                outcome: sent,
                session: s1,
                task: Some(t1),
                from: Some(agent_b),
                trigger: PeerPost,
                detail: None,
                at: m(10),
            },
            Row {
                kind: wake,
                outcome: sent,
                session: s1,
                task: Some(t2),
                from: Some(agent_c),
                trigger: AutonomyPickup,
                detail: None,
                at: m(20),
            },
            Row {
                kind: wake,
                outcome: sent,
                session: s1,
                task: None,
                from: None,
                trigger: HumanPost,
                detail: Some("coalesced"),
                at: m(30),
            },
            Row {
                kind: wake,
                outcome: sent,
                session: s1,
                task: Some(t1),
                from: None,
                trigger: HumanPost,
                detail: Some("busy"),
                at: m(40),
            },
            Row {
                kind: WakeKind::Headless,
                outcome: sent,
                session: s1,
                task: Some(t1),
                from: None,
                trigger: HumanPost,
                detail: None,
                at: m(45),
            },
            Row {
                kind: wake,
                outcome: sent,
                session: s2,
                task: Some(t1),
                from: Some(agent_a),
                trigger: PeerPost,
                detail: None,
                at: m(50),
            },
            Row {
                kind: wake,
                outcome: WakeOutcome::Failed,
                session: s1,
                task: Some(t1),
                from: Some(agent_a),
                trigger: PeerPost,
                detail: None,
                at: m(55),
            },
        ];
        let log = |r: &Row| {
            let mut w = attempt(r.session, r.trigger, r.outcome, r.at);
            w.kind = r.kind;
            w.task_id = r.task;
            w.from_agent_id = r.from;
            w.detail = r.detail.map(str::to_string);
            w
        };
        for r in &before {
            store.insert_wake_attempt(&log(r)).await.unwrap();
        }
        // `a` is merged into `b`: older rows still name `a`, a row logged from `a` from now on
        // names `b` (the insert resolves the sender).
        raw.execute(&format!(
            "UPDATE agents SET merged_into = '{agent_b}' WHERE id = '{agent_a}'"
        ))
        .await;
        let after = Row {
            kind: wake,
            outcome: sent,
            session: s1,
            task: Some(t2),
            from: Some(agent_a),
            trigger: PeerPost,
            detail: Some("coalesced"),
            at: m(60),
        };
        store.insert_wake_attempt(&log(&after)).await.unwrap();
        let stored: Vec<Row> = before
            .into_iter()
            .chain([Row {
                from: Some(agent_b),
                ..after
            }])
            .collect();
        let canon = |x: AgentId| if x == agent_a { agent_b } else { x };

        let q = |session,
                 task,
                 from_agent,
                 triggers: Option<Vec<WakeTrigger>>,
                 per_prompt,
                 since,
                 outcome| AttemptQuery {
            kind: wake,
            outcome,
            session,
            task,
            from_agent,
            triggers,
            since,
            per_prompt,
        };
        // A few answers worked out by hand.
        let s1_sent = |from, triggers| q(Some(s1), None, from, triggers, false, T0, sent);
        assert_eq!(
            store
                .count_wake_attempts(&s1_sent(None, None))
                .await
                .unwrap(),
            6
        );
        // `a` resolves to `b`: the row from `a`, the row from `b`, the row logged from `a` after.
        assert_eq!(
            store
                .count_wake_attempts(&s1_sent(Some(agent_a), None))
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            store
                .count_wake_attempts(&s1_sent(Some(agent_b), None))
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            store
                .count_wake_attempts(&s1_sent(Some(agent_c), None))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .count_wake_attempts(&s1_sent(Some(AgentId::new()), None))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .count_wake_attempts(&q(Some(s1), Some(t1), None, None, false, m(10), sent))
                .await
                .unwrap(),
            2,
            "`since` is inclusive"
        );
        assert_eq!(
            store
                .count_wake_attempts(&q(Some(s1), None, None, None, true, T0, sent))
                .await
                .unwrap(),
            4,
            "per prompt skips the two coalesced rows"
        );

        // Every combination, against a model of the rule and against the statement the store
        // ran before it built its SQL per filter (the correlated `COALESCE` comparison).
        let sessions = [None, Some(s1), Some(s2)];
        let tasks = [None, Some(t1), Some(t2)];
        let froms = [
            None,
            Some(agent_a),
            Some(agent_b),
            Some(agent_c),
            Some(AgentId::new()),
        ];
        let trigger_sets = [
            None,
            Some(vec![PeerPost]),
            Some(vec![HumanPost, AutonomyPickup]),
            Some(vec![]),
        ];
        let sinces = [T0, m(10), m(11), m(60), m(61)];
        let mut checked = 0;
        for session in sessions {
            for task in tasks {
                for from in froms {
                    for triggers in &trigger_sets {
                        for per_prompt in [false, true] {
                            for since in sinces {
                                for outcome in [sent, WakeOutcome::Failed] {
                                    let query = q(
                                        session,
                                        task,
                                        from,
                                        triggers.clone(),
                                        per_prompt,
                                        since,
                                        outcome,
                                    );
                                    let want = stored
                                        .iter()
                                        .filter(|r| {
                                            r.kind == wake
                                                && r.outcome == outcome
                                                && r.at >= since
                                                && session.is_none_or(|s| r.session == s)
                                                && task.is_none_or(|t| r.task == Some(t))
                                                && from.is_none_or(|f| {
                                                    r.from.map(canon) == Some(canon(f))
                                                })
                                                && triggers
                                                    .as_ref()
                                                    .is_none_or(|ts| ts.contains(&r.trigger))
                                                && !(per_prompt && r.detail == Some("coalesced"))
                                        })
                                        .count()
                                        as u32;
                                    let got = store.count_wake_attempts(&query).await.unwrap();
                                    assert_eq!(got, want, "{query:?}");
                                    let listed = store.wake_attempts(&query, 100).await.unwrap();
                                    assert_eq!(listed.len() as u32, want, "listed {query:?}");
                                    let opt = |v: Option<String>| {
                                        v.map_or("NULL".to_string(), |v| format!("'{v}'"))
                                    };
                                    let trig = triggers.as_ref().map(|ts| {
                                        ts.iter()
                                            .map(|t| format!("'{}'", t.as_str()))
                                            .collect::<Vec<_>>()
                                            .join(",")
                                    });
                                    let old = format!(
                                        "SELECT COUNT(*) FROM wake_attempts
                                      WHERE kind = 'wake' AND outcome = '{outcome}'
                                        AND created_at >= '{since}'
                                        AND ({session} IS NULL OR session_id = {session})
                                        AND ({task} IS NULL OR task_id = {task})
                                        AND ({from} IS NULL
                                             OR COALESCE((SELECT merged_into FROM agents
                                                           WHERE id = from_agent_id),
                                                         from_agent_id)
                                                = COALESCE((SELECT merged_into FROM agents
                                                             WHERE id = {from}), {from}))
                                        AND {trig}
                                        AND ({not_per_prompt} OR detail IS NULL
                                             OR detail <> 'coalesced')",
                                        outcome = outcome.as_str(),
                                        since = ts_lit(since),
                                        session = opt(session.map(|s| s.to_string())),
                                        task = opt(task.map(|t| t.to_string())),
                                        from = opt(from.map(|f| f.to_string())),
                                        trig = match trig {
                                            None => "1 = 1".to_string(),
                                            Some(list) if list.is_empty() => "1 = 0".to_string(),
                                            Some(list) => format!("trigger IN ({list})"),
                                        },
                                        not_per_prompt = if per_prompt { "1 = 0" } else { "1 = 1" },
                                    );
                                    // Postgres needs the NULL literals typed to compare them.
                                    let old = if raw.is_sqlite() {
                                        old
                                    } else {
                                        old.replace("(NULL IS NULL", "(NULL::uuid IS NULL")
                                    };
                                    assert_eq!(
                                        raw.count(&old).await,
                                        i64::from(want),
                                        "old rule {query:?}"
                                    );
                                    checked += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 3 * 3 * 5 * 4 * 2 * 5 * 2);
    }
);

// The session-filtered counts (the caps every routed call reads) are index ranges, not
// scans of the whole log. The statements here have the shape the store builds for those
// reads (`push_attempt_filter`): session only, and session + sender + triggers.
store_matrix_raw!(
    session_attempt_counts_use_an_index,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let session = a.session.id;
        let from = a.agent.id;
        for n in 0..50 {
            let mut w = attempt(
                if n % 5 == 0 {
                    session
                } else {
                    agent(&store, &clock).await.session.id
                },
                WakeTrigger::PeerPost,
                WakeOutcome::Sent,
                T0 + Duration::minutes(n),
            );
            w.from_agent_id = Some(from);
            store.insert_wake_attempt(&w).await.unwrap();
        }
        let since = ts_lit(T0 + Duration::minutes(10));
        match &raw {
            common::RawDb::Sqlite(pool) => {
                let scope: String = sqlx::query_scalar("SELECT id FROM scopes")
                    .fetch_one(pool)
                    .await
                    .unwrap();
                let sender = format!(
                    "from_agent_id IN (
                    WITH c(id) AS (SELECT COALESCE(
                        (SELECT merged_into FROM agents WHERE scope_id = '{scope}'
                            AND id = '{from}'), '{from}'))
                    SELECT a.id FROM agents a, c WHERE a.scope_id = '{scope}'
                       AND (a.merged_into = c.id OR (a.merged_into IS NULL AND a.id = c.id))
                    UNION ALL
                    SELECT c.id FROM c WHERE NOT EXISTS
                        (SELECT 1 FROM agents WHERE scope_id = '{scope}' AND id = c.id))"
                );
                for extra in [
                    String::new(),
                    format!(" AND {sender} AND trigger IN ('peer_post', 'human_post')"),
                ] {
                    let sql = format!(
                        "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM wake_attempts
                      WHERE scope_id = '{scope}' AND kind = 'wake' AND outcome = 'sent'
                        AND created_at >= '{since}' AND session_id = '{session}'{extra}"
                    );
                    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
                        .fetch_all(pool)
                        .await
                        .unwrap();
                    let plan: Vec<String> = rows
                        .iter()
                        .map(|r| sqlx::Row::get::<String, _>(r, "detail"))
                        .collect();
                    let plan = plan.join(" | ");
                    assert!(!plan.contains("SCAN wake_attempts"), "{plan}");
                    assert!(
                        plan.contains("wake_attempts USING INDEX wake_attempts_scope_session")
                            || plan.contains("wake_attempts USING INDEX wake_attempts_from_agent"),
                        "{plan}"
                    );
                }
            }
            #[cfg(feature = "pg-tests")]
            common::RawDb::Postgres(pool) => {
                let mut conn = pool.acquire().await.unwrap();
                sqlx::query("ANALYZE wake_attempts")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                sqlx::query("SET enable_seqscan = off")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "EXPLAIN SELECT COUNT(*) FROM wake_attempts
                  WHERE scope_id = axl_current_scope() AND kind = 'wake' AND outcome = 'sent'
                    AND created_at >= '{since}' AND session_id = '{session}'"
                )))
                .fetch_all(&mut *conn)
                .await
                .unwrap();
                sqlx::query("RESET enable_seqscan")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                let plan = plan.join("\n");
                assert!(plan.contains("wake_attempts_scope_session"), "{plan}");
                assert!(!plan.contains("Seq Scan"), "{plan}");
            }
        }
    }
);

store_matrix!(prune_deletes_only_rows_before_the_cutoff, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let session = a.session.id;
    let cutoff = T0 - Duration::days(30);
    let at = [
        cutoff - Duration::days(10),
        cutoff - Duration::days(1),
        cutoff - Duration::seconds(1),
        cutoff - Duration::microseconds(1),
        cutoff - Duration::days(2),
        cutoff,
        cutoff + Duration::seconds(1),
        T0,
    ];
    for t in at {
        store
            .insert_wake_attempt(&attempt(
                session,
                WakeTrigger::HumanPost,
                WakeOutcome::Sent,
                t,
            ))
            .await
            .unwrap();
    }
    let all = AttemptQuery {
        kind: WakeKind::Wake,
        outcome: WakeOutcome::Sent,
        session: Some(session),
        task: None,
        from_agent: None,
        triggers: None,
        since: OffsetDateTime::UNIX_EPOCH,
        per_prompt: false,
    };
    // Five rows are older; batches of two take three statements.
    assert_eq!(store.prune_wake_attempts(cutoff, 2).await.unwrap(), 5);
    let left = store.wake_attempts(&all, 100).await.unwrap();
    let mut left: Vec<OffsetDateTime> = left.into_iter().map(|w| w.at).collect();
    left.sort();
    assert_eq!(left, vec![cutoff, cutoff + Duration::seconds(1), T0]);
    // Nothing left to prune: zero, and a batch exactly the size of what is left ends too.
    assert_eq!(store.prune_wake_attempts(cutoff, 2).await.unwrap(), 0);
    assert_eq!(
        store
            .prune_wake_attempts(T0 + Duration::seconds(1), 3)
            .await
            .unwrap(),
        3
    );
    assert_eq!(store.count_wake_attempts(&all).await.unwrap(), 0);
});

// The retention sweep's batch delete finds the oldest rows through the
// `(scope_id, created_at)` index, not a scan of the log. The statements have the shape
// `prune_wake_attempts` runs.
store_matrix_raw!(
    prune_batches_use_the_age_index,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        for n in 0..50 {
            store
                .insert_wake_attempt(&attempt(
                    a.session.id,
                    WakeTrigger::HumanPost,
                    WakeOutcome::Sent,
                    T0 + Duration::minutes(n),
                ))
                .await
                .unwrap();
        }
        let cutoff = ts_lit(T0 + Duration::minutes(10));
        match &raw {
            common::RawDb::Sqlite(pool) => {
                let scope: String = sqlx::query_scalar("SELECT id FROM scopes")
                    .fetch_one(pool)
                    .await
                    .unwrap();
                let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "EXPLAIN QUERY PLAN DELETE FROM wake_attempts WHERE rowid IN (
                     SELECT rowid FROM wake_attempts
                      WHERE scope_id = '{scope}' AND created_at < '{cutoff}' LIMIT 5000)"
                )))
                .fetch_all(pool)
                .await
                .unwrap();
                let plan = rows
                    .iter()
                    .map(|r| sqlx::Row::get::<String, _>(r, "detail"))
                    .collect::<Vec<_>>()
                    .join(" | ");
                assert!(
                plan.contains(
                    "USING COVERING INDEX wake_attempts_scope_created (scope_id=? AND created_at<?)"
                ) || plan.contains("USING INDEX wake_attempts_scope_created (scope_id=? AND created_at<?)"),
                "{plan}"
            );
            }
            #[cfg(feature = "pg-tests")]
            common::RawDb::Postgres(pool) => {
                let mut conn = pool.acquire().await.unwrap();
                sqlx::query("ANALYZE wake_attempts")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                sqlx::query("SET enable_seqscan = off")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "EXPLAIN DELETE FROM wake_attempts WHERE ctid IN (
                     SELECT ctid FROM wake_attempts
                      WHERE scope_id = axl_current_scope() AND created_at < '{cutoff}'
                      LIMIT 5000)"
                )))
                .fetch_all(&mut *conn)
                .await
                .unwrap();
                sqlx::query("RESET enable_seqscan")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                let plan = plan.join("\n");
                assert!(plan.contains("wake_attempts_scope_created"), "{plan}");
            }
        }
    }
);

// `last_wake_sent` (read under the routing lock) is a range of the scoped session index,
// even on a connection that bypasses row-level security (the raw test pool): the store binds
// the scope itself. The statements have the shape `last_wake_sent` runs.
store_matrix_raw!(
    last_wake_sent_uses_the_scoped_index,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let session = a.session.id;
        for n in 0..50 {
            let s = if n % 5 == 0 {
                session
            } else {
                agent(&store, &clock).await.session.id
            };
            store
                .insert_wake_attempt(&attempt(
                    s,
                    WakeTrigger::HumanPost,
                    WakeOutcome::Sent,
                    T0 + Duration::minutes(n),
                ))
                .await
                .unwrap();
        }
        match &raw {
            common::RawDb::Sqlite(pool) => {
                let scope: String = sqlx::query_scalar("SELECT id FROM scopes")
                    .fetch_one(pool)
                    .await
                    .unwrap();
                let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "EXPLAIN QUERY PLAN SELECT id FROM wake_attempts
                  WHERE scope_id = '{scope}' AND session_id = '{session}' AND kind = 'wake'
                    AND outcome = 'sent'
                  ORDER BY created_at DESC, id DESC LIMIT 1"
                )))
                .fetch_all(pool)
                .await
                .unwrap();
                let plan = rows
                    .iter()
                    .map(|r| sqlx::Row::get::<String, _>(r, "detail"))
                    .collect::<Vec<_>>()
                    .join(" | ");
                assert!(
                    plan.contains(
                        "USING INDEX wake_attempts_scope_session (scope_id=? AND session_id=?)"
                    ),
                    "{plan}"
                );
            }
            #[cfg(feature = "pg-tests")]
            common::RawDb::Postgres(pool) => {
                let mut conn = pool.acquire().await.unwrap();
                sqlx::query("ANALYZE wake_attempts")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                sqlx::query("SET enable_seqscan = off")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "EXPLAIN SELECT id FROM wake_attempts
                  WHERE scope_id = axl_current_scope() AND session_id = '{session}'
                    AND kind = 'wake' AND outcome = 'sent'
                  ORDER BY created_at DESC, id DESC LIMIT 1"
                )))
                .fetch_all(&mut *conn)
                .await
                .unwrap();
                sqlx::query("RESET enable_seqscan")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                let plan = plan.join("\n");
                assert!(plan.contains("wake_attempts_scope_session"), "{plan}");
                assert!(
                    plan.contains(
                        "Index Cond: ((scope_id = axl_current_scope()) AND (session_id ="
                    ),
                    "{plan}"
                );
            }
        }
    }
);

// `wake_tick_due` is true exactly when one of the tick's steps has something to act on:
// a lapsed receiver lease, a lapsed reservation, a deferred wake or a queued task.
store_matrix!(
    wake_tick_due_follows_each_step,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let project = a.project.as_ref().unwrap().id;
        let session = a.session.id;
        let later = T0 + Duration::hours(2);
        assert!(!store.wake_tick_due(T0).await.unwrap(), "idle");

        // An unsanctioned task is never queued, lapsed or not.
        let mut unsanctioned = task_in(project, "unsanctioned", T0);
        unsanctioned.status = TaskStatus::Claimed;
        unsanctioned.owner_session_id = Some(session);
        unsanctioned.owner_agent_id = Some(a.agent.id);
        unsanctioned.lease_expires_at = Some(T0 + Duration::minutes(1));
        insert(&store, &unsanctioned).await;
        assert!(!store.wake_tick_due(later).await.unwrap());

        // A receiver lease: due once it lapsed, until it is cleared.
        store
            .claim_receiver(axle::store::ClaimReceiver {
                session,
                receiver: "w1".into(),
                until: T0 + Duration::minutes(30),
                replace: false,
                now: T0,
            })
            .await
            .unwrap();
        assert!(!store.wake_tick_due(T0).await.unwrap());
        let at = T0 + Duration::minutes(30);
        assert!(store.wake_tick_due(at).await.unwrap());
        assert_eq!(store.expire_receivers(at).await.unwrap(), vec![session]);
        assert!(!store.wake_tick_due(later).await.unwrap());

        // A reservation: due once it lapsed, until it expires.
        store
            .report_turn(
                session,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                T0 - Duration::minutes(1),
            )
            .await
            .unwrap();
        store.touch_heartbeat(session, T0).await.unwrap();
        assert!(
            store
                .reserve_session(&axle::store::Reservation {
                    session,
                    task: None,
                    now: T0,
                    until: T0 + Duration::minutes(2),
                    live_since: T0 - Duration::seconds(90),
                    idle_before: T0 - Duration::seconds(5),
                    new_job: false,
                    claim_cap: 1,
                    allow_unsanctioned: false,
                })
                .await
                .unwrap()
        );
        assert!(!store.wake_tick_due(T0).await.unwrap());
        let at = T0 + Duration::minutes(2);
        assert!(store.wake_tick_due(at).await.unwrap());
        assert_eq!(store.expire_reservations(at).await.unwrap().len(), 1);
        assert!(!store.wake_tick_due(later).await.unwrap());

        // A deferred wake: due while it waits.
        let pending = axle::store::PendingWake {
            session,
            task: None,
            trigger: WakeTrigger::PeerPost,
            from: None,
            at: T0,
        };
        assert!(store.defer_wake(&pending).await.unwrap());
        assert!(store.wake_tick_due(T0).await.unwrap());
        assert!(store.drop_pending_wake(session, None).await.unwrap());
        assert!(!store.wake_tick_due(T0).await.unwrap());

        // A sanctioned claimed task: queued (and due) once its lease lapsed.
        let mut claimed = task_in(project, "claimed", T0);
        claimed.sanctioned = true;
        claimed.status = TaskStatus::Claimed;
        claimed.owner_session_id = Some(session);
        claimed.owner_agent_id = Some(a.agent.id);
        claimed.lease_expires_at = Some(T0 + Duration::minutes(10));
        insert(&store, &claimed).await;
        assert!(!store.wake_tick_due(T0).await.unwrap());
        assert!(store.list_queued(T0).await.unwrap().is_empty());
        let at = T0 + Duration::minutes(10);
        assert!(store.wake_tick_due(at).await.unwrap());
        assert_eq!(store.list_queued(at).await.unwrap().len(), 1);

        // An open sanctioned task is queued at once.
        let mut open = task_in(project, "open", T0);
        open.sanctioned = true;
        insert(&store, &open).await;
        assert!(store.wake_tick_due(T0).await.unwrap());
        assert_eq!(store.list_queued(T0).await.unwrap().len(), 1);
    }
);

store_matrix!(defer_wakes_matches_defer_wake_per_row, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::PendingWake;
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let b = agent(&store, &clock).await;
    let project = a.agent.project_id.unwrap();
    let t = task_in(project, "t", T0);
    insert(&store, &t).await;
    let wake = |session: SessionId, task: Option<TaskId>, trigger, at| PendingWake {
        session,
        task,
        trigger,
        from: None,
        at,
    };
    // An empty batch writes nothing.
    assert!(store.defer_wakes(&[]).await.unwrap().is_empty());
    assert!(store.pending_wakes(None).await.unwrap().is_empty());
    // Rows already there (a's task row, b's inbox row) are replaced, not new; the others are.
    store
        .defer_wake(&wake(a.session.id, Some(t.id), WakeTrigger::Queue, T0))
        .await
        .unwrap();
    store
        .defer_wake(&wake(b.session.id, None, WakeTrigger::Queue, T0))
        .await
        .unwrap();
    let later = T0 + Duration::minutes(1);
    let batch = [
        wake(a.session.id, Some(t.id), WakeTrigger::NewTask, later),
        wake(a.session.id, None, WakeTrigger::NewTask, later),
        wake(b.session.id, None, WakeTrigger::HumanPost, later),
        wake(b.session.id, Some(t.id), WakeTrigger::NewTask, later),
    ];
    assert_eq!(
        store.defer_wakes(&batch).await.unwrap(),
        vec![false, true, false, true]
    );
    let mut stored = store.pending_wakes(None).await.unwrap();
    let mut want = batch.to_vec();
    let key = |w: &PendingWake| (w.session, w.task);
    stored.sort_by_key(key);
    want.sort_by_key(key);
    assert_eq!(stored, want);
});

store_matrix!(
    pending_wake_effect_holds_and_stale_generations_are_fenced,
    |store: Arc<dyn Store>| async move {
        use axle::store::{
            EffectClaim, PendingWake, PendingWakeEffectOutcome, PendingWakeEffectSettlement,
        };

        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let b = agent(&store, &clock).await;
        let task = task_in(a.agent.project_id.unwrap(), "pending effect", T0);
        insert(&store, &task).await;
        let wake = PendingWake {
            session: a.session.id,
            task: Some(task.id),
            trigger: WakeTrigger::CiFailing,
            from: None,
            at: T0,
        };
        store.defer_wake(&wake).await.unwrap();

        let claim = EffectClaim {
            now: T0,
            lease: Duration::seconds(30),
            limit: 10,
        };
        let mut held = store
            .claim_pending_wake_effects(a.session.id, claim)
            .await
            .unwrap();
        assert_eq!(held.len(), 1);
        assert!(
            store
                .claim_pending_wake_effects(b.session.id, claim)
                .await
                .unwrap()
                .is_empty()
        );
        let effect = held.pop().unwrap();
        assert_eq!(effect.wake, wake);
        assert_eq!(effect.attempts, 1);

        let held_until = T0 + Duration::seconds(10);
        assert!(
            store
                .settle_pending_wake_effect(&PendingWakeEffectSettlement {
                    effect_id: effect.effect_id,
                    lease_token: effect.lease_token,
                    generation_at: effect.wake.at,
                    now: T0,
                    outcome: PendingWakeEffectOutcome::Hold {
                        next_attempt_at: held_until,
                    },
                })
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_pending_wake_effects(
                    a.session.id,
                    EffectClaim {
                        now: held_until - Duration::seconds(1),
                        ..claim
                    },
                )
                .await
                .unwrap()
                .is_empty()
        );
        let held_again = store
            .claim_pending_wake_effects(
                a.session.id,
                EffectClaim {
                    now: held_until,
                    ..claim
                },
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(held_again.attempts, 1, "holds refund their claim attempt");

        let newer = PendingWake {
            at: held_until + Duration::seconds(1),
            trigger: WakeTrigger::HumanPost,
            ..wake
        };
        store.defer_wake(&newer).await.unwrap();
        assert!(
            !store
                .settle_pending_wake_effect(&PendingWakeEffectSettlement {
                    effect_id: held_again.effect_id,
                    lease_token: held_again.lease_token,
                    generation_at: held_again.wake.at,
                    now: held_until,
                    outcome: PendingWakeEffectOutcome::Complete,
                })
                .await
                .unwrap()
        );
        let fresh = store
            .claim_pending_wake_effects(
                a.session.id,
                EffectClaim {
                    now: newer.at,
                    ..claim
                },
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(fresh.wake, newer);
        assert_eq!(
            fresh.attempts, 1,
            "a coalesced generation starts a fresh budget"
        );
        assert!(
            store
                .settle_pending_wake_effect(&PendingWakeEffectSettlement {
                    effect_id: fresh.effect_id,
                    lease_token: fresh.lease_token,
                    generation_at: fresh.wake.at,
                    now: newer.at,
                    outcome: PendingWakeEffectOutcome::Complete,
                })
                .await
                .unwrap()
        );
        assert!(
            store
                .pending_wakes(Some(a.session.id))
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(insert_wake_attempts_logs_every_row, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let b = agent(&store, &clock).await;
    store.insert_wake_attempts(&[]).await.unwrap();
    let mut rows = vec![
        attempt(a.session.id, WakeTrigger::NewTask, WakeOutcome::Sent, T0),
        attempt(
            b.session.id,
            WakeTrigger::NewTask,
            WakeOutcome::Deferred,
            T0,
        ),
    ];
    rows[1].detail = Some("busy".into());
    rows[1].from_agent_id = Some(a.agent.id);
    store.insert_wake_attempts(&rows).await.unwrap();
    let logged = store
        .wake_attempts(
            &AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Deferred,
                session: Some(b.session.id),
                task: None,
                from_agent: None,
                triggers: None,
                since: T0,
                per_prompt: false,
            },
            10,
        )
        .await
        .unwrap();
    assert_eq!(logged, vec![rows[1].clone()]);
    assert_eq!(
        store.last_wake_sent(a.session.id).await.unwrap(),
        Some(rows[0].clone())
    );
});

store_matrix!(
    wake_caps_count_each_session,
    |store: Arc<dyn Store>| async move {
        use axle::store::{WakeCapQuery, WakeCaps};
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let b = agent(&store, &clock).await;
        let idle = agent(&store, &clock).await;
        let project = a.agent.project_id.unwrap();
        let t = task_in(project, "t", T0);
        insert(&store, &t).await;
        let now = T0 + Duration::hours(2);
        let on = |mut r: WakeAttempt, task: Option<TaskId>, detail: Option<&str>| {
            r.task_id = task;
            r.detail = detail.map(Into::into);
            r
        };
        let sent = |s, at| attempt(s, WakeTrigger::Queue, WakeOutcome::Sent, at);
        let rows = [
            // a: one prompt this minute (and a coalesced row that is not one), one an hour
            // ago, one about the task within the gap.
            on(sent(a.session.id, now), None, None),
            on(sent(a.session.id, now), None, Some("coalesced")),
            on(
                sent(a.session.id, now - Duration::minutes(30)),
                Some(t.id),
                None,
            ),
            on(sent(a.session.id, now - Duration::minutes(90)), None, None),
            // ... and that task wake left unanswered: its reservation expired.
            on(
                attempt(
                    a.session.id,
                    WakeTrigger::Queue,
                    WakeOutcome::Expired,
                    now - Duration::minutes(28),
                ),
                Some(t.id),
                None,
            ),
            // b: a wake about the task refused long ago (no longer counts: it is retried
            // after an hour), one held within the hour (a busy session gave nothing up: no
            // count), one failed within the hour (counts), and a headless row that never
            // counts.
            on(
                attempt(b.session.id, WakeTrigger::Queue, WakeOutcome::Refused, T0),
                Some(t.id),
                None,
            ),
            on(
                attempt(
                    b.session.id,
                    WakeTrigger::Queue,
                    WakeOutcome::Held,
                    now - Duration::minutes(20),
                ),
                Some(t.id),
                None,
            ),
            on(
                attempt(
                    b.session.id,
                    WakeTrigger::Queue,
                    WakeOutcome::Failed,
                    now - Duration::minutes(50),
                ),
                Some(t.id),
                None,
            ),
            WakeAttempt {
                kind: WakeKind::Headless,
                ..sent(b.session.id, now)
            },
        ];
        store.insert_wake_attempts(&rows).await.unwrap();
        let q = WakeCapQuery {
            sessions: vec![a.session.id, b.session.id, idle.session.id],
            task: Some(t.id),
            minute_since: now - Duration::minutes(1),
            hour_since: now - Duration::hours(1),
            gap_since: now - Duration::minutes(45),
            unanswered_since: now - Duration::minutes(45),
        };
        let mut caps = store.wake_caps(&q).await.unwrap();
        caps.sort_by_key(|(s, _)| *s);
        let mut want = vec![
            (
                a.session.id,
                WakeCaps {
                    last_minute: 1,
                    last_hour: 2,
                    task_recent: 1,
                    task_gave_up: 0,
                    unanswered: 1,
                },
            ),
            (
                b.session.id,
                WakeCaps {
                    last_minute: 0,
                    last_hour: 0,
                    task_recent: 0,
                    task_gave_up: 1,
                    unanswered: 0,
                },
            ),
        ];
        want.sort_by_key(|(s, _)| *s);
        assert_eq!(caps, want);
        // Without a task, b's rows are about no asked-for task: zeroes; no sessions, no
        // rows.
        let caps = store
            .wake_caps(&WakeCapQuery {
                task: None,
                sessions: vec![b.session.id],
                ..q.clone()
            })
            .await
            .unwrap();
        assert_eq!(caps, vec![(b.session.id, WakeCaps::default())]);
        let none = WakeCapQuery {
            sessions: Vec::new(),
            ..q
        };
        assert!(store.wake_caps(&none).await.unwrap().is_empty());
    }
);

store_matrix!(wake_caps_count_unanswered_task_wakes, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::WakeCapQuery;
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let b = agent(&store, &clock).await;
    let project = a.agent.project_id.unwrap();
    let t = task_in(project, "t", T0);
    insert(&store, &t).await;
    let now = T0 + Duration::hours(2);
    let at = |s, outcome, mins: i64, task: Option<TaskId>, detail: Option<&str>| {
        let mut r = attempt(
            s,
            WakeTrigger::Queue,
            outcome,
            now - Duration::minutes(mins),
        );
        r.task_id = task;
        r.detail = detail.map(Into::into);
        r
    };
    let task = Some(t.id);
    let rows = [
        // a: an expired task wake outside the window, one answered (claimed after it),
        // then two unanswered ones; an undelivered one, a taskless one and a sent row count
        // for nothing.
        at(a.session.id, WakeOutcome::Expired, 20, task, None),
        at(a.session.id, WakeOutcome::Expired, 14, task, None),
        at(a.session.id, WakeOutcome::Claimed, 13, task, None),
        at(a.session.id, WakeOutcome::Expired, 10, task, None),
        at(a.session.id, WakeOutcome::Expired, 8, task, None),
        at(
            a.session.id,
            WakeOutcome::Expired,
            7,
            task,
            Some("undelivered"),
        ),
        at(a.session.id, WakeOutcome::Expired, 6, None, None),
        at(a.session.id, WakeOutcome::Sent, 5, task, None),
        // b: an old claim, then three expired task wakes, the last answered by a
        // delivery: none unanswered.
        at(b.session.id, WakeOutcome::Claimed, 70, task, None),
        at(b.session.id, WakeOutcome::Expired, 12, task, None),
        at(b.session.id, WakeOutcome::Expired, 10, task, None),
        at(b.session.id, WakeOutcome::Expired, 8, task, None),
        at(b.session.id, WakeOutcome::Delivered, 7, task, None),
    ];
    store.insert_wake_attempts(&rows).await.unwrap();
    let q = WakeCapQuery {
        sessions: vec![a.session.id, b.session.id],
        task: None,
        minute_since: now - Duration::minutes(1),
        hour_since: now - Duration::hours(1),
        gap_since: now - Duration::minutes(5),
        unanswered_since: now - Duration::minutes(15),
    };
    let caps: std::collections::HashMap<_, _> =
        store.wake_caps(&q).await.unwrap().into_iter().collect();
    assert_eq!(caps[&a.session.id].unanswered, 2);
    assert_eq!(caps[&b.session.id].unanswered, 0);
    // A task wake left unanswered after the delivery counts again.
    store
        .insert_wake_attempts(&[at(b.session.id, WakeOutcome::Expired, 3, task, None)])
        .await
        .unwrap();
    let caps: std::collections::HashMap<_, _> =
        store.wake_caps(&q).await.unwrap().into_iter().collect();
    assert_eq!(caps[&b.session.id].unanswered, 1);
});

store_matrix!(
    wake_caps_skip_held_and_count_refused_for_the_hour,
    |store: Arc<dyn Store>| async move {
        use axle::store::WakeCapQuery;
        let clock = TestClock::new(T0);
        let project = agent(&store, &clock).await.agent.project_id.unwrap();
        let t = task_in(project, "t", T0);
        insert(&store, &t).await;
        let now = T0 + Duration::hours(2);
        for (outcome, mins, want, why) in [
            (
                WakeOutcome::Held,
                10,
                0,
                "held: a busy session gave nothing up",
            ),
            (WakeOutcome::Refused, 10, 1, "refused: kept for the hour"),
            (
                WakeOutcome::Held,
                2,
                0,
                "held within the gap: still not given up",
            ),
        ] {
            let s = agent(&store, &clock).await.session.id;
            let mut r = attempt(
                s,
                WakeTrigger::Queue,
                outcome,
                now - Duration::minutes(mins),
            );
            r.task_id = Some(t.id);
            store.insert_wake_attempts(&[r]).await.unwrap();
            let q = WakeCapQuery {
                sessions: vec![s],
                task: Some(t.id),
                minute_since: now - Duration::minutes(1),
                hour_since: now - Duration::hours(1),
                gap_since: now - Duration::minutes(5),
                unanswered_since: now - Duration::minutes(15),
            };
            assert_eq!(
                store.wake_caps(&q).await.unwrap()[0].1.task_gave_up,
                want,
                "{why}"
            );
        }
    }
);

store_matrix!(
    adopt_orphaned_moves_held_tasks_and_their_wakes,
    |store: Arc<dyn Store>| async move {
        use axle::store::{OrphanAdoption, PendingWake};
        let clock = TestClock::new(T0);
        let old = agent(&store, &clock).await;
        let live = agent(&store, &clock).await;
        assert_eq!(old.agent.id, live.agent.id);
        let project = old.agent.project_id.unwrap();
        let held = |status, title| Task {
            status,
            owner_session_id: Some(old.session.id),
            owner_agent_id: Some(old.agent.id),
            ..task_in(project, title, T0)
        };
        let claimed = held(TaskStatus::Claimed, "claimed");
        let done = held(TaskStatus::Done, "done");
        insert(&store, &claimed).await;
        insert(&store, &done).await;
        for task in [Some(claimed.id), None] {
            store
                .defer_wake(&PendingWake {
                    session: old.session.id,
                    task,
                    trigger: WakeTrigger::ReviewActivity,
                    from: None,
                    at: T0,
                })
                .await
                .unwrap();
        }
        store.touch_heartbeat(old.session.id, T0).await.unwrap();
        store.touch_heartbeat(live.session.id, T0).await.unwrap();
        let adoption = |now: OffsetDateTime| OrphanAdoption {
            from: old.session.id,
            to: live.session.id,
            live_since: now - Duration::seconds(90),
            now,
        };
        // The old session still heartbeats: nothing moves.
        assert!(
            store
                .adopt_orphaned(&adoption(T0))
                .await
                .unwrap()
                .is_empty()
        );
        // It ended; the live one heartbeats.
        let now = T0 + Duration::minutes(5);
        store.touch_heartbeat(live.session.id, now).await.unwrap();
        assert_eq!(
            store.adopt_orphaned(&adoption(now)).await.unwrap(),
            vec![claimed.id]
        );
        let t = store.get_task(claimed.id).await.unwrap().unwrap();
        assert_eq!(t.owner_session_id, Some(live.session.id));
        assert_eq!(t.owner_agent_id, Some(old.agent.id));
        assert_eq!(t.version, claimed.version + 1);
        let d = store.get_task(done.id).await.unwrap().unwrap();
        assert_eq!(
            d.owner_session_id,
            Some(old.session.id),
            "a done task stays"
        );
        // The task's deferred wake moved; the taskless inbox wake stays with its session.
        let moved = store.pending_wakes(Some(live.session.id)).await.unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].task, Some(claimed.id));
        let left = store.pending_wakes(Some(old.session.id)).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].task, None);
        // Again: nothing left to move. A live `to` is required.
        assert!(
            store
                .adopt_orphaned(&adoption(now))
                .await
                .unwrap()
                .is_empty()
        );
        let later = now + Duration::minutes(10);
        assert!(
            store
                .adopt_orphaned(&OrphanAdoption {
                    from: live.session.id,
                    to: old.session.id,
                    ..adoption(later)
                })
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    release_stuck_turn_is_guarded,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        store
            .report_turn(
                a.session.id,
                Some(TurnState::Busy),
                Some(WakeChannel::ClaudeSocket),
                T0,
            )
            .await
            .unwrap();
        store.touch_tool_call(a.session.id, T0).await.unwrap();
        let now = T0 + Duration::minutes(40);
        // A tool call after the quiet point keeps it busy.
        store
            .touch_tool_call(a.session.id, T0 + Duration::minutes(20))
            .await
            .unwrap();
        let quiet = now - Duration::minutes(30);
        assert!(
            !store
                .release_stuck_turn(a.session.id, quiet, quiet, now)
                .await
                .unwrap()
        );
        // Quiet long enough: idle, reported at `now`.
        let later = T0 + Duration::minutes(60);
        assert!(
            store
                .release_stuck_turn(a.session.id, later - Duration::minutes(30), later, later)
                .await
                .unwrap()
        );
        let s = store.get_session(a.session.id).await.unwrap().unwrap();
        assert_eq!(
            (s.turn_state, s.turn_state_at),
            (TurnState::Idle, Some(later))
        );
        // The bridge's repeat of the old busy report is older: refused.
        store
            .report_turn_at(a.session.id, Some(TurnState::Busy), None, Some(T0), later)
            .await
            .unwrap();
        let s = store.get_session(a.session.id).await.unwrap().unwrap();
        assert_eq!(s.turn_state, TurnState::Idle);
        // Not busy any more: nothing to release.
        assert!(
            !store
                .release_stuck_turn(a.session.id, later, later, later)
                .await
                .unwrap()
        );
    }
);

/// A session busy since `T0`, its own turn reported at `reported`, its last tool call a
/// minute before `now`.
async fn busy_reported_at(
    store: &Arc<dyn Store>,
    clock: &TestClock,
    reported: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> Resolved {
    let a = agent(store, clock).await;
    store
        .report_turn_at(
            a.session.id,
            Some(TurnState::Busy),
            Some(WakeChannel::ClaudeSocket),
            reported,
            T0,
        )
        .await
        .unwrap();
    store
        .touch_tool_call(a.session.id, now - Duration::minutes(1))
        .await
        .unwrap();
    a
}

store_matrix!(
    release_stuck_turn_honours_the_own_turn_report_time,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let now = T0 + Duration::minutes(40);
        // Today's rule never fires here: the last tool call is newer than its cutoff.
        let quiet = now - Duration::minutes(60);
        let own_quiet = now - Duration::minutes(15);
        let busy = |reported| busy_reported_at(&store, &clock, reported, now);
        let release = |a: Resolved| {
            let store = store.clone();
            async move {
                store
                    .release_stuck_turn(a.session.id, quiet, own_quiet, now)
                    .await
                    .unwrap()
            }
        };
        // (a) An older client never reports its turn time: today's rule only.
        assert!(!release(busy(None).await).await);
        // (b) A fresh own-turn report keeps it busy.
        assert!(!release(busy(Some(own_quiet + Duration::minutes(5))).await).await);
        // (d) A foreground subagent (no output path) keeps a quiet turn busy.
        let fg = busy(Some(T0)).await;
        store
            .record_delegation(&axle::store::DelegationDispatch {
                session: fg.session.id,
                agent: fg.agent.id,
                project: fg.agent.project_id,
                call_id: Some("fg"),
                description: "build in the foreground",
                brief: "build it",
                model: None,
                subagent_type: Some("general-purpose"),
                isolation: None,
                task_hints: &[],
                launch: None,
                now: T0,
            })
            .await
            .unwrap();
        assert!(!release(fg).await);
        // (c) A quiet own turn is released, its report time set to now.
        let a = busy(Some(T0)).await;
        assert!(release(a.clone()).await);
        let s = store.get_session(a.session.id).await.unwrap().unwrap();
        assert_eq!(
            (s.turn_state, s.turn_state_at),
            (TurnState::Idle, Some(now))
        );
        store
            .report_turn_at(
                a.session.id,
                Some(TurnState::Busy),
                None,
                Some(now - Duration::seconds(1)),
                now,
            )
            .await
            .unwrap();
        let s = store.get_session(a.session.id).await.unwrap().unwrap();
        assert_eq!(
            s.turn_state,
            TurnState::Idle,
            "an older busy report is refused"
        );
    }
);

store_matrix!(defer_wake_keeping_leaves_a_kept_reason, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::PendingWake;
    let clock = TestClock::new(T0);
    let a = agent(&store, &clock).await;
    let t = task_in(a.agent.project_id.unwrap(), "t", T0);
    insert(&store, &t).await;
    let row = |trigger, at| PendingWake {
        session: a.session.id,
        task: Some(t.id),
        trigger,
        from: None,
        at,
    };
    assert!(
        store
            .defer_wake_keeping(&row(WakeTrigger::HumanPost, T0), &[])
            .await
            .unwrap()
    );
    // A trigger that must not replace the human's row leaves it as it is.
    let later = T0 + Duration::minutes(1);
    assert!(
        !store
            .defer_wake_keeping(
                &row(WakeTrigger::CiFailing, later),
                &[WakeTrigger::HumanPost]
            )
            .await
            .unwrap()
    );
    let rows = store.pending_wakes(Some(a.session.id)).await.unwrap();
    assert_eq!((rows[0].trigger, rows[0].at), (WakeTrigger::HumanPost, T0));
    // Not kept: replaced.
    store
        .defer_wake_keeping(&row(WakeTrigger::CiFailing, later), &[])
        .await
        .unwrap();
    let rows = store.pending_wakes(Some(a.session.id)).await.unwrap();
    assert_eq!(
        (rows[0].trigger, rows[0].at),
        (WakeTrigger::CiFailing, later)
    );
});

// A renewal extends only a live reservation for exactly the named task, and never shortens it.
store_matrix!(
    renew_reservation_guarded,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent_on(&store, &clock, "a").await;
        let b = agent_on(&store, &clock, "b").await;
        let c = agent_on(&store, &clock, "c").await;
        let project = a.project.as_ref().unwrap().id;
        let mut task = task_in(project, "held", T0);
        task.sanctioned = true;
        insert(&store, &task).await;
        let mut other = task_in(project, "other", T0);
        other.sanctioned = true;
        insert(&store, &other).await;
        for (session, task, until) in [
            (a.session.id, Some(task.id), T0 + Duration::minutes(2)),
            (b.session.id, Some(other.id), T0 + Duration::minutes(1)),
            (c.session.id, None, T0 + Duration::minutes(2)),
        ] {
            store
                .report_turn(
                    session,
                    Some(TurnState::Idle),
                    Some(WakeChannel::ClaudeSocket),
                    T0 - Duration::minutes(1),
                )
                .await
                .unwrap();
            store.touch_heartbeat(session, T0).await.unwrap();
            assert!(
                store
                    .reserve_session(&axle::store::Reservation {
                        session,
                        task,
                        now: T0,
                        until,
                        live_since: T0 - Duration::seconds(90),
                        idle_before: T0 - Duration::seconds(5),
                        new_job: false,
                        claim_cap: 1,
                        allow_unsanctioned: false,
                    })
                    .await
                    .unwrap()
            );
        }
        let now = T0 + Duration::minutes(1);
        let until = async |s: &Resolved| {
            store
                .get_session(s.session.id)
                .await
                .unwrap()
                .unwrap()
                .wake_until
        };
        let renew = async |s: &Resolved, t: Option<TaskId>, to: OffsetDateTime| {
            store
                .renew_session_reservation(s.session.id, t, now, to)
                .await
                .unwrap()
        };

        assert!(renew(&a, Some(task.id), T0 + Duration::minutes(4)).await);
        assert_eq!(until(&a).await, Some(T0 + Duration::minutes(4)));
        // An earlier `until` matches but does not shorten it.
        assert!(renew(&a, Some(task.id), T0 + Duration::minutes(3)).await);
        assert_eq!(until(&a).await, Some(T0 + Duration::minutes(4)));
        // The wrong task, or none, does not match.
        assert!(!renew(&a, Some(other.id), T0 + Duration::minutes(5)).await);
        assert!(!renew(&a, None, T0 + Duration::minutes(5)).await);
        assert_eq!(until(&a).await, Some(T0 + Duration::minutes(4)));
        // A lapsed reservation (`wake_until <= now`) is not revived.
        assert!(!renew(&b, Some(other.id), T0 + Duration::minutes(5)).await);
        assert_eq!(until(&b).await, Some(T0 + Duration::minutes(1)));
        // A task-less reservation matches `None` only.
        assert!(!renew(&c, Some(task.id), T0 + Duration::minutes(5)).await);
        assert!(renew(&c, None, T0 + Duration::minutes(5)).await);
        assert_eq!(until(&c).await, Some(T0 + Duration::minutes(5)));

        store.expire_reservations(now).await.unwrap();
        assert_eq!(until(&b).await, None);
        assert_eq!(
            store.wake_due_at(now).await.unwrap(),
            Some(T0 + Duration::minutes(4)),
            "the next tick is due at the renewed time"
        );
    }
);

// A parent whose every child is delivering or done has no work of its own: the queue does
// not list it, tick for it, count it or reserve a session for it. A leaf, a parent with an
// actionable child and a parent with an open PR of its own stay routable.
store_matrix!(
    parent_queue_eligibility,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(T0);
        let a = agent(&store, &clock).await;
        let project = a.agent.project_id.unwrap();
        let session = a.session.id;
        let child = |parent: &Task, title: &str, status: TaskStatus| {
            let mut c = task_in(project, title, T0);
            c.parent_id = Some(parent.id);
            c.status = status;
            c
        };
        let mut idle = task_in(project, "delivered parent", T0);
        idle.sanctioned = true;
        insert(&store, &idle).await;
        insert(&store, &child(&idle, "done", TaskStatus::Done)).await;
        insert(&store, &child(&idle, "delivering", TaskStatus::Delivering)).await;
        assert!(store.list_queued(T0).await.unwrap().is_empty());
        assert!(!store.wake_tick_due(T0).await.unwrap());
        assert_eq!(store.metrics_counts(T0, T0).await.unwrap().queued_tasks, 0);
        store
            .report_turn(
                session,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                T0 - Duration::minutes(1),
            )
            .await
            .unwrap();
        store.touch_heartbeat(session, T0).await.unwrap();
        let reserve = |task: TaskId| axle::store::Reservation {
            session,
            task: Some(task),
            now: T0,
            until: T0 + Duration::minutes(2),
            live_since: T0 - Duration::seconds(90),
            idle_before: T0 - Duration::seconds(5),
            new_job: true,
            claim_cap: 1,
            allow_unsanctioned: false,
        };
        assert!(!store.reserve_session(&reserve(idle.id)).await.unwrap());

        let mut leaf = task_in(project, "leaf", T0);
        leaf.sanctioned = true;
        insert(&store, &leaf).await;
        let mut busy = task_in(project, "parent with work", T0);
        busy.sanctioned = true;
        insert(&store, &busy).await;
        insert(&store, &child(&busy, "done", TaskStatus::Done)).await;
        insert(&store, &child(&busy, "open", TaskStatus::Open)).await;
        // A parent whose children are done but whose own PR is still open has work: its
        // own CI or conflict fix.
        let mut own_pr = task_in(project, "parent with its own PR", T0);
        own_pr.sanctioned = true;
        insert(&store, &own_pr).await;
        insert(&store, &child(&own_pr, "done", TaskStatus::Done)).await;
        store
            .link_pr(&axle::store::LinkPrRequest {
                task: own_pr.id,
                pr: axle::store::NewTaskPr {
                    repo: "reyemtech/axle".into(),
                    number: Some(7),
                    url: "https://github.com/reyemtech/axle/pull/7".into(),
                    linked_by: axle::domain::PrLinkedBy::Agent,
                    project_id: None,
                },
                actor: Actor::Human,
                token: None,
                now: T0,
            })
            .await
            .unwrap();
        let mut listed: Vec<TaskId> = store
            .list_queued(T0)
            .await
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect();
        listed.sort();
        let mut want = vec![leaf.id, busy.id, own_pr.id];
        want.sort();
        assert_eq!(listed, want);
        assert!(store.wake_tick_due(T0).await.unwrap());
        assert_eq!(store.metrics_counts(T0, T0).await.unwrap().queued_tasks, 3);
        assert!(store.reserve_session(&reserve(busy.id)).await.unwrap());
        assert!(
            store
                .clear_session_reservation(session, Some(busy.id))
                .await
                .unwrap()
        );
        assert!(store.reserve_session(&reserve(leaf.id)).await.unwrap());
        assert!(
            store
                .clear_session_reservation(session, Some(leaf.id))
                .await
                .unwrap()
        );
        assert!(store.reserve_session(&reserve(own_pr.id)).await.unwrap());
    }
);
