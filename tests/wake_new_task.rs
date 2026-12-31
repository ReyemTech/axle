//! Wakes for new work and direct messages: a new open task wakes every live session that
//! may claim it (idle ones now, busy ones when their turn ends, dropped once it is claimed),
//! and direct messages from the human or a peer wake the recipient (a peer's within the
//! peer guards).

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, Address, AgentId, Eligibility, Importance, SessionId, Task, TaskId, TurnState,
    WakeAttempt, WakeChannel, WakeKind, WakeOutcome, WakeTrigger,
};
use axle::events::{Event, EventBus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{MessageService, NewMessage};
use axle::service::tasks::{
    Caller, ClaimOutcome, Completion, FollowUp, FollowUpOutcome, NewRequest, NewTask, TaskService,
};
use axle::service::wake::WakeService;
use axle::store::{AttemptQuery, DelegationDispatch, PendingWake, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast;

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const PA: &str = "github.com/acme/a";
const PB: &str = "github.com/acme/b";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    wake: Arc<WakeService>,
    tasks: Arc<TaskService>,
    messages: Arc<MessageService>,
    events: broadcast::Receiver<Event>,
}

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap()
}

/// What a wake-log count matches (outcome `sent` unless given).
#[derive(Default, Clone, Copy)]
struct Count {
    outcome: Option<WakeOutcome>,
    session: Option<SessionId>,
    task: Option<TaskId>,
    from: Option<AgentId>,
    trigger: Option<WakeTrigger>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let bus = EventBus::new(store.clone(), clock.clone());
        let events = bus.subscribe();
        let cfg = config();
        let wake =
            Arc::new(WakeService::new(store.clone(), clock.clone(), &cfg).with_events(bus.clone()));
        let tasks = Arc::new(
            TaskService::from_config(store.clone(), clock.clone(), &cfg)
                .with_events(bus.clone())
                .with_wake(wake.clone()),
        );
        let messages = Arc::new(
            MessageService::new(store.clone(), clock.clone())
                .with_events(bus)
                .with_wake(wake.clone()),
        );
        Self {
            store,
            clock,
            wake,
            tasks,
            messages,
            events,
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    fn advance(&self, d: Duration) {
        self.clock.advance(d);
    }

    async fn session_of(&self, project: &str, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(project.into()),
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
                folder: None,
            },
        )
        .await
        .unwrap()
    }

    /// Makes `s` wakeable, heartbeating now and idle for the last 10 s.
    async fn idle(&self, s: &Resolved) {
        self.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                self.now() - Duration::seconds(10),
            )
            .await
            .unwrap();
        self.beat(s).await;
    }

    async fn beat(&self, s: &Resolved) {
        self.store
            .touch_heartbeat(s.session.id, self.now())
            .await
            .unwrap();
    }

    /// A live, wakeable session in the middle of a turn.
    async fn busy(&self, s: &Resolved) {
        self.idle(s).await;
        self.wake
            .on_turn(s.session.id, TurnState::Busy)
            .await
            .unwrap();
    }

    /// The turn ends, 6 s of idling (past the settle time) with a heartbeat, then the ticker.
    async fn go_idle_and_tick(&self, s: &Resolved) {
        self.wake
            .on_turn(s.session.id, TurnState::Idle)
            .await
            .unwrap();
        self.advance(Duration::seconds(6));
        self.beat(s).await;
        self.wake.tick().await.unwrap();
    }

    async fn project(&self, key: &str) -> axle::domain::ProjectId {
        self.store
            .upsert_project(key, key, self.now())
            .await
            .unwrap()
            .id
    }

    async fn setting(&self, key: &str, name: &str, value: serde_json::Value) {
        let project = self.project(key).await;
        axle::service::settings::set(
            &*self.store,
            self.now(),
            axle::settings::SettingScope::Project(project),
            name,
            &value,
        )
        .await
        .unwrap();
    }

    async fn create(&self, by: Caller<'_>, key: &str, new: NewTask) -> Task {
        let project_id = self.project(key).await;
        self.tasks
            .create(by, NewTask { project_id, ..new })
            .await
            .unwrap()
    }

    async fn human_task(&self, key: &str, title: &str) -> Task {
        self.create(
            Caller::Human,
            key,
            NewTask {
                title: title.into(),
                ..NewTask::default()
            },
        )
        .await
    }

    async fn count(&self, c: Count) -> u32 {
        self.store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: c.outcome.unwrap_or(WakeOutcome::Sent),
                session: c.session,
                task: c.task,
                from_agent: c.from,
                triggers: c.trigger.map(|t| vec![t]),
                since: T0 - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
    }

    /// `sent` wakes of `s` with `trigger`.
    async fn woken(&self, s: &Resolved, trigger: WakeTrigger) -> u32 {
        self.count(Count {
            session: Some(s.session.id),
            trigger: Some(trigger),
            ..Count::default()
        })
        .await
    }

    async fn pending(&self, s: &Resolved) -> Vec<PendingWake> {
        self.store.pending_wakes(Some(s.session.id)).await.unwrap()
    }

    /// The `WakeRequested` prompts published so far, for `session`.
    fn wakes(&mut self, session: SessionId) -> Vec<(Option<TaskId>, String)> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            if let Event::WakeRequested {
                session: s,
                task,
                text,
                ..
            } = e
                && s == session
            {
                out.push((task, text));
            }
        }
        out
    }

    async fn send(&self, by: &Resolved, to: Address, body: &str) {
        self.messages
            .send(&Actor::Agent(by.agent.id, by.session.id), message(to, body))
            .await
            .unwrap();
    }
}

fn message(to: Address, body: &str) -> NewMessage {
    NewMessage {
        to,
        subject: None,
        body: body.into(),
        importance: Importance::Normal,
        reply_to: None,
    }
}

// ---------------------------------------------------------------- new tasks

store_matrix!(
    new_task_wakes_idle_sessions_now_and_busy_ones_later,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let idle = env.session_of(PA, "i").await;
        let busy = env.session_of(PA, "b").await;
        let elsewhere = env.session_of(PB, "e").await;
        env.idle(&idle).await;
        env.busy(&busy).await;
        env.idle(&elsewhere).await;

        let task = env.human_task(PA, "fix the flaky test").await;
        assert_eq!(env.woken(&idle, WakeTrigger::NewTask).await, 1);
        let text = env
            .wakes(idle.session.id)
            .into_iter()
            .find(|(t, _)| *t == Some(task.id))
            .expect("a prompt naming the task")
            .1;
        assert!(
            text.contains(&format!("New task {} in {PA}", task.id)),
            "{text}"
        );
        assert!(
            text.contains("`task_claim` it if you can take it"),
            "{text}"
        );
        assert!(text.contains("If the claim fails, someone else has it, so stop."));
        // Busy: pending until its turn ends.
        assert_eq!(env.woken(&busy, WakeTrigger::NewTask).await, 0);
        let pending = env.pending(&busy).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].task, Some(task.id));
        assert_eq!(pending[0].trigger, WakeTrigger::NewTask);
        // Another project's agents are not told.
        assert_eq!(env.woken(&elsewhere, WakeTrigger::NewTask).await, 0);
        assert!(env.pending(&elsewhere).await.is_empty());

        // Idle again, it still waits: `idle` was woken first and has the reservation's
        // time to claim. Then it is woken too.
        env.go_idle_and_tick(&busy).await;
        assert_eq!(env.woken(&busy, WakeTrigger::NewTask).await, 0);
        assert_eq!(env.pending(&busy).await.len(), 1);
        env.advance(axle::service::wake::RESERVATION);
        env.beat(&busy).await;
        env.wake.tick().await.unwrap();
        assert_eq!(env.woken(&busy, WakeTrigger::NewTask).await, 1);
        assert!(env.pending(&busy).await.is_empty());
        let text = env
            .wakes(busy.session.id)
            .pop()
            .expect("the deferred prompt")
            .1;
        assert!(
            text.contains("`task_claim` it if you can take it"),
            "{text}"
        );
    }
);

store_matrix!(a_claim_drops_the_pending_new_task_wakes, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let first = env.session_of(PA, "f").await;
    let busy = env.session_of(PA, "b").await;
    let later = env.session_of(PA, "l").await;
    env.idle(&first).await;
    env.busy(&busy).await;
    env.busy(&later).await;

    let task = env.human_task(PA, "one job").await;
    assert_eq!(env.pending(&busy).await.len(), 1);
    assert!(matches!(
        env.tasks.claim(&first, task.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    assert!(env.pending(&busy).await.is_empty());
    assert!(env.pending(&later).await.is_empty());
    env.go_idle_and_tick(&busy).await;
    assert_eq!(env.woken(&busy, WakeTrigger::NewTask).await, 0);

    // A row that outlived its task's claim (written before the claim committed) is dropped
    // when it would fire, not sent.
    env.store
        .defer_wake(&PendingWake {
            session: later.session.id,
            task: Some(task.id),
            trigger: WakeTrigger::NewTask,
            from: None,
            at: env.now(),
        })
        .await
        .unwrap();
    env.go_idle_and_tick(&later).await;
    assert_eq!(env.woken(&later, WakeTrigger::NewTask).await, 0);
    assert!(env.pending(&later).await.is_empty());
});

store_matrix!(
    drop_task_pending_wakes_drops_only_that_trigger,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PA, "b").await;
        env.setting(PA, "work.wake_on_new_task", serde_json::json!(false))
            .await;
        let task = env.human_task(PA, "job").await;
        let other = env.human_task(PA, "other").await;
        let row = |session: SessionId, task: TaskId, trigger| PendingWake {
            session,
            task: Some(task),
            trigger,
            from: None,
            at: T0,
        };
        let s = &*env.store;
        s.defer_wake(&row(a.session.id, task.id, WakeTrigger::NewTask))
            .await
            .unwrap();
        s.defer_wake(&row(b.session.id, task.id, WakeTrigger::NewTask))
            .await
            .unwrap();
        s.defer_wake(&row(a.session.id, other.id, WakeTrigger::NewTask))
            .await
            .unwrap();
        s.defer_wake(&row(b.session.id, other.id, WakeTrigger::HumanPost))
            .await
            .unwrap();
        assert_eq!(
            s.drop_task_pending_wakes(task.id, WakeTrigger::NewTask)
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            s.drop_task_pending_wakes(other.id, WakeTrigger::NewTask)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            s.drop_task_pending_wakes(task.id, WakeTrigger::NewTask)
                .await
                .unwrap(),
            0
        );
        let left = s.pending_wakes(None).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].trigger, WakeTrigger::HumanPost);
    }
);

store_matrix!(two_woken_sessions_race_and_one_wins, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let s1 = env.session_of(PA, "one").await;
    let s2 = env.session_of(PA, "two").await;
    env.idle(&s1).await;
    env.idle(&s2).await;
    let task = env.human_task(PA, "only one of you").await;
    // Neither has a reading: one is woken first, the other once the first had its time.
    assert_eq!(
        env.woken(&s1, WakeTrigger::NewTask).await + env.woken(&s2, WakeTrigger::NewTask).await,
        1
    );
    env.advance(axle::service::wake::RESERVATION);
    env.beat(&s1).await;
    env.beat(&s2).await;
    env.wake.tick().await.unwrap();
    assert_eq!(env.woken(&s1, WakeTrigger::NewTask).await, 1);
    assert_eq!(env.woken(&s2, WakeTrigger::NewTask).await, 1);

    let (r1, r2) = tokio::join!(env.tasks.claim(&s1, task.id), env.tasks.claim(&s2, task.id));
    let outcomes = [r1.unwrap(), r2.unwrap()];
    let won = outcomes
        .iter()
        .filter(|o| matches!(o, ClaimOutcome::Claimed(_)))
        .count();
    let lost = outcomes
        .iter()
        .filter(|o| matches!(o, ClaimOutcome::AlreadyOwned { .. }))
        .count();
    assert_eq!((won, lost), (1, 1), "exactly one winner");
});

store_matrix!(the_creators_own_session_is_ranked_last, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.session_of(PA, "c").await;
    let peer = env.session_of(PA, "p").await;
    env.idle(&creator).await;
    env.idle(&peer).await;
    let task = env
        .create(
            Caller::Agent(&creator),
            PA,
            NewTask {
                title: "for someone else".into(),
                ..NewTask::default()
            },
        )
        .await;
    assert_eq!(env.woken(&creator, WakeTrigger::NewTask).await, 0);
    assert_eq!(env.pending(&creator).await.len(), 1);
    assert_eq!(env.woken(&peer, WakeTrigger::NewTask).await, 1);
    assert_eq!(
        env.count(Count {
            task: Some(task.id),
            trigger: Some(WakeTrigger::NewTask),
            ..Count::default()
        })
        .await,
        1
    );
});

store_matrix!(new_task_wakes_respect_eligibility, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let on_h1 = env.session_of(PA, "h1").await;
    let on_h2 = env.session_of(PA, "h2").await;
    let h2_busy = env.session_of(PA, "h2-busy").await;
    env.idle(&on_h1).await;
    env.idle(&on_h2).await;
    env.busy(&h2_busy).await;
    env.create(
        Caller::Human,
        PA,
        NewTask {
            title: "only on h1".into(),
            eligibility: Eligibility {
                harness: None,
                host: Some("h1".into()),
            },
            ..NewTask::default()
        },
    )
    .await;
    assert_eq!(env.woken(&on_h1, WakeTrigger::NewTask).await, 1);
    assert_eq!(env.woken(&on_h2, WakeTrigger::NewTask).await, 0);
    assert!(env.pending(&h2_busy).await.is_empty());
});

store_matrix!(
    new_task_fanout_includes_only_participating_projects,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let participant = env.session_of("github.com/acme/participant", "p").await;
        let unrelated = env.session_of("github.com/acme/unrelated", "u").await;
        env.idle(&participant).await;
        env.idle(&unrelated).await;
        let task = env
            .create(
                Caller::Human,
                PA,
                NewTask {
                    title: "spanning task".into(),
                    extra_projects: vec![participant.agent.project_id.unwrap()],
                    ..NewTask::default()
                },
            )
            .await;

        assert_eq!(env.woken(&participant, WakeTrigger::NewTask).await, 1);
        assert_eq!(env.woken(&unrelated, WakeTrigger::NewTask).await, 0);
        assert_eq!(
            env.store.task_projects(task.id).await.unwrap(),
            vec![participant.agent.project_id.unwrap()]
        );
    }
);

store_matrix!(the_setting_turns_new_task_wakes_off, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let idle = env.session_of(PA, "i").await;
    let busy = env.session_of(PA, "b").await;
    let other = env.session_of(PB, "o").await;
    env.idle(&idle).await;
    env.busy(&busy).await;
    env.idle(&other).await;
    env.setting(PA, "work.wake_on_new_task", serde_json::json!(false))
        .await;
    env.human_task(PA, "quiet one").await;
    assert_eq!(env.woken(&idle, WakeTrigger::NewTask).await, 0);
    assert!(env.pending(&busy).await.is_empty());
    // Off for that project only.
    env.human_task(PB, "loud one").await;
    assert_eq!(env.woken(&other, WakeTrigger::NewTask).await, 1);
});

store_matrix!(
    followups_from_task_complete_are_not_announced,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let worker = env.session_of(PA, "w").await;
        let peer = env.session_of(PA, "p").await;
        env.idle(&worker).await;
        let work = env.human_task(PA, "ship login").await;
        env.tasks.claim(&worker, work.id).await.unwrap();
        env.idle(&peer).await;
        let follow_up = |title: &str| FollowUp {
            title: title.into(),
            body: "left for later".into(),
        };
        let (_, filed) = env
            .tasks
            .complete_with_followups(
                &worker,
                work.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
                vec![follow_up("add audit log"), follow_up("rate-limit signup")],
            )
            .await
            .unwrap();
        assert_eq!(filed.len(), 2);
        for (_, outcome) in filed {
            let FollowUpOutcome::Created(id) = outcome else {
                panic!("expected Created, got {outcome:?}");
            };
            let t = env.store.get_task(id).await.unwrap().unwrap();
            assert_eq!(
                t.status,
                axle::domain::TaskStatus::Backlog,
                "parked for the human"
            );
            let c = Count {
                task: Some(id),
                trigger: Some(WakeTrigger::NewTask),
                ..Count::default()
            };
            assert_eq!(env.count(c).await, 0);
            assert_eq!(
                env.count(Count {
                    outcome: Some(WakeOutcome::Deferred),
                    ..c
                })
                .await,
                0
            );
        }
        assert_eq!(env.woken(&peer, WakeTrigger::NewTask).await, 0);
        assert!(env.pending(&peer).await.is_empty());

        // A low task from `task_create` still announces.
        let low = env
            .create(
                Caller::Agent(&worker),
                PA,
                NewTask {
                    title: "low but announced".into(),
                    priority: Some(axle::domain::Priority::Low),
                    ..NewTask::default()
                },
            )
            .await;
        assert_eq!(
            env.count(Count {
                task: Some(low.id),
                session: Some(peer.session.id),
                trigger: Some(WakeTrigger::NewTask),
                ..Count::default()
            })
            .await,
            1
        );
    }
);

store_matrix!(
    a_work_request_awaiting_approval_wakes_nobody,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let requester = env.session_of(PA, "r").await;
        let target = env.session_of(PB, "t").await;
        env.idle(&target).await;
        let project_id = env.project(PB).await;
        env.tasks
            .request(
                &requester,
                NewRequest {
                    project_id,
                    title: "do a thing in b".into(),
                    body: String::new(),
                    eligibility: Eligibility::default(),
                    importance: Importance::Normal,
                    parent_id: None,
                    priority: Default::default(),
                },
            )
            .await
            .unwrap();
        assert_eq!(env.woken(&target, WakeTrigger::NewTask).await, 0);
        assert!(env.pending(&target).await.is_empty());
    }
);

// ---------------------------------------------------------------- direct messages

store_matrix!(a_human_direct_message_wakes_the_agent, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let s1 = env.session_of(PA, "a").await;
    let s2 = env.session_of(PA, "a").await;
    assert_eq!(s1.agent.id, s2.agent.id);
    env.idle(&s1).await;
    env.idle(&s2).await;
    env.messages
        .send_as_human(message(Address::Agent(s1.agent.id), "a new thought"))
        .await
        .unwrap();
    let woken = env.woken(&s1, WakeTrigger::DirectMessage).await
        + env.woken(&s2, WakeTrigger::DirectMessage).await;
    assert_eq!(woken, 1, "one idle session of the agent");

    // Addressed to a session, while every session of the agent is busy: a pending wake,
    // sent when a turn ends.
    let other = env.session_of(PB, "b").await;
    env.busy(&other).await;
    env.messages
        .send_as_human(message(Address::Session(other.session.id), "when you can"))
        .await
        .unwrap();
    assert_eq!(env.woken(&other, WakeTrigger::DirectMessage).await, 0);
    assert_eq!(env.pending(&other).await.len(), 1);
    env.go_idle_and_tick(&other).await;
    assert_eq!(env.woken(&other, WakeTrigger::DirectMessage).await, 1);
});

store_matrix!(
    a_second_human_direct_message_to_an_idle_session_bypasses_the_session_cap,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let session = env.session_of(PA, "a").await;
        env.idle(&session).await;

        env.messages
            .send_as_human(message(Address::Agent(session.agent.id), "first thought"))
            .await
            .unwrap();
        env.wakes(session.session.id);
        env.wake
            .on_turn(session.session.id, TurnState::Busy)
            .await
            .unwrap();
        env.advance(Duration::seconds(20));
        env.go_idle_and_tick(&session).await;
        env.messages
            .send_as_human(message(Address::Agent(session.agent.id), "second thought"))
            .await
            .unwrap();

        assert_eq!(env.woken(&session, WakeTrigger::DirectMessage).await, 2);
        assert!(env.pending(&session).await.is_empty());
        let attempts = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Deferred,
                    session: Some(session.session.id),
                    task: None,
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::DirectMessage]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert!(attempts.is_empty());
    }
);

store_matrix!(
    human_direct_messages_bypass_the_hourly_session_cap,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let session = env.session_of(PA, "a").await;
        env.idle(&session).await;
        for minutes_ago in 2..=31 {
            env.store
                .insert_wake_attempt(&WakeAttempt {
                    id: uuid::Uuid::now_v7(),
                    kind: WakeKind::Wake,
                    trigger: WakeTrigger::NewTask,
                    task_id: None,
                    session_id: Some(session.session.id),
                    from_agent_id: None,
                    runner_id: None,
                    run_id: None,
                    outcome: WakeOutcome::Sent,
                    detail: None,
                    pr_url: None,
                    at: T0 - Duration::minutes(minutes_ago),
                })
                .await
                .unwrap();
        }

        env.messages
            .send_as_human(message(
                Address::Session(session.session.id),
                "please take a look",
            ))
            .await
            .unwrap();

        assert_eq!(env.woken(&session, WakeTrigger::DirectMessage).await, 1);
        assert!(env.pending(&session).await.is_empty());
    }
);

store_matrix!(
    new_task_wakes_remain_subject_to_the_hourly_session_cap,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let session = env.session_of(PA, "a").await;
        env.idle(&session).await;
        for minutes_ago in 2..=31 {
            env.store
                .insert_wake_attempt(&WakeAttempt {
                    id: uuid::Uuid::now_v7(),
                    kind: WakeKind::Wake,
                    trigger: WakeTrigger::NewTask,
                    task_id: None,
                    session_id: Some(session.session.id),
                    from_agent_id: None,
                    runner_id: None,
                    run_id: None,
                    outcome: WakeOutcome::Sent,
                    detail: None,
                    pr_url: None,
                    at: T0 - Duration::minutes(minutes_ago),
                })
                .await
                .unwrap();
        }

        let task = env.human_task(PA, "hourly capped task").await;

        let sent = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Sent,
                    session: Some(session.session.id),
                    task: Some(task.id),
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::NewTask]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert!(sent.is_empty());
        let attempts = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Deferred,
                    session: Some(session.session.id),
                    task: Some(task.id),
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::NewTask]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].detail.as_deref(),
            Some("session cap: 30 wakes per hour")
        );
    }
);

store_matrix!(
    a_peer_direct_message_to_an_idle_session_remains_subject_to_the_session_cap,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let recipient = env.session_of(PA, "a").await;
        let peer = env.session_of(PB, "b").await;
        env.idle(&recipient).await;

        env.messages
            .send_as_human(message(
                Address::Session(recipient.session.id),
                "first thought",
            ))
            .await
            .unwrap();
        env.wakes(recipient.session.id);
        env.wake
            .on_turn(recipient.session.id, TurnState::Busy)
            .await
            .unwrap();
        env.advance(Duration::seconds(20));
        env.go_idle_and_tick(&recipient).await;
        env.send(
            &peer,
            Address::Session(recipient.session.id),
            "a peer follow-up",
        )
        .await;

        assert_eq!(env.woken(&recipient, WakeTrigger::PeerMessage).await, 0);
        assert_eq!(env.pending(&recipient).await.len(), 1);
        let attempts = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Deferred,
                    session: Some(recipient.session.id),
                    task: None,
                    from_agent: Some(peer.agent.id),
                    triggers: Some(vec![WakeTrigger::PeerMessage]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].detail.as_deref(),
            Some("session cap: 1 wake per minute")
        );
    }
);

store_matrix!(
    a_busy_non_steerable_session_keeps_the_busy_defer_reason_when_capped,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let session = env.session_of(PA, "a").await;
        env.idle(&session).await;

        env.messages
            .send_as_human(message(Address::Agent(session.agent.id), "first thought"))
            .await
            .unwrap();
        env.wakes(session.session.id);
        env.wake
            .on_turn(session.session.id, TurnState::Busy)
            .await
            .unwrap();

        env.advance(Duration::seconds(20));
        env.messages
            .send_as_human(message(Address::Agent(session.agent.id), "second thought"))
            .await
            .unwrap();

        let attempts = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Deferred,
                    session: Some(session.session.id),
                    task: None,
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::DirectMessage]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].detail.as_deref(), Some("busy"));
    }
);

store_matrix!(
    a_busy_steerable_session_steers_human_mail_over_the_session_cap,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let session = env.session_of(PA, "a").await;
        env.store
            .report_turn(
                session.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::OpencodeApi),
                env.now() - Duration::seconds(10),
            )
            .await
            .unwrap();
        env.beat(&session).await;

        env.messages
            .send_as_human(message(Address::Agent(session.agent.id), "first thought"))
            .await
            .unwrap();
        env.wakes(session.session.id);
        env.wake
            .on_turn(session.session.id, TurnState::Busy)
            .await
            .unwrap();

        env.advance(Duration::seconds(20));
        env.messages
            .send_as_human(message(Address::Agent(session.agent.id), "second thought"))
            .await
            .unwrap();

        let sent = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Sent,
                    session: Some(session.session.id),
                    task: None,
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::DirectMessage]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(sent.len(), 2);
        assert!(
            sent.iter()
                .any(|attempt| attempt.detail.as_deref() == Some("steer"))
        );
    }
);

store_matrix!(
    a_reserved_busy_steer_keeps_the_busy_defer_reason_when_capped,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let session = env.session_of(PA, "a").await;
        env.store
            .report_turn(
                session.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::OpencodeApi),
                env.now() - Duration::seconds(10),
            )
            .await
            .unwrap();
        env.beat(&session).await;
        env.wake
            .on_turn(session.session.id, TurnState::Busy)
            .await
            .unwrap();

        env.messages
            .send_as_human(message(Address::Agent(session.agent.id), "first thought"))
            .await
            .unwrap();
        assert_eq!(env.woken(&session, WakeTrigger::DirectMessage).await, 1);
        env.wakes(session.session.id);

        env.advance(Duration::seconds(20));
        env.messages
            .send_as_human(message(Address::Agent(session.agent.id), "second thought"))
            .await
            .unwrap();

        let attempts = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Deferred,
                    session: Some(session.session.id),
                    task: None,
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::DirectMessage]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].detail.as_deref(), Some("busy"));
    }
);

store_matrix!(
    human_wakes_are_not_deferred_with_a_cap_reason_for_another_session,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let capped = env.session_of(PA, "same-agent").await;
        let busy = env.session_of(PA, "same-agent").await;
        env.store
            .report_turn(
                capped.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::OpencodeApi),
                env.now() - Duration::seconds(10),
            )
            .await
            .unwrap();
        env.beat(&capped).await;
        env.busy(&busy).await;

        env.messages
            .send_as_human(message(Address::Agent(capped.agent.id), "first thought"))
            .await
            .unwrap();
        env.wakes(capped.session.id);
        env.wake
            .on_turn(capped.session.id, TurnState::Busy)
            .await
            .unwrap();

        env.advance(Duration::seconds(20));
        env.beat(&busy).await;
        env.messages
            .send_as_human(message(Address::Agent(capped.agent.id), "second thought"))
            .await
            .unwrap();

        let attempts = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Deferred,
                    session: None,
                    task: None,
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::DirectMessage]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert!(attempts.iter().all(|attempt| {
            attempt.detail.as_deref() != Some("session cap: 1 wake per minute")
                && attempt.detail.as_deref() != Some("session cap: 30 wakes per hour")
        }));
    }
);

store_matrix!(
    human_mail_steers_an_available_busy_session_when_another_is_reserved,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let capped = env.session_of(PA, "same-agent").await;
        let reserved = env.session_of(PA, "same-agent").await;
        for session in [&capped, &reserved] {
            env.store
                .report_turn(
                    session.session.id,
                    Some(TurnState::Idle),
                    Some(WakeChannel::OpencodeApi),
                    env.now() - Duration::seconds(10),
                )
                .await
                .unwrap();
            env.beat(session).await;
        }

        env.messages
            .send_as_human(message(Address::Agent(capped.agent.id), "first thought"))
            .await
            .unwrap();
        env.wakes(capped.session.id);
        env.wake
            .on_turn(capped.session.id, TurnState::Busy)
            .await
            .unwrap();
        env.wake
            .on_turn(reserved.session.id, TurnState::Busy)
            .await
            .unwrap();

        // The next agent wake is steered to Reserved, leaving its steer reservation active.
        env.messages
            .send_as_human(message(Address::Agent(capped.agent.id), "second thought"))
            .await
            .unwrap();
        assert_eq!(env.woken(&capped, WakeTrigger::DirectMessage).await, 2);
        assert_eq!(env.woken(&reserved, WakeTrigger::DirectMessage).await, 0);
        env.wakes(capped.session.id);

        env.advance(Duration::seconds(20));
        env.beat(&capped).await;
        env.messages
            .send_as_human(message(Address::Agent(capped.agent.id), "third thought"))
            .await
            .unwrap();

        assert_eq!(env.woken(&reserved, WakeTrigger::DirectMessage).await, 1);
        let attempts = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Deferred,
                    session: None,
                    task: None,
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::DirectMessage]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert!(attempts.iter().all(|attempt| {
            !attempt
                .detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with("session cap:"))
        }));
    }
);

store_matrix!(an_agent_direct_message_wakes_the_recipient, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session_of(PA, "a").await;
    let b = env.session_of(PB, "b").await;
    env.idle(&a).await;
    env.idle(&b).await;

    env.send(&a, Address::Agent(b.agent.id), "can you look?")
        .await;
    assert_eq!(
        env.count(Count {
            session: Some(b.session.id),
            from: Some(a.agent.id),
            trigger: Some(WakeTrigger::PeerMessage),
            ..Count::default()
        })
        .await,
        1
    );
    // Never the sender itself, and project mail wakes nobody.
    env.send(&a, Address::Agent(a.agent.id), "note to self")
        .await;
    env.send(&a, Address::Project(env.project(PB).await), "all of b")
        .await;
    assert_eq!(env.woken(&a, WakeTrigger::PeerMessage).await, 0);
    assert_eq!(env.woken(&b, WakeTrigger::PeerMessage).await, 1);

    // A busy recipient gets it when its turn ends.
    env.advance(Duration::minutes(2));
    env.busy(&b).await;
    env.send(&a, Address::Session(b.session.id), "and this")
        .await;
    assert_eq!(env.pending(&b).await.len(), 1);
    env.go_idle_and_tick(&b).await;
    assert_eq!(env.woken(&b, WakeTrigger::PeerMessage).await, 2);
});

store_matrix!(peer_guards_stop_direct_message_ping_pong, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session_of(PA, "a").await;
    let b = env.session_of(PB, "b").await;
    // Two agents answering each other: each message would wake the other.
    for i in 0..4 {
        env.idle(&a).await;
        env.idle(&b).await;
        env.send(&a, Address::Agent(b.agent.id), &format!("ping {i}"))
            .await;
        env.send(&b, Address::Agent(a.agent.id), &format!("pong {i}"))
            .await;
        env.wake
            .on_turn(a.session.id, TurnState::Busy)
            .await
            .unwrap();
        env.wake
            .on_turn(b.session.id, TurnState::Busy)
            .await
            .unwrap();
        env.advance(Duration::minutes(2));
    }
    // Three wakes an hour from one agent to another, then they stop.
    assert_eq!(env.woken(&b, WakeTrigger::PeerMessage).await, 3);
    assert_eq!(env.woken(&a, WakeTrigger::PeerMessage).await, 3);
    assert!(
        env.count(Count {
            outcome: Some(WakeOutcome::Skipped),
            trigger: Some(WakeTrigger::PeerMessage),
            ..Count::default()
        })
        .await
            >= 2
    );
    assert!(env.pending(&a).await.is_empty());
    assert!(env.pending(&b).await.is_empty());
});

store_matrix!(
    quiet_hours_and_paused_wake_ups_announce_nothing,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let idle = env.session_of(PA, "i").await;
        let busy = env.session_of(PA, "b").await;
        env.idle(&idle).await;
        env.busy(&busy).await;
        env.setting(
            PA,
            "work.quiet_hours",
            serde_json::json!({"ranges": [{"start": "08:00", "end": "10:00"}],
                               "human_mail_only": false}),
        )
        .await;
        env.human_task(PA, "at night").await;
        assert_eq!(env.woken(&idle, WakeTrigger::NewTask).await, 0);
        assert!(env.pending(&busy).await.is_empty());
        assert_eq!(
            env.count(Count {
                outcome: Some(WakeOutcome::Skipped),
                trigger: Some(WakeTrigger::NewTask),
                ..Count::default()
            })
            .await,
            1
        );
    }
);

store_matrix!(
    a_held_project_new_task_intent_retries_with_its_original_trigger,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        // Create a sanctioned, claimable task before a worker is present. StartNow queues
        // it for the ordinary wake tick; explicitly submit its NewTask fan-out below.
        let task = env
            .create(
                Caller::Human,
                PA,
                NewTask {
                    title: "held NewTask retry".into(),
                    start_now: true,
                    ..NewTask::default()
                },
            )
            .await;
        let idle = env.session_of(PA, "i").await;
        env.idle(&idle).await;
        env.setting(
            PA,
            "work.quiet_hours",
            serde_json::json!({"ranges": [{"start": "08:00", "end": "10:00"}],
                               "human_mail_only": false}),
        )
        .await;

        env.wake.announce_new_task(&task, None).await.unwrap();
        assert_eq!(env.woken(&idle, WakeTrigger::NewTask).await, 0);
        let held = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Skipped,
                    session: None,
                    task: Some(task.id),
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::NewTask]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].detail.as_deref(), Some("quiet hours"));
        assert!(
            env.store
                .list_queued(env.now())
                .await
                .unwrap()
                .iter()
                .any(|queued| queued.id == task.id)
        );

        env.setting(
            PA,
            "work.quiet_hours",
            serde_json::json!({"ranges": [], "human_mail_only": false}),
        )
        .await;
        env.wake.tick().await.unwrap();

        let attempts = env
            .store
            .retained_wake_attempts(Some(task.id), Some(idle.session.id), 10)
            .await
            .unwrap();
        assert!(
            attempts
                .iter()
                .any(|attempt| attempt.outcome == WakeOutcome::Sent
                    && attempt.trigger == WakeTrigger::NewTask),
            "attempts after tick: {attempts:?}"
        );
        assert_eq!(env.woken(&idle, WakeTrigger::NewTask).await, 1);
        assert_eq!(env.woken(&idle, WakeTrigger::Queue).await, 0);
    }
);

store_matrix!(
    a_held_new_task_retry_uses_its_only_creator_as_last_fallback,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.session_of(PA, "creator").await;
        env.idle(&creator).await;
        env.setting(
            PA,
            "work.quiet_hours",
            serde_json::json!({"ranges": [{"start": "08:00", "end": "10:00"}],
                               "human_mail_only": false}),
        )
        .await;
        // An agent's task is pull-only (Start now is the human's); the human's Plan this
        // sanctions its backlog task and announces it, held here by quiet hours.
        let task = env
            .create(
                Caller::Agent(&creator),
                PA,
                NewTask {
                    title: "creator fallback after quiet hours".into(),
                    backlog: true,
                    ..NewTask::default()
                },
            )
            .await;
        let task = env.tasks.plan_this(task.id).await.unwrap();
        assert!(task.sanctioned);
        assert_eq!(env.woken(&creator, WakeTrigger::NewTask).await, 0);

        env.setting(
            PA,
            "work.quiet_hours",
            serde_json::json!({"ranges": [], "human_mail_only": false}),
        )
        .await;
        env.wake.tick().await.unwrap();

        assert_eq!(reserved(&env, &creator).await, Some(task.id));
        assert_eq!(env.woken(&creator, WakeTrigger::NewTask).await, 1);
    }
);

store_matrix!(
    a_held_restack_retries_with_its_stable_id_without_pending_wakes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "restack-owner").await;
        let task = env.human_task(PA, "restack task").await;
        // The claimed task: the restack wake goes to its owner session.
        let ClaimOutcome::Claimed(task) = env.tasks.claim(&owner, task.id).await.unwrap() else {
            panic!("not claimed");
        };
        env.idle(&owner).await;
        env.setting(
            PA,
            "work.quiet_hours",
            serde_json::json!({"ranges": [{"start": "08:00", "end": "10:00"}],
                               "human_mail_only": false}),
        )
        .await;

        assert!(
            !env.wake
                .wake_restack_owner(&task, "rewritten-head")
                .await
                .unwrap()
        );
        assert!(env.pending(&owner).await.is_empty());

        env.setting(
            PA,
            "work.quiet_hours",
            serde_json::json!({"ranges": [], "human_mail_only": false}),
        )
        .await;
        assert!(
            env.wake
                .wake_restack_owner(&task, "rewritten-head")
                .await
                .unwrap()
        );
        assert!(
            env.wake
                .wake_restack_owner(&task, "rewritten-head")
                .await
                .unwrap()
        );
        let attempts = env
            .store
            .retained_wake_attempts(Some(task.id), Some(owner.session.id), 10)
            .await
            .unwrap();
        assert_eq!(
            attempts
                .iter()
                .filter(|attempt| attempt.trigger == WakeTrigger::Restack
                    && attempt.outcome == WakeOutcome::Sent
                    && attempt.detail.as_deref() == Some("rewritten-head"))
                .count(),
            1
        );
        assert!(env.pending(&owner).await.is_empty());
    }
);

store_matrix!(
    a_direct_message_to_a_session_wakes_that_session,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let addressed = env.session_of(PA, "a").await;
        let sibling = env.session_of(PA, "a").await;
        assert_eq!(addressed.agent.id, sibling.agent.id);
        let peer = env.session_of(PB, "p").await;
        env.busy(&addressed).await;
        env.idle(&sibling).await;

        // Only the addressed session can read it: its idle sibling is not woken, and the
        // addressed one gets it when its turn ends.
        env.messages
            .send_as_human(message(Address::Session(addressed.session.id), "for you"))
            .await
            .unwrap();
        env.send(&peer, Address::Session(addressed.session.id), "and you")
            .await;
        assert_eq!(env.woken(&sibling, WakeTrigger::DirectMessage).await, 0);
        assert_eq!(env.woken(&sibling, WakeTrigger::PeerMessage).await, 0);
        assert_eq!(env.pending(&addressed).await.len(), 1);
        env.go_idle_and_tick(&addressed).await;
        assert_eq!(
            env.woken(&addressed, WakeTrigger::DirectMessage).await
                + env.woken(&addressed, WakeTrigger::PeerMessage).await,
            1,
            "one coalesced wake of the addressed session"
        );

        // Idle, it is woken at once.
        env.advance(Duration::minutes(2));
        env.idle(&addressed).await;
        env.idle(&sibling).await;
        env.send(&peer, Address::Session(addressed.session.id), "again")
            .await;
        assert_eq!(env.woken(&sibling, WakeTrigger::PeerMessage).await, 0);
        assert_eq!(
            env.count(Count {
                session: Some(addressed.session.id),
                trigger: Some(WakeTrigger::PeerMessage),
                ..Count::default()
            })
            .await,
            1,
            "the earlier coalesced wake went out as the human's"
        );
        assert_eq!(env.woken(&addressed, WakeTrigger::DirectMessage).await, 1);
    }
);

store_matrix!(
    deferred_direct_messages_stay_within_the_peer_budgets,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PB, "b").await;
        // Two wakes of b by a already this hour.
        for i in 0..2 {
            env.idle(&b).await;
            env.send(&a, Address::Agent(b.agent.id), &format!("ping {i}"))
                .await;
            env.wake
                .on_turn(b.session.id, TurnState::Busy)
                .await
                .unwrap();
            env.advance(Duration::minutes(2));
        }
        let task = env.human_task(PB, "b's work").await;
        env.idle(&b).await;
        assert!(matches!(
            env.tasks.claim(&b, task.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        // While b is busy a both messages it and posts in its task: each is within the budget
        // alone, but only one more wake from a is allowed.
        env.busy(&b).await;
        env.send(&a, Address::Agent(b.agent.id), "one more").await;
        env.send(&a, Address::Task(task.id), "and a post").await;
        assert_eq!(env.pending(&b).await.len(), 2);
        env.advance(Duration::minutes(2));
        env.go_idle_and_tick(&b).await;
        let from_a = |trigger| Count {
            session: Some(b.session.id),
            from: Some(a.agent.id),
            trigger: Some(trigger),
            ..Count::default()
        };
        assert_eq!(
            env.count(from_a(WakeTrigger::PeerMessage)).await
                + env.count(from_a(WakeTrigger::PeerPost)).await,
            3,
            "three wakes an hour from one agent to another"
        );
        let skipped = |trigger| Count {
            outcome: Some(WakeOutcome::Skipped),
            ..from_a(trigger)
        };
        assert_eq!(
            env.count(skipped(WakeTrigger::PeerMessage)).await
                + env.count(skipped(WakeTrigger::PeerPost)).await,
            1
        );
        assert!(env.pending(&b).await.is_empty());
    }
);

store_matrix!(
    a_peer_message_never_demotes_a_pending_human_wake,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let target = env.session_of(PA, "t").await;
        let peer = env.session_of(PB, "p").await;
        env.busy(&target).await;
        env.messages
            .send_as_human(message(
                Address::Session(target.session.id),
                "from the human",
            ))
            .await
            .unwrap();
        env.send(&peer, Address::Session(target.session.id), "from a peer")
            .await;
        let pending = env.pending(&target).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].trigger, WakeTrigger::DirectMessage);
        assert_eq!(pending[0].from, None);

        // Quiet hours that still let the human's own mail through: the coalesced inbox
        // wake goes out as the human's.
        env.setting(
            PA,
            "work.quiet_hours",
            serde_json::json!({"ranges": [{"start": "08:00", "end": "10:00"}],
                               "human_mail_only": true}),
        )
        .await;
        env.go_idle_and_tick(&target).await;
        assert_eq!(env.woken(&target, WakeTrigger::DirectMessage).await, 1);
        assert!(env.pending(&target).await.is_empty());
    }
);

/// A Claude limit reading for `s`'s account: the five-hour window at `five`%, the weekly
/// at `week`%, both resetting later.
async fn limit_reading(env: &Env, s: &Resolved, five: f64, week: f64) {
    use axle::store::{AccountKey, LimitReport, LimitSource, LimitWindow};
    let now = env.now();
    env.store
        .record_account_limits(&LimitReport {
            account_name: None,
            key: AccountKey {
                host: s.agent.host.clone(),
                harness: s.agent.harness.clone(),
                account_ref: "acct".into(),
            },
            source: LimitSource::ClaudeStatusline,
            plan: None,
            session: s.session.id,
            observed_at: now,
            received_at: now,
            windows: vec![
                LimitWindow {
                    minutes: 300,
                    used_percent: five,
                    resets_at: Some(now + Duration::hours(3)),
                },
                LimitWindow {
                    minutes: 10080,
                    used_percent: week,
                    resets_at: Some(now + Duration::days(3)),
                },
            ],
        })
        .await
        .unwrap();
}

store_matrix!(new_task_skips_sessions_held_by_their_limit, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let held = env.session_of(PA, "h").await;
    let fine = env.session_of(PA, "f").await;
    let unread = env.session_of(PA, "u").await;
    for s in [&held, &fine, &unread] {
        env.idle(s).await;
    }
    // At the 80% limit on the weekly window: left out, not deferred.
    limit_reading(&env, &held, 20.0, 80.0).await;
    limit_reading(&env, &fine, 20.0, 50.0).await;
    // `unread` has no reading: a new-task wake is not autonomous, so it still goes.

    env.human_task(PA, "fix the flaky test").await;
    assert_eq!(env.woken(&held, WakeTrigger::NewTask).await, 0);
    assert!(env.pending(&held).await.is_empty(), "not deferred either");
    assert_eq!(env.woken(&fine, WakeTrigger::NewTask).await, 1);
    // No reading ranks last: it waits for `fine`, the one with headroom.
    assert_eq!(env.woken(&unread, WakeTrigger::NewTask).await, 0);
    assert_eq!(env.pending(&unread).await.len(), 1);
});

store_matrix!(new_task_wakes_the_most_headroom_first, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let tight = env.session_of(PA, "t").await;
    let roomy = env.session_of(PA, "r").await;
    let middle = env.session_of(PA, "m").await;
    for s in [&tight, &roomy, &middle] {
        env.idle(s).await;
    }
    limit_reading(&env, &tight, 10.0, 70.0).await;
    limit_reading(&env, &roomy, 10.0, 15.0).await;
    limit_reading(&env, &middle, 40.0, 20.0).await;

    let task = env.human_task(PA, "fix the flaky test").await;
    assert_eq!(env.woken(&roomy, WakeTrigger::NewTask).await, 1);
    for s in [&tight, &middle] {
        assert_eq!(env.woken(s, WakeTrigger::NewTask).await, 0);
        assert_eq!(env.pending(s).await.len(), 1);
    }
    let staggered = env
        .count(Count {
            outcome: Some(WakeOutcome::Deferred),
            task: Some(task.id),
            ..Count::default()
        })
        .await;
    assert_eq!(staggered, 2);

    // Not claimed within the reservation: the others are woken, on the next tick.
    env.advance(axle::service::wake::RESERVATION - Duration::seconds(1));
    for s in [&tight, &middle] {
        env.beat(s).await;
    }
    env.wake.tick().await.unwrap();
    assert_eq!(env.woken(&tight, WakeTrigger::NewTask).await, 0);
    env.advance(Duration::seconds(1));
    env.wake.tick().await.unwrap();
    assert_eq!(env.woken(&tight, WakeTrigger::NewTask).await, 1);
    assert_eq!(env.woken(&middle, WakeTrigger::NewTask).await, 1);
});

store_matrix!(a_claim_within_the_window_wakes_nobody_else, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let roomy = env.session_of(PA, "r").await;
    let tight = env.session_of(PA, "t").await;
    for s in [&roomy, &tight] {
        env.idle(s).await;
    }
    limit_reading(&env, &roomy, 10.0, 15.0).await;
    limit_reading(&env, &tight, 10.0, 70.0).await;
    let task = env.human_task(PA, "fix the flaky test").await;
    assert!(matches!(
        env.tasks.claim(&roomy, task.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.advance(axle::service::wake::RESERVATION);
    env.beat(&tight).await;
    env.wake.tick().await.unwrap();
    assert_eq!(env.woken(&tight, WakeTrigger::NewTask).await, 0);
    assert!(env.pending(&tight).await.is_empty());
});

store_matrix!(
    new_task_wakes_remain_subject_to_the_session_cap,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let session = env.session_of(PA, "a").await;
        env.idle(&session).await;

        env.human_task(PA, "first task").await;
        env.wakes(session.session.id);
        env.wake
            .on_turn(session.session.id, TurnState::Busy)
            .await
            .unwrap();
        env.advance(Duration::seconds(20));
        env.go_idle_and_tick(&session).await;
        let second = env.human_task(PA, "second task").await;

        assert_eq!(env.woken(&session, WakeTrigger::NewTask).await, 1);
        assert_eq!(env.pending(&session).await.len(), 1);
        let attempts = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Deferred,
                    session: Some(session.session.id),
                    task: Some(second.id),
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::NewTask]),
                    since: T0,
                    per_prompt: false,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].detail.as_deref(),
            Some("session cap: 1 wake per minute")
        );
    }
);

store_matrix!(deferred_new_task_rechecks_the_limit, |store: Arc<
    dyn Store,
>| async move {
    // Busy and under the limit when the task is announced: the wake waits. The account
    // reaches the limit before the turn ends: the waiting wake is dropped, not sent.
    let env = Env::new(store);
    let s = env.session_of(PA, "h").await;
    limit_reading(&env, &s, 20.0, 50.0).await;
    env.busy(&s).await;
    env.human_task(PA, "fix the flaky test").await;
    assert_eq!(env.pending(&s).await.len(), 1, "deferred while busy");
    env.advance(Duration::minutes(1));
    limit_reading(&env, &s, 20.0, 85.0).await;
    env.go_idle_and_tick(&s).await;
    assert_eq!(env.woken(&s, WakeTrigger::NewTask).await, 0);
    assert!(env.pending(&s).await.is_empty(), "dropped, not kept");
});

store_matrix!(
    new_task_wake_names_urgent,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let idle = env.session_of(PA, "i").await;
        env.idle(&idle).await;
        let task = env
            .create(
                Caller::Human,
                PA,
                NewTask {
                    title: "fix prod".into(),
                    priority: Some(axle::domain::Priority::Urgent),
                    ..NewTask::default()
                },
            )
            .await;
        assert_eq!(env.woken(&idle, WakeTrigger::NewTask).await, 1);
        let text = env
            .wakes(idle.session.id)
            .into_iter()
            .find(|(t, _)| *t == Some(task.id))
            .expect("a prompt naming the task")
            .1;
        assert!(
            text.contains(&format!("\nTask {} in {PA} (urgent priority):\n", task.id)),
            "{text}"
        );
        let plain = env.human_task(PA, "tidy the docs").await;
        let text = env
            .wakes(idle.session.id)
            .into_iter()
            .find(|(t, _)| *t == Some(plain.id))
            .map(|w| w.1)
            .unwrap_or_default();
        assert!(!text.contains("priority"), "{text}");
    }
);

// ---------------------------------------------------------------- dependency wake, not routed

/// The `not_routed` events of `task`, oldest first.
async fn not_routed(env: &Env, task: TaskId) -> Vec<axle::domain::TaskEvent> {
    env.store
        .task_events(task)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == axle::domain::TaskEventKind::NotRouted)
        .collect()
}

store_matrix!(
    not_routed_names_local_sessions_on_the_same_host,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        // iac once had a session on MacMini; it has gone stale.
        let old = env.session_of(PA, "MacMini").await;
        env.idle(&old).await;
        env.advance(Duration::days(1));
        // Today's two sessions there registered under a bogus local project.
        let local = "local/macmini/iac";
        for _ in 0..2 {
            let s = env.session_of(local, "MacMini").await;
            env.idle(&s).await;
        }
        // Elsewhere, another real project: counted, never named.
        let other = env.session_of(PB, "Laptop").await;
        env.idle(&other).await;

        let task = env.human_task(PA, "provision the bucket").await;
        let events = not_routed(&env, task.id).await;
        assert_eq!(events.len(), 1, "{events:?}");
        let p = events[0].payload.clone().unwrap();
        assert_eq!(p["reasons"]["other_project"], 3, "{p}");
        assert_eq!(p["reasons"]["stale"], 1, "{p}");
        assert_eq!(p["live_in_scope"], 0, "{p}");
        assert_eq!(p["hints"].as_array().unwrap().len(), 1, "{p}");
        assert_eq!(p["hints"][0]["host"], "MacMini");
        assert_eq!(p["hints"][0]["project"], local);
        assert_eq!(p["hints"][0]["sessions"], 2);
        assert_eq!(
            events[0].note.as_deref(),
            Some(
                "Not routed: no live session in github.com/acme/a (2 live sessions on MacMini \
                 are registered under local/macmini/iac)"
            )
        );
        // Once per episode: announcing again, and the queue's routing, add nothing.
        env.wake.announce_new_task(&task, None).await.unwrap();
        env.wake.place_queued().await.unwrap();
        assert_eq!(not_routed(&env, task.id).await.len(), 1);
        let current = axle::service::wake::current_not_routed(&*env.store, &task, env.now())
            .await
            .unwrap();
        assert_eq!(current.map(|e| e.id), Some(events[0].id));
    }
);

store_matrix!(
    not_routed_is_not_recorded_when_someone_is_woken_or_deferred,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let busy = env.session_of(PA, "b").await;
        env.busy(&busy).await;
        let task = env.human_task(PA, "deferred").await;
        assert!(not_routed(&env, task.id).await.is_empty());
        let idle = env.session_of(PA, "i").await;
        env.idle(&idle).await;
        let task = env.human_task(PA, "woken").await;
        assert!(not_routed(&env, task.id).await.is_empty());
    }
);

/// `owner` holds a task waiting on one `other` holds; returns `(blocker, waiting)`.
async fn waiting_pair(env: &Env, owner: &Resolved, other: &Resolved) -> (Task, Task) {
    use axle::domain::WaitingOn;
    use axle::service::tasks::BlockInput;
    let blocker = env.human_task(PA, "publish the package").await;
    let waiting = env.human_task(PA, "use the package").await;
    for (s, t) in [(other, &blocker), (owner, &waiting)] {
        assert!(matches!(
            env.tasks.claim(s, t.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }
    env.tasks
        .block_with(
            owner,
            waiting.id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some("needs the package".into()),
                waiting_on: Some(WaitingOn::Task(blocker.id)),
                unblock: None,
                until: None,
            },
        )
        .await
        .unwrap();
    (blocker, waiting)
}

async fn finish(env: &Env, by: &Resolved, task: TaskId) {
    env.tasks
        .complete(
            by,
            task,
            axle::service::tasks::Completion {
                summary: "done".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

store_matrix!(
    dependency_ready_wakes_the_idle_owner_naming_the_blocker,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "o").await;
        let other = env.session_of(PA, "x").await;
        let (blocker, waiting) = waiting_pair(&env, &owner, &other).await;
        // Past the new-task wakes' caps.
        env.advance(Duration::minutes(10));
        env.idle(&owner).await;
        env.wakes(owner.session.id);
        finish(&env, &other, blocker.id).await;
        assert_eq!(env.woken(&owner, WakeTrigger::DependencyReady).await, 1);
        let text = env
            .wakes(owner.session.id)
            .into_iter()
            .find(|(t, _)| *t == Some(waiting.id))
            .expect("a dependency-ready prompt")
            .1;
        let short = axle::domain::short_id(blocker.id);
        assert!(
            text.contains(&format!("Next: blocker {short} ({PA}) is done")),
            "{text}"
        );
        assert!(text.contains("is unblocked and yours again"), "{text}");
    }
);

store_matrix!(dependency_ready_waits_for_a_busy_owner, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let owner = env.session_of(PA, "o").await;
    let other = env.session_of(PA, "x").await;
    let (blocker, waiting) = waiting_pair(&env, &owner, &other).await;
    env.advance(Duration::minutes(10));
    env.busy(&owner).await;
    finish(&env, &other, blocker.id).await;
    assert_eq!(env.woken(&owner, WakeTrigger::DependencyReady).await, 0);
    let pending = env.pending(&owner).await;
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].trigger, WakeTrigger::DependencyReady);
    assert_eq!(pending[0].task, Some(waiting.id));
    env.wakes(owner.session.id);
    env.go_idle_and_tick(&owner).await;
    assert_eq!(env.woken(&owner, WakeTrigger::DependencyReady).await, 1);
    let text = env
        .wakes(owner.session.id)
        .into_iter()
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains(&format!("blocker {}", axle::domain::short_id(blocker.id))),
        "{text}"
    );
});

store_matrix!(reopened_waiting_task_is_announced, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let owner = env.session_of(PA, "o").await;
    let other = env.session_of(PA, "x").await;
    let (blocker, waiting) = waiting_pair(&env, &owner, &other).await;
    // The owner's session ends; another session is idle.
    env.advance(Duration::days(1));
    env.beat(&other).await;
    let fresh = env.session_of(PA, "f").await;
    env.idle(&fresh).await;
    finish(&env, &other, blocker.id).await;
    let task = env.store.get_task(waiting.id).await.unwrap().unwrap();
    assert_eq!(task.status, axle::domain::TaskStatus::Open);
    assert_eq!(
        env.count(Count {
            session: Some(fresh.session.id),
            task: Some(waiting.id),
            trigger: Some(WakeTrigger::NewTask),
            ..Count::default()
        })
        .await,
        1
    );
});

store_matrix!(
    same_project_self_created_task_goes_to_a_sibling_session,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.session_of(PA, "h").await;
        let sibling = env.session_of(PA, "h").await;
        assert_eq!(
            creator.agent.id, sibling.agent.id,
            "one agent, two sessions"
        );
        // A sanctioned parent the creator holds: its children are covered (sanctioned).
        let parent = env
            .create(
                Caller::Human,
                PA,
                NewTask {
                    title: "parent".into(),
                    start_now: true,
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await;
        assert!(matches!(
            env.tasks.claim(&creator, parent.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        let task = env
            .create(
                Caller::Agent(&creator),
                PA,
                NewTask {
                    title: "follow-up".into(),
                    parent_id: Some(parent.id),
                    ..NewTask::default()
                },
            )
            .await;
        assert!(task.sanctioned);
        let ex = env.wake.exclusion(&task).await.unwrap();
        assert_eq!(ex.agent, None);
        assert_eq!(ex.sessions, vec![creator.session.id]);
        env.idle(&creator).await;
        env.idle(&sibling).await;
        assert_eq!(env.wake.place_queued().await.unwrap(), 1);
        let reserved = env
            .store
            .get_session(sibling.session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reserved.wake_task_id, Some(task.id));
        let mine = env
            .store
            .get_session(creator.session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mine.wake_task_id, None);
    }
);

store_matrix!(cross_project_creator_agent_stays_excluded, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let asker = env.session_of(PB, "h").await;
    let task = env
        .create(
            Caller::Agent(&asker),
            PA,
            NewTask {
                title: "for a".into(),
                ..NewTask::default()
            },
        )
        .await;
    let ex = env.wake.exclusion(&task).await.unwrap();
    assert_eq!(ex.agent, Some(asker.agent.id));
});

/// The creator holds a sanctioned parent and a step `a`, queues step `b` blocked by `a`, and
/// blocks the parent while its steps run (a session holding a claim is not given new work);
/// only the router acts (`work.wake_on_new_task` is off). Returns `(a, b)`.
async fn blocked_step(env: &Env, creator: &Resolved) -> (Task, Task) {
    env.setting(PA, "work.wake_on_new_task", serde_json::json!(false))
        .await;
    let parent = env
        .create(
            Caller::Human,
            PA,
            NewTask {
                title: "parent".into(),
                start_now: true,
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await;
    let a = env.human_task(PA, "step a").await;
    for t in [&parent, &a] {
        assert!(matches!(
            env.tasks.claim(creator, t.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }
    let b = env
        .create(
            Caller::Agent(creator),
            PA,
            NewTask {
                title: "step b".into(),
                parent_id: Some(parent.id),
                blocked_by: vec![a.id],
                ..NewTask::default()
            },
        )
        .await;
    assert!(b.sanctioned);
    env.tasks
        .block_with(
            creator,
            parent.id,
            axle::service::tasks::BlockInput {
                ask: None,
                options: None,
                reason: Some("steps running".into()),
                waiting_on: None,
                unblock: None,
                until: None,
            },
        )
        .await
        .unwrap();
    (a, b)
}

async fn reserved(env: &Env, s: &Resolved) -> Option<TaskId> {
    env.store
        .get_session(s.session.id)
        .await
        .unwrap()
        .unwrap()
        .wake_task_id
}

store_matrix!(
    unblocked_task_wakes_its_creator,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.session_of(PA, "h").await;
        let (a, b) = blocked_step(&env, &creator).await;
        // Still blocked: the creator's own session is excluded, as at creation.
        let ex = env.wake.exclusion(&b).await.unwrap();
        assert_eq!(ex.sessions, vec![creator.session.id]);
        finish(&env, &creator, a.id).await;
        env.idle(&creator).await;
        env.wake.place_queued().await.unwrap();
        assert_eq!(reserved(&env, &creator).await, Some(b.id));
        assert_eq!(env.wake.place_queued().await.unwrap(), 0);
    }
);

store_matrix!(
    releaser_stays_excluded_after_an_earlier_unblock,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.session_of(PA, "h").await;
        let (a, b) = blocked_step(&env, &creator).await;
        finish(&env, &creator, a.id).await;
        assert!(matches!(
            env.tasks.claim(&creator, b.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        env.tasks.release(&creator, b.id, None).await.unwrap();
        let b = env.store.get_task(b.id).await.unwrap().unwrap();
        let ex = env.wake.exclusion(&b).await.unwrap();
        assert_eq!(ex.sessions, vec![creator.session.id]);
        env.idle(&creator).await;
        env.wake.place_queued().await.unwrap();
        assert_eq!(reserved(&env, &creator).await, None);
    }
);

/// The creator holds sanctioned parent `p` claimed and step `a`, and queues step `b` under `p`
/// blocked by `a`; only the router acts. Returns `(a, b)`.
async fn step_under_held_parent(env: &Env, creator: &Resolved) -> (Task, Task) {
    env.setting(PA, "work.wake_on_new_task", serde_json::json!(false))
        .await;
    let parent = env
        .create(
            Caller::Human,
            PA,
            NewTask {
                title: "parent".into(),
                start_now: true,
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await;
    let a = env.human_task(PA, "step a").await;
    for t in [&parent, &a] {
        assert!(matches!(
            env.tasks.claim(creator, t.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }
    let b = env
        .create(
            Caller::Agent(creator),
            PA,
            NewTask {
                title: "step b".into(),
                parent_id: Some(parent.id),
                blocked_by: vec![a.id],
                ..NewTask::default()
            },
        )
        .await;
    (a, b)
}

store_matrix!(
    a_claimed_parent_does_not_make_its_creator_busy,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.session_of(PA, "h").await;
        let (a, b) = step_under_held_parent(&env, &creator).await;
        finish(&env, &creator, a.id).await;
        env.idle(&creator).await;
        env.wake.place_queued().await.unwrap();
        assert_eq!(reserved(&env, &creator).await, Some(b.id));
    }
);

store_matrix!(
    an_unrelated_claimed_task_still_makes_a_session_busy,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.session_of(PA, "h").await;
        // At a build cap of 1, the one unrelated claim fills it.
        env.setting(PA, "work.max_parallel_builds", serde_json::json!(1))
            .await;
        let (a, _) = step_under_held_parent(&env, &creator).await;
        let other = env.human_task(PA, "unrelated").await;
        assert!(matches!(
            env.tasks.claim(&creator, other.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        finish(&env, &creator, a.id).await;
        env.idle(&creator).await;
        env.wake.place_queued().await.unwrap();
        assert_eq!(reserved(&env, &creator).await, None);
    }
);

// ---------------------------------------------------------------- claiming at the limit

store_matrix!(claim_next_over_the_limit_warns_by_default, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let me = env.session_of(PA, "h").await;
    let home = me.project.as_ref().unwrap().id;
    limit_reading(&env, &me, 20.0, 85.0).await;
    let task = env.human_task(PA, "fix the flaky test").await;
    let (claimed, over) = env.tasks.claim_next_within_limit(&me, home).await.unwrap();
    assert_eq!(claimed.map(|t| t.id), Some(task.id));
    let over = over.expect("a capacity warning");
    assert_eq!((over.used_percent, over.limit_percent), (85.0, 80));
    assert!(over.note().contains("85%"), "{}", over.note());

    // Under the limit (once the cached readings age out): no warning.
    env.advance(Duration::seconds(61));
    limit_reading(&env, &me, 20.0, 50.0).await;
    env.human_task(PA, "another").await;
    let (claimed, over) = env.tasks.claim_next_within_limit(&me, home).await.unwrap();
    assert!(claimed.is_some());
    assert_eq!(over, None);
});

store_matrix!(
    claim_next_over_the_limit_refuses_by_setting,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let me = env.session_of(PA, "h").await;
        let home = me.project.as_ref().unwrap().id;
        env.setting(PA, "work.claim_over_limit", serde_json::json!("refuse"))
            .await;
        limit_reading(&env, &me, 90.0, 20.0).await;
        let task = env.human_task(PA, "fix the flaky test").await;
        let err = env
            .tasks
            .claim_next_within_limit(&me, home)
            .await
            .unwrap_err();
        assert!(
            matches!(err, axle::service::tasks::TaskError::OverLimit(_)),
            "{err}"
        );
        assert!(err.to_string().contains("nothing was claimed"), "{err}");
        // Nothing was claimed: the task is still open for anyone.
        let still = env.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(still.owner_session_id, None);

        // By id it only warns: the caller chose this task.
        assert!(matches!(
            env.tasks.claim(&me, task.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        let over = env.tasks.over_limit(&me, home).await.unwrap();
        assert_eq!(over.map(|o| o.used_percent), Some(90.0));

        // No reading fails open: claimed as before.
        let fresh = env.session_of(PA, "n").await;
        env.human_task(PA, "another").await;
        let (claimed, over) = env
            .tasks
            .claim_next_within_limit(&fresh, home)
            .await
            .unwrap();
        assert!(claimed.is_some());
        assert_eq!(over, None);
    }
);

store_matrix!(
    sessions_of_two_spanned_projects_send_one_first_wake,
    |store: Arc<dyn Store>| async move {
        // Both busy at the announcement, both free at once, in different projects the task
        // spans: the stagger is decided under the task's lock, so one first wake goes out.
        let pausing = common::pausing_store::PausingStore::new(store);
        let env = Env::new(pausing.clone());
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PB, "b").await;
        env.busy(&a).await;
        env.busy(&b).await;
        let task = env
            .create(
                Caller::Human,
                PA,
                NewTask {
                    title: "spanning task".into(),
                    extra_projects: vec![b.agent.project_id.unwrap()],
                    ..NewTask::default()
                },
            )
            .await;
        assert_eq!(env.pending(&a).await.len(), 1);
        assert_eq!(env.pending(&b).await.len(), 1);

        // Their turns end (straight in the store, so nothing fires yet), past the settle.
        env.advance(Duration::seconds(10));
        for s in [&a, &b] {
            env.store
                .report_turn(
                    s.session.id,
                    Some(TurnState::Idle),
                    Some(WakeChannel::ClaudeSocket),
                    env.now() - Duration::seconds(6),
                )
                .await
                .unwrap();
            env.beat(s).await;
        }
        // `a` has judged the stagger (nothing sent yet) and is about to reserve: `b` runs
        // in that window.
        let mut paused = pausing.pause_at("reserve_session");
        let wake = env.wake.clone();
        let (sa, sb) = (a.session.id, b.session.id);
        let first = tokio::spawn(async move { wake.fire_pending(sa).await });
        paused.reached().await;
        let wake = env.wake.clone();
        let second = tokio::spawn(async move { wake.fire_pending(sb).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        paused.resume();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        let sent = env
            .count(Count {
                task: Some(task.id),
                trigger: Some(WakeTrigger::NewTask),
                ..Count::default()
            })
            .await;
        assert_eq!(sent, 1, "one first wake inside the window");
    }
);

store_matrix!(
    autonomy_task_route_rechecks_delegation_before_reserving,
    |store: Arc<dyn Store>| async move {
        let pausing = common::pausing_store::PausingStore::new(store);
        let mut env = Env::new(pausing.clone());
        let worker = env.session_of(PA, "worker").await;
        env.idle(&worker).await;
        env.setting(PA, "work.wake_on_new_task", serde_json::json!(false))
            .await;
        env.setting(PA, "work.autonomy", serde_json::json!("pickup"))
            .await;
        // At a build cap of 1, the one delegation fills it.
        env.setting(PA, "work.max_parallel_builds", serde_json::json!(1))
            .await;
        let task = env.human_task(PA, "pick up after delegation opens").await;

        // Candidate selection and the first task-level policy check have completed when
        // the router reaches wake_caps. Open the delegation before its per-session gate.
        let mut paused = pausing.pause_at("wake_caps");
        let wake = env.wake.clone();
        let routed_task = task.clone();
        let route = tokio::spawn(async move {
            wake.route(&routed_task, WakeTrigger::AutonomyPickup, None)
                .await
        });
        paused.reached().await;
        env.store
            .record_delegation(&DelegationDispatch {
                session: worker.session.id,
                agent: worker.agent.id,
                project: worker.agent.project_id,
                call_id: Some("background-build"),
                description: "build the task while the parent reviews output",
                brief: "run the build and report its result",
                model: None,
                subagent_type: Some("general-purpose"),
                isolation: None,
                task_hints: &[],
                launch: None,
                now: env.now(),
            })
            .await
            .unwrap();
        paused.resume();

        assert_eq!(
            route.await.unwrap().unwrap(),
            axle::service::wake::RouteOutcome::Queued
        );
        assert_eq!(env.woken(&worker, WakeTrigger::AutonomyPickup).await, 0);
        assert_eq!(reserved(&env, &worker).await, None);
        assert_eq!(pausing.calls("reserve_session"), 0);
        assert_eq!(pausing.calls("open_delegations"), 1);
        assert_eq!(
            env.count(Count {
                outcome: Some(WakeOutcome::Held),
                session: Some(worker.session.id),
                task: Some(task.id),
                trigger: Some(WakeTrigger::AutonomyPickup),
                ..Count::default()
            })
            .await,
            1
        );
        assert!(env.wakes(worker.session.id).is_empty());
    }
);

store_matrix!(
    a_backlog_task_wakes_nobody_until_the_human_starts_it,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let idle = env.session_of(PA, "i").await;
        let busy = env.session_of(PA, "b").await;
        env.idle(&idle).await;
        env.busy(&busy).await;
        let parked = env
            .create(
                Caller::Human,
                PA,
                NewTask {
                    title: "parked".into(),
                    start_now: true,
                    backlog: true,
                    ..NewTask::default()
                },
            )
            .await;
        env.create(
            Caller::Agent(&busy),
            PA,
            NewTask {
                title: "parked by an agent".into(),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await;
        // No new-task wake, no route, nothing pending, and the ticker places nothing.
        env.advance(Duration::seconds(6));
        env.beat(&idle).await;
        env.wake.tick().await.unwrap();
        for trigger in [
            WakeTrigger::NewTask,
            WakeTrigger::StartNow,
            WakeTrigger::Queue,
        ] {
            assert_eq!(env.woken(&idle, trigger).await, 0, "{trigger:?}");
        }
        assert!(env.pending(&busy).await.is_empty());

        // Start: the wake queue places it on the idle session, under the usual caps.
        env.tasks.start(parked.id).await.unwrap();
        env.advance(Duration::seconds(6));
        env.beat(&idle).await;
        env.wake.tick().await.unwrap();
        assert_eq!(env.woken(&idle, WakeTrigger::Queue).await, 1);
    }
);

// Production axl-da7c3299: an agent filed a backlog task, the human pressed Start, and its
// creator (the only idle session) was still excluded as the creator, so nobody was woken.
store_matrix!(a_started_backlog_task_wakes_its_creator, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let maker = env.session_of(PA, "m").await;
    let busy = env.session_of(PA, "b").await;
    env.busy(&busy).await;
    let parked = env
        .create(
            Caller::Agent(&maker),
            PA,
            NewTask {
                title: "parked by an agent".into(),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await;
    env.idle(&maker).await;
    env.tasks.start(parked.id).await.unwrap();
    env.advance(Duration::seconds(6));
    env.beat(&maker).await;
    env.wake.tick().await.unwrap();
    assert_eq!(reserved(&env, &maker).await, Some(parked.id));
});

// Production axl-0aa3247f, reversed by axl-8e68901f: Plan this on a task blocked by another
// is offered for planning at once; the request names the blocker the build waits on.
store_matrix!(
    plan_this_on_a_blocked_task_is_planned_while_blocked,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let holder = env.session_of(PA, "h").await;
        let planner = env.session_of(PA, "p").await;
        let blocker = env.human_task(PA, "blocker").await;
        assert!(matches!(
            env.tasks.claim(&holder, blocker.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        let parked = env
            .create(
                Caller::Human,
                PA,
                NewTask {
                    title: "plan me".into(),
                    backlog: true,
                    blocked_by: vec![blocker.id],
                    ..NewTask::default()
                },
            )
            .await;
        env.idle(&planner).await;
        env.tasks.plan_this(parked.id).await.unwrap();
        let note = env
            .store
            .task_events_page(
                parked.id,
                Some(axle::domain::TaskEventKind::PlanRequested),
                None,
                1,
            )
            .await
            .unwrap()
            .remove(0)
            .note
            .unwrap();
        assert!(note.contains(&axle::domain::short_id(blocker.id)), "{note}");
        let woken = async |env: &Env| {
            env.woken(&planner, WakeTrigger::NewTask).await
                + env.woken(&planner, WakeTrigger::Queue).await
        };
        env.advance(Duration::seconds(6));
        env.beat(&planner).await;
        env.wake.tick().await.unwrap();
        assert_eq!(woken(&env).await, 1, "woken before the blocker finishes");
        let blocker = env.store.get_task(blocker.id).await.unwrap().unwrap();
        assert_eq!(blocker.status, axle::domain::TaskStatus::Claimed);
    }
);
