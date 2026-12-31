//! Deferred wakes: a wake for a task's holder that arrives while its session is busy is
//! recorded in `pending_wakes` and sent, as one wake naming every task, once the session is
//! idle again (paused wake-ups, quiet hours and the caps still apply then).

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, Address, AgentId, Importance, SessionId, Task, TaskEventKind, TaskId, TaskStatus,
    TurnState, WakeAttempt, WakeChannel, WakeKind, WakeOutcome, WakeTrigger,
};
use axle::events::{Event, EventBus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{MessageService, NewMessage};
use axle::service::tasks::{Caller, ClaimOutcome, Completion, NewTask, TaskService};
use axle::service::wake::WakeService;
use axle::store::{AttemptQuery, PendingWake, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast;

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const PA: &str = "github.com/acme/a";
const PB: &str = "github.com/acme/b";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    bus: EventBus,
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
                .with_events(bus.clone())
                .with_wake(wake.clone()),
        );
        Self {
            store,
            clock,
            bus,
            wake,
            tasks,
            messages,
            events,
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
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

    /// The hook's report that the turn ended, then 6 s of idling (past the settle time) with a
    /// heartbeat, then the ticker.
    async fn go_idle_and_tick(&self, s: &Resolved) {
        self.wake
            .on_turn(s.session.id, TurnState::Idle)
            .await
            .unwrap();
        self.clock.advance(Duration::seconds(6));
        self.beat(s).await;
        self.wake.tick().await.unwrap();
    }

    async fn task(&self, key: &str, title: &str, requires_plan: bool) -> Task {
        let project_id = self
            .store
            .upsert_project(key, key, self.now())
            .await
            .unwrap()
            .id;
        self.tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id,
                    title: title.into(),
                    requires_plan: Some(requires_plan),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn claim(&self, s: &Resolved, id: TaskId) {
        assert!(matches!(
            self.tasks.claim(s, id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }

    async fn human_post(&self, task: TaskId, body: &str) {
        self.messages
            .send(&Actor::Human, message(Address::Task(task), body))
            .await
            .unwrap();
    }

    async fn post(&self, by: &Resolved, task: TaskId, body: &str) {
        self.messages
            .send(
                &Actor::Agent(by.agent.id, by.session.id),
                message(Address::Task(task), body),
            )
            .await
            .unwrap();
    }

    async fn count(
        &self,
        outcome: WakeOutcome,
        session: Option<SessionId>,
        task: Option<TaskId>,
    ) -> u32 {
        self.store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome,
                session,
                task,
                from_agent: None,
                triggers: None,
                since: T0 - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
    }

    async fn pending(&self, s: &Resolved) -> Vec<PendingWake> {
        self.store.pending_wakes(Some(s.session.id)).await.unwrap()
    }

    async fn history(&self, task: TaskId, kind: TaskEventKind) -> usize {
        self.store
            .task_events(task)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == kind)
            .count()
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

    async fn quiet(&self, key: &str, ranges: &[(&str, &str)]) {
        let project = self
            .store
            .upsert_project(key, key, self.now())
            .await
            .unwrap();
        let ranges: Vec<_> = ranges
            .iter()
            .map(|(start, end)| serde_json::json!({"start": start, "end": end}))
            .collect();
        axle::service::settings::set(
            &*self.store,
            self.now(),
            axle::settings::SettingScope::Project(project.id),
            "work.quiet_hours",
            &serde_json::json!({"ranges": ranges, "human_mail_only": false}),
        )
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

store_matrix!(
    busy_session_leaves_a_pending_row_and_no_wake,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;

        env.human_post(task.id, "busy?").await;
        env.human_post(task.id, "still busy?").await;
        let s = Some(owner.session.id);
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 0);
        assert_eq!(env.count(WakeOutcome::Deferred, s, Some(task.id)).await, 2);
        assert!(env.wakes(owner.session.id).is_empty());
        let pending = env.pending(&owner).await;
        assert_eq!(pending.len(), 1, "one row per session and task");
        assert_eq!(pending[0].task, Some(task.id));
        assert_eq!(pending[0].trigger, WakeTrigger::HumanPost);
        assert_eq!(pending[0].at, env.now());
        // The task page shows the deferral once, with why.
        assert_eq!(env.history(task.id, TaskEventKind::WakeDeferred).await, 1);
        let events = env.store.task_events(task.id).await.unwrap();
        let deferred = events
            .iter()
            .find(|e| e.kind == TaskEventKind::WakeDeferred)
            .unwrap();
        assert_eq!(deferred.note.as_deref(), Some("busy"));

        // Ticks while it is still busy send nothing.
        env.clock.advance(Duration::seconds(30));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 0);
        assert_eq!(env.pending(&owner).await.len(), 1);
    }
);

store_matrix!(
    going_idle_sends_one_wake_naming_every_pending_task,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let posted = env.task(PA, "fix the build", false).await;
        let planned = env.task(PA, "plan the release", true).await;
        env.claim(&owner, posted.id).await;
        env.claim(&owner, planned.id).await;
        let (_, plan) = env
            .tasks
            .propose_plan(&owner, planned.id, "step 1".into(), None)
            .await
            .unwrap();
        env.busy(&owner).await;

        env.human_post(posted.id, "look at this").await;
        env.clock.advance(Duration::seconds(1));
        env.tasks
            .request_plan_changes(planned.id, plan.id, "split step 1")
            .await
            .unwrap();
        let pending = env.pending(&owner).await;
        assert_eq!(
            pending
                .iter()
                .map(|p| (p.task, p.trigger))
                .collect::<Vec<_>>(),
            vec![
                (Some(posted.id), WakeTrigger::HumanPost),
                (Some(planned.id), WakeTrigger::HumanDecision)
            ]
        );

        // The turn ends: idle for under the settle time is not free yet.
        env.wake
            .on_turn(owner.session.id, TurnState::Idle)
            .await
            .unwrap();
        let s = Some(owner.session.id);
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 0);
        assert_eq!(env.pending(&owner).await.len(), 2);

        env.clock.advance(Duration::seconds(6));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        // One wake (one prompt), logged `sent` for each task it names.
        let wakes = env.wakes(owner.session.id);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        let (task, text) = &wakes[0];
        assert_eq!(*task, None);
        assert!(text.contains(&posted.id.to_string()), "{text}");
        assert!(text.contains(&planned.id.to_string()), "{text}");
        assert!(text.contains("the human posted in your task"), "{text}");
        assert!(text.contains("the human decided on your plan"), "{text}");
        assert!(text.contains("2 of your tasks"), "{text}");
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(posted.id)).await, 1);
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(planned.id)).await, 1);
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(env.history(posted.id, TaskEventKind::WakeSent).await, 1);
        assert_eq!(env.history(planned.id, TaskEventKind::WakeSent).await, 1);

        // Sent once: later idle reports and ticks send nothing more.
        env.wake.tick().await.unwrap();
        env.wake
            .on_turn(owner.session.id, TurnState::Idle)
            .await
            .unwrap();
        assert!(env.wakes(owner.session.id).is_empty());
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 2);
    }
);

store_matrix!(
    turn_end_sends_deferred_wakes_once_settled_not_at_the_next_tick,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;
        env.human_post(task.id, "plan approved").await;
        assert_eq!(env.pending(&owner).await.len(), 1);
        let s = Some(owner.session.id);

        let shutdown = axle::http::Shutdown::new();
        let ticker = env.wake.clone().spawn_ticker(shutdown.clone());
        // The ticker's first tick runs at once and finds the session busy.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 0);

        // The parent's Stop reports idle (background subagents may still be running; their
        // hooks no longer report the parent busy). The settle passes by the server's clock.
        let stopped = std::time::Instant::now();
        env.wake
            .on_turn(owner.session.id, TurnState::Idle)
            .await
            .unwrap();
        env.clock.advance(Duration::seconds(6));
        env.beat(&owner).await;

        // Sent once the settle has passed, well before the next regular tick.
        let limit = axle::service::wake::TICK - std::time::Duration::from_secs(3);
        // (The ticker logs the row, then drops the pending wake: wait for both.)
        while (env.count(WakeOutcome::Sent, s, None).await == 0
            || !env.pending(&owner).await.is_empty())
            && stopped.elapsed() < limit
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(
            env.count(WakeOutcome::Sent, s, Some(task.id)).await,
            1,
            "not sent within {limit:?} of the turn ending"
        );
        assert!(env.pending(&owner).await.is_empty());
        shutdown.trigger();
        ticker.await.unwrap();
    }
);

store_matrix!(
    a_settled_event_flushes_deferred_wakes_on_another_replica,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;
        env.human_post(task.id, "please continue").await;

        let replica = Arc::new(
            WakeService::new(env.store.clone(), env.clock.clone(), &config())
                .with_events(env.bus.clone()),
        );
        let shutdown = axle::http::Shutdown::new();
        let ticker = replica.spawn_ticker(shutdown.clone());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let stopped = std::time::Instant::now();
        env.wake
            .on_turn(owner.session.id, TurnState::Idle)
            .await
            .unwrap();
        env.clock.advance(Duration::seconds(6));
        env.beat(&owner).await;

        let limit = axle::service::wake::TICK - std::time::Duration::from_secs(3);
        while env
            .count(WakeOutcome::Sent, Some(owner.session.id), Some(task.id))
            .await
            == 0
            && stopped.elapsed() < limit
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(
            env.count(WakeOutcome::Sent, Some(owner.session.id), Some(task.id))
                .await,
            1,
            "the settled event should wake the other replica's ticker within {limit:?}"
        );
        shutdown.trigger();
        ticker.await.unwrap();
    }
);

store_matrix!(a_single_pending_task_reads_as_a_plain_wake, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let owner = env.session_of(PA, "a").await;
    let task = env.task(PA, "fix the build", false).await;
    env.claim(&owner, task.id).await;
    env.busy(&owner).await;
    env.human_post(task.id, "look at this").await;
    env.go_idle_and_tick(&owner).await;
    let wakes = env.wakes(owner.session.id);
    assert_eq!(wakes.len(), 1);
    assert!(
        wakes[0].1.starts_with(
            "[axl wake] Axle started this turn because the human posted in your task."
        ),
        "{}",
        wakes[0].1
    );
    assert!(
        wakes[0].1.ends_with(&format!(
            "Next: call task_get with id {} and read the newest posts in its thread.",
            task.id
        )),
        "{}",
        wakes[0].1
    );
});

store_matrix!(
    a_pending_row_is_dropped_once_its_task_is_done,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;
        env.human_post(task.id, "look at this").await;
        assert_eq!(env.pending(&owner).await.len(), 1);

        let done = env
            .tasks
            .complete(
                &owner,
                task.id,
                Completion {
                    summary: "fixed".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        env.go_idle_and_tick(&owner).await;
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(
            env.count(WakeOutcome::Sent, Some(owner.session.id), None)
                .await,
            0
        );
        assert!(env.wakes(owner.session.id).is_empty());
    }
);

store_matrix!(
    quiet_hours_keep_a_pending_row_until_they_end,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;
        env.human_post(task.id, "look at this").await;

        // T0 is 09:00 (the server's local time is UTC here): quiet until 10:00.
        env.quiet(PA, &[("08:00", "10:00")]).await;
        env.go_idle_and_tick(&owner).await;
        let s = Some(owner.session.id);
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 0);
        assert_eq!(env.pending(&owner).await.len(), 1, "still pending");
        assert!(env.wakes(owner.session.id).is_empty());

        env.clock.advance(Duration::hours(1));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(task.id)).await, 1);
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(env.wakes(owner.session.id).len(), 1);
    }
);

store_matrix!(
    autonomy_off_drops_a_pending_autonomy_wake_before_delivery,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session_of(PA, "autonomy-pending").await;
        env.idle(&s).await;
        let task = env.task(PA, "resume pending task", false).await;
        env.claim(&s, task.id).await;
        axle::service::settings::set(
            &*env.store,
            env.now(),
            axle::settings::SettingScope::Project(task.project_id),
            "work.autonomy",
            &serde_json::json!("resume"),
        )
        .await
        .unwrap();
        env.store
            .defer_wakes(&[PendingWake {
                session: s.session.id,
                task: Some(task.id),
                trigger: WakeTrigger::AutonomyResume,
                from: None,
                at: env.now(),
            }])
            .await
            .unwrap();

        axle::service::settings::set(
            &*env.store,
            env.now(),
            axle::settings::SettingScope::Project(task.project_id),
            "work.autonomy",
            &serde_json::json!("off"),
        )
        .await
        .unwrap();
        env.wake.fire_pending(s.session.id).await.unwrap();

        assert!(env.pending(&s).await.is_empty());
        assert_eq!(
            env.count(WakeOutcome::Refused, Some(s.session.id), Some(task.id))
                .await,
            1
        );
        assert_eq!(
            env.store
                .count_wake_attempts(&AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Sent,
                    session: Some(s.session.id),
                    task: Some(task.id),
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::AutonomyResume]),
                    since: T0 - Duration::days(1),
                    per_prompt: false,
                })
                .await
                .unwrap(),
            0
        );
    }
);

store_matrix!(
    a_deferred_peer_wake_counts_against_the_peer_budget,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PB, "b").await;
        let ta = env.task(PA, "a's task", false).await;
        let tb = env.task(PB, "b's task", false).await;
        env.claim(&a, ta.id).await;
        env.claim(&b, tb.id).await;
        env.busy(&b).await;

        env.post(&a, tb.id, "your build broke mine").await;
        let pending = env.pending(&b).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].trigger, WakeTrigger::PeerPost);
        assert_eq!(pending[0].from, Some(a.agent.id));

        env.go_idle_and_tick(&b).await;
        let peer_sent = env
            .store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: Some(b.session.id),
                task: None,
                from_agent: Some(a.agent.id),
                triggers: Some(vec![WakeTrigger::PeerPost]),
                since: T0 - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap();
        assert_eq!(peer_sent, 1, "sent as a peer wake from a");
    }
);

store_matrix!(
    a_peer_wake_over_budget_is_skipped_not_deferred,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PB, "b").await;
        let ta = env.task(PA, "a's task", false).await;
        let tb = env.task(PB, "b's task", false).await;
        env.claim(&a, ta.id).await;
        env.claim(&b, tb.id).await;
        // a has already woken b three times this hour: the pair budget is spent.
        for i in 0..3 {
            spent_peer_wake(&env, b.session.id, a.agent.id, tb.id, i).await;
        }
        env.busy(&b).await;

        env.post(&a, tb.id, "one more thing").await;
        let s = Some(b.session.id);
        assert!(env.pending(&b).await.is_empty(), "not deferred");
        assert_eq!(env.count(WakeOutcome::Deferred, s, None).await, 0);
        assert_eq!(env.count(WakeOutcome::Skipped, s, Some(tb.id)).await, 1);
        env.go_idle_and_tick(&b).await;
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 3);
    }
);

store_matrix!(
    a_peer_row_whose_budget_ran_out_while_pending_is_skipped,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PB, "b").await;
        let ta = env.task(PA, "a's task", false).await;
        let tb = env.task(PB, "b's task", false).await;
        env.claim(&a, ta.id).await;
        env.claim(&b, tb.id).await;
        env.busy(&b).await;
        env.post(&a, tb.id, "your build broke mine").await;
        assert_eq!(env.pending(&b).await.len(), 1);
        // Before b is free, a spends its budget on b's other sessions' wakes.
        for i in 0..3 {
            spent_peer_wake(&env, b.session.id, a.agent.id, tb.id, i).await;
        }

        env.go_idle_and_tick(&b).await;
        let s = Some(b.session.id);
        assert!(env.pending(&b).await.is_empty());
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 3);
        assert_eq!(env.count(WakeOutcome::Skipped, s, Some(tb.id)).await, 1);
    }
);

store_matrix!(
    a_direct_wake_covers_the_pending_row_for_its_task,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;
        env.human_post(task.id, "busy?").await;
        assert_eq!(env.pending(&owner).await.len(), 1);

        // Idle long enough (as an idle report would leave it), then another post wakes it.
        env.idle(&owner).await;
        env.human_post(task.id, "now?").await;
        let s = Some(owner.session.id);
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(task.id)).await, 1);
        assert!(env.pending(&owner).await.is_empty());
    }
);

store_matrix!(
    a_session_that_cannot_be_woken_defers_nothing,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        // Never reported its turn and has no wake channel.
        env.human_post(task.id, "hello?").await;
        assert!(env.pending(&owner).await.is_empty());
        // Busy, but its heartbeat went stale: held for when it returns (see `wake_hold`).
        env.busy(&owner).await;
        env.clock.advance(Duration::hours(1));
        env.human_post(task.id, "anyone?").await;
        assert_eq!(env.pending(&owner).await.len(), 1);
        assert_eq!(
            env.count(WakeOutcome::Deferred, Some(owner.session.id), None)
                .await,
            1
        );
    }
);

store_matrix!(
    pending_rows_from_one_poster_share_its_pair_budget,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PB, "b").await;
        let ta = env.task(PA, "a's task", false).await;
        let tb1 = env.task(PB, "b's first", false).await;
        let tb2 = env.task(PB, "b's second", false).await;
        env.claim(&a, ta.id).await;
        env.claim(&b, tb1.id).await;
        env.claim(&b, tb2.id).await;
        // a has woken b twice this hour: one more fits the pair budget of 3.
        for i in 0..2 {
            spent_peer_wake(&env, b.session.id, a.agent.id, tb1.id, i).await;
        }
        env.busy(&b).await;
        env.post(&a, tb1.id, "first").await;
        env.post(&a, tb2.id, "second").await;
        assert_eq!(env.pending(&b).await.len(), 2, "both deferred");

        env.go_idle_and_tick(&b).await;
        let peer = |outcome| AttemptQuery {
            kind: WakeKind::Wake,
            outcome,
            session: Some(b.session.id),
            task: None,
            from_agent: Some(a.agent.id),
            triggers: Some(vec![WakeTrigger::PeerPost]),
            since: env.now() - Duration::seconds(30),
            per_prompt: false,
        };
        assert_eq!(
            env.store
                .count_wake_attempts(&peer(WakeOutcome::Sent))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            env.store
                .count_wake_attempts(&peer(WakeOutcome::Skipped))
                .await
                .unwrap(),
            1
        );
        assert!(env.pending(&b).await.is_empty());
    }
);

store_matrix!(a_coalesced_wake_uses_one_session_cap_slot, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let owner = env.session_of(PA, "a").await;
    let t1 = env.task(PA, "one", false).await;
    let t2 = env.task(PA, "two", false).await;
    env.claim(&owner, t1.id).await;
    env.claim(&owner, t2.id).await;
    env.busy(&owner).await;
    env.human_post(t1.id, "look").await;
    env.human_post(t2.id, "look too").await;
    env.go_idle_and_tick(&owner).await;

    let sent = |per_prompt, task| AttemptQuery {
        kind: WakeKind::Wake,
        outcome: WakeOutcome::Sent,
        session: Some(owner.session.id),
        task,
        from_agent: None,
        triggers: None,
        since: T0 - Duration::days(1),
        per_prompt,
    };
    let store = &env.store;
    let count = |q: AttemptQuery| async move { store.count_wake_attempts(&q).await.unwrap() };
    assert_eq!(count(sent(false, None)).await, 2, "a row per task");
    assert_eq!(count(sent(true, None)).await, 1, "one prompt");
    // Each task's own gap still sees its wake.
    assert_eq!(count(sent(false, Some(t1.id))).await, 1);
    assert_eq!(count(sent(false, Some(t2.id))).await, 1);
});

store_matrix!(
    peer_rows_over_the_batch_budget_stay_while_the_session_is_busy,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PB, "b").await;
        let ta = env.task(PA, "a's task", false).await;
        let tb1 = env.task(PB, "b's first", false).await;
        let tb2 = env.task(PB, "b's second", false).await;
        env.claim(&a, ta.id).await;
        env.claim(&b, tb1.id).await;
        env.claim(&b, tb2.id).await;
        // One slot of a's pair budget to b is left.
        for i in 0..2 {
            spent_peer_wake(&env, b.session.id, a.agent.id, tb1.id, i).await;
        }
        env.busy(&b).await;
        env.post(&a, tb1.id, "first").await;
        env.post(&a, tb2.id, "second").await;
        assert_eq!(env.pending(&b).await.len(), 2);

        // A tick while b is still busy: the batch cannot be sent, so nothing is skipped.
        env.clock.advance(Duration::seconds(30));
        env.beat(&b).await;
        env.wake.tick().await.unwrap();
        let s = Some(b.session.id);
        assert_eq!(env.pending(&b).await.len(), 2, "both rows stay");
        assert_eq!(env.count(WakeOutcome::Skipped, s, None).await, 0);

        // The old wakes age out of the hour; b goes idle: both are sent, in one prompt.
        env.clock.advance(Duration::minutes(55));
        env.beat(&b).await;
        env.go_idle_and_tick(&b).await;
        assert!(env.pending(&b).await.is_empty());
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(tb1.id)).await, 3);
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(tb2.id)).await, 1);
        assert_eq!(env.count(WakeOutcome::Skipped, s, None).await, 0);
    }
);

/// A `sent` peer wake of `session` from `from` about `task`, `i` minutes before now.
async fn spent_peer_wake(env: &Env, session: SessionId, from: AgentId, task: TaskId, i: i64) {
    env.store
        .insert_wake_attempt(&WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger: WakeTrigger::PeerPost,
            task_id: Some(task),
            session_id: Some(session),
            from_agent_id: Some(from),
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Sent,
            detail: None,
            pr_url: None,
            at: env.now() - Duration::minutes(10 + i),
        })
        .await
        .unwrap();
}

store_matrix!(
    pending_wakes_round_trip,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_of(PA, "a").await;
        let b = env.session_of(PB, "b").await;
        let t1 = env.task(PA, "one", false).await;
        let t2 = env.task(PA, "two", false).await;
        let row = |session: SessionId, task: TaskId, trigger, from, at| PendingWake {
            session,
            task: Some(task),
            trigger,
            from,
            at,
        };
        let s = &*env.store;
        assert!(
            s.defer_wake(&row(a.session.id, t1.id, WakeTrigger::HumanPost, None, T0))
                .await
                .unwrap()
        );
        assert!(
            s.defer_wake(&row(b.session.id, t2.id, WakeTrigger::CiFailing, None, T0))
                .await
                .unwrap()
        );
        // A later trigger replaces the row's trigger, sender and time.
        let later = T0 + Duration::seconds(5);
        let replaced = row(
            a.session.id,
            t1.id,
            WakeTrigger::PeerPost,
            Some(b.agent.id),
            later,
        );
        assert!(!s.defer_wake(&replaced).await.unwrap());
        assert_eq!(
            s.pending_wakes(Some(a.session.id)).await.unwrap(),
            vec![replaced.clone()]
        );
        assert_eq!(
            s.pending_wakes(None)
                .await
                .unwrap()
                .iter()
                .map(|w| w.task)
                .collect::<Vec<_>>(),
            vec![Some(t2.id), Some(t1.id)],
            "oldest first"
        );
        assert!(
            s.drop_pending_wake(a.session.id, Some(t1.id))
                .await
                .unwrap()
        );
        assert!(
            !s.drop_pending_wake(a.session.id, Some(t1.id))
                .await
                .unwrap()
        );
        assert!(
            s.pending_wakes(Some(a.session.id))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.pending_wakes(None).await.unwrap().len(), 1);
    }
);

store_matrix!(taskless_inbox_wakes_coalesce_per_session, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let session = env.session_of(PA, "a").await;
    let first = PendingWake {
        session: session.session.id,
        task: None,
        trigger: WakeTrigger::HumanReply,
        from: None,
        at: T0,
    };
    let s = &*env.store;
    assert!(s.defer_wake(&first).await.unwrap());

    let latest = PendingWake {
        trigger: WakeTrigger::HumanReply,
        at: T0 + Duration::seconds(5),
        ..first.clone()
    };
    assert!(!s.defer_wake(&latest).await.unwrap());
    assert_eq!(
        s.pending_wakes(Some(session.session.id)).await.unwrap(),
        [latest]
    );
    assert!(s.drop_pending_wake(session.session.id, None).await.unwrap());
    assert!(!s.drop_pending_wake(session.session.id, None).await.unwrap());
    assert!(
        s.pending_wakes(Some(session.session.id))
            .await
            .unwrap()
            .is_empty()
    );
});

/// The `WakeRequested` events for `session` so far, as `(task, steer_ok)`.
fn steer_events(env: &mut Env, session: SessionId) -> Vec<(Option<TaskId>, bool)> {
    let mut out = Vec::new();
    while let Ok(e) = env.events.try_recv() {
        if let Event::WakeRequested {
            session: s,
            task,
            steer_ok,
            ..
        } = e
            && s == session
        {
            out.push((task, steer_ok));
        }
    }
    out
}

store_matrix!(
    busy_codex_session_steers_human_mail_and_defers_peer_mail,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let peer = env.session_of(PB, "b").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        // Live on Codex's app-server, in the middle of a turn.
        env.store
            .report_turn(
                owner.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::CodexAppServer),
                env.now() - Duration::seconds(10),
            )
            .await
            .unwrap();
        env.beat(&owner).await;
        env.wake
            .on_turn(owner.session.id, TurnState::Busy)
            .await
            .unwrap();
        steer_events(&mut env, owner.session.id);

        // Human mail steers the running turn, once, with nothing deferred.
        env.human_post(task.id, "look at this now").await;
        assert_eq!(
            steer_events(&mut env, owner.session.id),
            [(Some(task.id), true)]
        );
        assert!(env.pending(&owner).await.is_empty());

        // Peer mail to the same busy session is deferred, not steered.
        env.post(&peer, task.id, "a note from a peer").await;
        assert!(steer_events(&mut env, owner.session.id).is_empty());
        let pending = env.pending(&owner).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].trigger, WakeTrigger::PeerPost);

        // Once the session is idle (and past the task's wake gap), the deferred wake fires.
        env.clock.advance(Duration::minutes(6));
        env.beat(&owner).await;
        env.go_idle_and_tick(&owner).await;
        let fired = steer_events(&mut env, owner.session.id);
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert!(!fired[0].1, "a deferred wake never steers");
        assert!(env.pending(&owner).await.is_empty());
    }
);

/// The note of `task`'s newest `wake_deferred` history event (the wake log's detail too).
async fn deferred_note(env: &Env, task: TaskId) -> Option<String> {
    env.store
        .task_events(task)
        .await
        .unwrap()
        .into_iter()
        .rfind(|e| e.kind == TaskEventKind::WakeDeferred)
        .and_then(|e| e.note)
}

store_matrix!(
    a_plan_approval_inside_the_task_gap_still_wakes,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "plan the release", true).await;
        env.claim(&owner, task.id).await;
        let (_, first) = env
            .tasks
            .propose_plan(&owner, task.id, "step 1".into(), None)
            .await
            .unwrap();
        env.idle(&owner).await;
        let s = Some(owner.session.id);

        // The human asks for changes: the idle session is woken.
        env.tasks
            .request_plan_changes(task.id, first.id, "split step 1")
            .await
            .unwrap();
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(task.id)).await, 1);
        env.wake
            .on_turn(owner.session.id, TurnState::Busy)
            .await
            .unwrap();
        let (_, second) = env
            .tasks
            .propose_plan(&owner, task.id, "step 1a, step 1b".into(), None)
            .await
            .unwrap();
        env.wakes(owner.session.id);

        // Two minutes later, idle again, the human approves: inside the task gap, but a
        // wake the human caused is not held by it.
        env.clock.advance(Duration::minutes(2));
        env.idle(&owner).await;
        env.tasks.approve_plan(task.id, second.id).await.unwrap();
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(task.id)).await, 2);
        assert_eq!(env.count(WakeOutcome::Deferred, s, Some(task.id)).await, 0);
        let wakes = env.wakes(owner.session.id);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(
            wakes[0].1.contains("the human decided on your plan"),
            "{}",
            wakes[0].1
        );
    }
);

store_matrix!(
    a_peer_post_inside_the_task_gap_is_deferred_then_sent,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let peer = env.session_of(PB, "b").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.idle(&owner).await;
        let s = Some(owner.session.id);

        env.human_post(task.id, "look at this").await;
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(task.id)).await, 1);
        env.wake
            .on_turn(owner.session.id, TurnState::Busy)
            .await
            .unwrap();
        env.clock.advance(Duration::minutes(2));
        env.idle(&owner).await;
        env.wakes(owner.session.id);

        // A peer post two minutes later: the task gap holds it, as a deferred wake.
        env.post(&peer, task.id, "a note from a peer").await;
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(task.id)).await, 1);
        assert_eq!(env.count(WakeOutcome::Deferred, s, Some(task.id)).await, 1);
        let pending = env.pending(&owner).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].trigger, WakeTrigger::PeerPost);
        assert_eq!(
            deferred_note(&env, task.id).await.as_deref(),
            Some("task gap: 1 wake per task per 5 minutes")
        );

        // The ticker leaves it while the gap holds ...
        env.clock.advance(Duration::minutes(1));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert!(env.wakes(owner.session.id).is_empty());
        assert_eq!(env.pending(&owner).await.len(), 1);

        // ... and sends it once the gap has passed, the session idle all along.
        env.clock
            .advance(Duration::minutes(2) + Duration::seconds(1));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        let wakes = env.wakes(owner.session.id);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(
            wakes[0].1.contains("a peer posted in your task"),
            "{}",
            wakes[0].1
        );
        assert_eq!(env.count(WakeOutcome::Sent, s, Some(task.id)).await, 2);
        assert!(env.pending(&owner).await.is_empty());
    }
);

store_matrix!(a_human_wake_bypasses_the_session_cap, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let owner = env.session_of(PA, "a").await;
    let first = env.task(PA, "fix the build", false).await;
    let second = env.task(PA, "ship the release", false).await;
    env.claim(&owner, first.id).await;
    env.claim(&owner, second.id).await;
    env.idle(&owner).await;
    let s = Some(owner.session.id);

    env.human_post(first.id, "look at this").await;
    env.wake
        .on_turn(owner.session.id, TurnState::Busy)
        .await
        .unwrap();
    env.clock.advance(Duration::seconds(20));
    env.idle(&owner).await;
    env.wakes(owner.session.id);

    // Human mail bypasses the minute cap, so the second human post wakes immediately.
    env.human_post(second.id, "and this").await;
    assert_eq!(env.count(WakeOutcome::Sent, s, Some(second.id)).await, 1);
    assert_eq!(
        env.count(WakeOutcome::Deferred, s, Some(second.id)).await,
        0
    );
    assert_eq!(env.history(second.id, TaskEventKind::WakeDeferred).await, 0);
    let wakes = env.wakes(owner.session.id);
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(
        wakes[0].1.contains(&second.id.to_string()),
        "{}",
        wakes[0].1
    );
    assert_eq!(env.count(WakeOutcome::Sent, s, Some(second.id)).await, 1);
    assert!(env.pending(&owner).await.is_empty());
});

store_matrix!(
    an_unwakeable_owner_is_logged_skipped_with_why,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        // The session never reported a wake channel.
        env.human_post(task.id, "look at this").await;
        let s = Some(owner.session.id);
        assert_eq!(env.count(WakeOutcome::Sent, s, None).await, 0);
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(env.count(WakeOutcome::Skipped, s, Some(task.id)).await, 1);
    }
);

store_matrix!(
    deferred_lists_priority_first,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let first = env.task(PA, "fix the build", false).await;
        let second = env.task(PA, "tidy the docs", false).await;
        let third = env.task(PA, "fix prod", false).await;
        env.tasks
            .set_priority(Caller::Human, third.id, axle::domain::Priority::Urgent)
            .await
            .unwrap();
        for t in [&first, &second, &third] {
            env.claim(&owner, t.id).await;
        }
        env.busy(&owner).await;
        for t in [&first, &second, &third] {
            env.human_post(t.id, "look at this").await;
            env.clock.advance(Duration::seconds(1));
        }
        assert_eq!(env.pending(&owner).await.len(), 3);
        env.wake
            .on_turn(owner.session.id, TurnState::Idle)
            .await
            .unwrap();
        env.clock.advance(Duration::seconds(6));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        let wakes = env.wakes(owner.session.id);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        let text = &wakes[0].1;
        let at = |id: TaskId| text.find(&format!("Task {id} in ")).unwrap();
        assert!(at(third.id) < at(first.id), "{text}");
        assert!(at(first.id) < at(second.id), "{text}");
        assert!(
            text.contains(&format!(
                "\nTask {} in {PA} (the human posted in your task; urgent priority):\n",
                third.id
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "\nTask {} in {PA} (the human posted in your task):\n",
                first.id
            )),
            "{text}"
        );
    }
);

store_matrix!(
    next_due_includes_settled_flush,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;
        env.human_post(task.id, "plan approved").await;
        assert_eq!(env.pending(&owner).await.len(), 1);
        let timers = env.store.wake_due_at(env.now()).await.unwrap();
        assert_eq!(env.wake.next_due().await.unwrap(), timers, "no flush yet");

        // The turn ends with the wake still held by the settle: the flush is due then.
        let settled = env.now();
        env.wake
            .on_turn(owner.session.id, TurnState::Idle)
            .await
            .unwrap();
        let due = env.wake.next_due().await.unwrap().expect("a flush is due");
        assert!(
            due <= settled + axle::service::wake::SETTLED_FLUSH,
            "{due} after the flush"
        );

        // A tick before the flush's time keeps it.
        env.wake.tick().await.unwrap();
        assert_eq!(env.wake.next_due().await.unwrap(), Some(due));

        // Past the settle, a tick sends it and only the timers are left.
        env.clock.advance(Duration::seconds(6));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(
            env.wake.next_due().await.unwrap(),
            env.store.wake_due_at(env.now()).await.unwrap()
        );
    }
);

store_matrix!(next_due_keeps_later_settle_deadlines, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let first = env.session_of(PA, "a").await;
    let second = env.session_of(PB, "b").await;
    let t1 = env.task(PA, "first task", false).await;
    let t2 = env.task(PB, "second task", false).await;
    env.claim(&first, t1.id).await;
    env.claim(&second, t2.id).await;
    env.busy(&first).await;
    env.busy(&second).await;
    env.human_post(t1.id, "look").await;
    env.human_post(t2.id, "look").await;
    let timers = env.store.wake_due_at(env.now()).await.unwrap();
    let flush = |at: OffsetDateTime| {
        let f = at + axle::service::wake::SETTLED_FLUSH;
        Some(timers.map_or(f, |t| t.min(f)))
    };

    // The first turn ends at t=0, the second at t=4: two overlapping settle windows.
    let first_end = env.now();
    env.wake
        .on_turn(first.session.id, TurnState::Idle)
        .await
        .unwrap();
    env.clock.advance(Duration::seconds(4));
    let second_end = env.now();
    env.beat(&first).await;
    env.wake
        .on_turn(second.session.id, TurnState::Idle)
        .await
        .unwrap();
    assert_eq!(env.wake.next_due().await.unwrap(), flush(first_end));

    // The first flush: its wake goes, the second session's deadline stays.
    env.clock.advance(Duration::seconds(2));
    env.beat(&first).await;
    env.beat(&second).await;
    env.wake.tick().await.unwrap();
    assert!(env.pending(&first).await.is_empty(), "first flushed");
    assert_eq!(env.pending(&second).await.len(), 1, "second still settling");
    assert_eq!(env.wake.next_due().await.unwrap(), flush(second_end));

    // At its own deadline the second wake goes too.
    env.clock
        .advance(second_end + axle::service::wake::SETTLED_FLUSH - env.now());
    env.beat(&first).await;
    env.beat(&second).await;
    env.wake.tick().await.unwrap();
    assert!(env.pending(&second).await.is_empty(), "second flushed");
    assert_eq!(
        env.wake.next_due().await.unwrap(),
        env.store.wake_due_at(env.now()).await.unwrap()
    );
});

fn finding(id: i64) -> axle::store::NewFinding {
    axle::store::NewFinding {
        comment_id: id,
        severity: axle::domain::Severity::P2,
        author: "chatgpt-codex-connector".into(),
        title: "Guard the write".into(),
        path: Some("src/lib.rs".into()),
        line: Some(1),
        url: None,
    }
}

/// A review read of PR 7 of `task` with comment cursor `cursor`.
fn review(
    task: TaskId,
    cursor: i64,
    findings: Vec<axle::store::NewFinding>,
    settled: Vec<(i64, axle::domain::FindingState)>,
    now: OffsetDateTime,
) -> axle::store::ReviewWrite {
    axle::store::ReviewWrite {
        task,
        number: 7,
        review_state: axle::domain::ReviewState::Commented,
        comment_cursor: cursor,
        review_cursor: 0,
        rounds: None,
        next_counted: None,
        recount: None,
        repo: "acme/a".into(),
        codex_commits: Vec::new(),
        codex_clean_commits: Vec::new(),
        findings,
        settled,
        note: None,
        now,
    }
}

/// The owner of `task` gets one review wake now; a second within the minute is held by the
/// session cap and deferred. Returns the owner.
async fn capped_review_wake(env: &mut Env, task: &Task) -> Resolved {
    let owner = env.session_of(PA, "a").await;
    env.claim(&owner, task.id).await;
    env.store
        .link_pr(&axle::store::LinkPrRequest {
            task: task.id,
            pr: axle::store::NewTaskPr {
                repo: "acme/a".into(),
                number: Some(7),
                url: "https://github.com/acme/a/pull/7".into(),
                linked_by: axle::domain::PrLinkedBy::Agent,
                project_id: None,
            },
            actor: Actor::Agent(owner.agent.id, owner.session.id),
            token: Some(owner.session.token_id),
            now: env.now(),
        })
        .await
        .unwrap();
    // Codex left a P2 finding on it.
    assert!(
        env.store
            .record_review(&review(task.id, 1, vec![finding(1)], vec![], env.now()))
            .await
            .unwrap()
    );
    env.idle(&owner).await;
    let task = env.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(
        env.wake
            .wake_owner(&task, WakeTrigger::ReviewActivity, None)
            .await
            .unwrap(),
        Some(owner.session.id)
    );
    // It took the wake and went idle again 20 s later; more review comments arrive.
    env.wake
        .on_turn(owner.session.id, TurnState::Busy)
        .await
        .unwrap();
    env.clock.advance(Duration::seconds(20));
    env.wake
        .on_turn(owner.session.id, TurnState::Idle)
        .await
        .unwrap();
    env.clock.advance(Duration::seconds(6));
    env.beat(&owner).await;
    assert_eq!(
        env.wake
            .wake_owner(&task, WakeTrigger::ReviewActivity, None)
            .await
            .unwrap(),
        None
    );
    assert_eq!(env.pending(&owner).await.len(), 1, "capped means deferred");
    assert_eq!(env.wakes(owner.session.id).len(), 1);
    owner
}

store_matrix!(
    a_capped_review_wake_is_sent_after_the_window,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let task = env.task(PA, "fix the review", false).await;
        let owner = capped_review_wake(&mut env, &task).await;
        // Inside the window (the task gap is 5 minutes) it stays pending.
        env.clock.advance(Duration::minutes(2));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert_eq!(env.pending(&owner).await.len(), 1);
        assert!(env.wakes(owner.session.id).is_empty());
        // Past it, the ticker sends it.
        env.clock.advance(Duration::minutes(3));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert!(env.pending(&owner).await.is_empty());
        let wakes = env.wakes(owner.session.id);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(wakes[0].1.contains(&task.id.to_string()), "{wakes:?}");
    }
);

store_matrix!(
    a_capped_review_wake_whose_thread_was_resolved_is_dropped,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let task = env.task(PA, "fix the review", false).await;
        let owner = capped_review_wake(&mut env, &task).await;
        // Other progress does not settle it: still pending.
        env.clock.advance(Duration::minutes(1));
        env.tasks
            .declare_paths(&owner, task.id, &["src/**".to_string()])
            .await
            .unwrap();
        assert_eq!(env.pending(&owner).await.len(), 1);
        // The owner answered the review thread meanwhile: the finding is settled.
        assert!(
            env.store
                .record_review(&review(
                    task.id,
                    1,
                    vec![],
                    vec![(1, axle::domain::FindingState::Answered)],
                    env.now(),
                ))
                .await
                .unwrap()
        );
        env.clock.advance(Duration::minutes(5));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert!(env.pending(&owner).await.is_empty());
        assert!(env.wakes(owner.session.id).is_empty());
        // A person's later comment (no finding) still wakes it.
        let task = env.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(
            env.wake
                .wake_owner(&task, WakeTrigger::ReviewActivity, None)
                .await
                .unwrap(),
            Some(owner.session.id)
        );
    }
);

store_matrix!(
    an_orphaned_tasks_wake_reaches_the_agents_live_session,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let old = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        let other = env.task(PA, "tidy the docs", false).await;
        env.claim(&old, task.id).await;
        env.claim(&old, other.id).await;
        env.idle(&old).await;
        // The old session ends (no heartbeat past the presence window); the same agent has
        // a live session on the host.
        env.clock.advance(Duration::minutes(5));
        let live = env.session_of(PA, "a").await;
        assert_eq!(live.agent.id, old.agent.id);
        env.idle(&live).await;
        let stale = env.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(
            env.wake
                .wake_owner(&stale, WakeTrigger::ReviewActivity, None)
                .await
                .unwrap(),
            Some(live.session.id)
        );
        let wakes = env.wakes(live.session.id);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(env.wakes(old.session.id).is_empty());
        // Both of the ended session's tasks moved; ownership by the agent did not.
        for id in [task.id, other.id] {
            let t = env.store.get_task(id).await.unwrap().unwrap();
            assert_eq!(t.owner_session_id, Some(live.session.id));
            assert_eq!(t.owner_agent_id, Some(old.agent.id));
            assert_eq!(t.status, TaskStatus::Claimed);
        }
        // The move is noted in the thread, and asking again moves nothing more.
        let thread = env.store.task_thread(task.id).await.unwrap();
        assert!(
            thread
                .iter()
                .any(|m| m.body.starts_with("Adopted: session")),
            "{thread:?}"
        );
        assert!(
            env.wake
                .adopt_orphans(live.session.id)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    a_live_session_adopts_its_agents_orphans_when_it_asks,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let old = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&old, task.id).await;
        let live = env.session_of(PA, "a").await;
        env.idle(&live).await;
        // While the old session heartbeats, nothing moves.
        env.beat(&old).await;
        assert!(
            env.wake
                .adopt_orphans(live.session.id)
                .await
                .unwrap()
                .is_empty()
        );
        // Another agent's live session never takes it.
        env.clock.advance(Duration::minutes(5));
        let stranger = env.session_of(PA, "b").await;
        env.idle(&stranger).await;
        assert!(
            env.wake
                .adopt_orphans(stranger.session.id)
                .await
                .unwrap()
                .is_empty()
        );
        env.idle(&live).await;
        assert_eq!(
            env.wake.adopt_orphans(live.session.id).await.unwrap(),
            vec![task.id]
        );
    }
);

store_matrix!(
    a_session_stuck_busy_gets_its_deferred_wakes,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;
        env.human_post(task.id, "look at this").await;
        assert_eq!(env.pending(&owner).await.len(), 1);
        // The turn end was lost: the bridge keeps heartbeating, nothing reports idle.
        env.clock.advance(Duration::minutes(59));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert_eq!(
            env.pending(&owner).await.len(),
            1,
            "within twice the stall minutes"
        );
        env.clock.advance(Duration::minutes(2));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        let s = env
            .store
            .get_session(owner.session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.turn_state, TurnState::Idle);
        // Released this pass; sent once the settle has passed.
        env.clock.advance(Duration::seconds(6));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(env.wakes(owner.session.id).len(), 1);
    }
);

/// The harness's own report that `s` is busy, made at the clock's now (the bridge repeats it
/// with this time until the next hook report).
async fn own_busy_report(env: &Env, s: &Resolved) {
    env.store
        .report_turn_at(
            s.session.id,
            Some(TurnState::Busy),
            None,
            Some(env.now()),
            env.now(),
        )
        .await
        .unwrap();
}

/// A subagent `s` started: in the background with an `output_path`, else in the foreground.
async fn delegate(env: &Env, s: &Resolved, output_path: Option<&str>) {
    env.store
        .record_delegation(&axle::store::DelegationDispatch {
            session: s.session.id,
            agent: s.agent.id,
            project: s.agent.project_id,
            call_id: Some("build"),
            description: "build the task",
            brief: "run the build",
            model: None,
            subagent_type: Some("general-purpose"),
            isolation: None,
            task_hints: &[],
            launch: Some(axle::store::DelegationLaunch {
                harness_agent_id: Some("sub-1"),
                output_path,
                completed: false,
            }),
            now: env.now(),
        })
        .await
        .unwrap();
}

/// A busy session holding a task with one deferred wake, its own turn reported now, and a
/// subagent started with `output_path`.
async fn busy_with_subagent(env: &Env, output_path: Option<&str>) -> Resolved {
    let owner = env.session_of(PA, "a").await;
    let task = env.task(PA, "fix the build", false).await;
    env.claim(&owner, task.id).await;
    env.busy(&owner).await;
    own_busy_report(env, &owner).await;
    env.human_post(task.id, "look at this").await;
    assert_eq!(env.pending(&owner).await.len(), 1);
    delegate(env, &owner, output_path).await;
    owner
}

/// `minutes` pass with a heartbeat and a (subagent's) tool call, then the ticker runs.
async fn quiet_step(env: &Env, s: &Resolved, minutes: i64) {
    env.clock.advance(Duration::minutes(minutes));
    env.beat(s).await;
    env.store
        .touch_tool_call(s.session.id, env.now())
        .await
        .unwrap();
    env.wake.tick().await.unwrap();
}

async fn turn_of(env: &Env, s: &Resolved) -> TurnState {
    env.store
        .get_session(s.session.id)
        .await
        .unwrap()
        .unwrap()
        .turn_state
}

store_matrix!(
    a_stale_busy_turn_is_released_despite_background_subagent_calls,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = busy_with_subagent(&env, Some("/tmp/sub-1.output")).await;
        // The Stop hook was lost; a background subagent keeps calling tools.
        for _ in 0..3 {
            quiet_step(&env, &owner, 4).await;
            assert_eq!(
                turn_of(&env, &owner).await,
                TurnState::Busy,
                "within 15 minutes"
            );
        }
        quiet_step(&env, &owner, 4).await;
        assert_eq!(turn_of(&env, &owner).await, TurnState::Idle);
        assert!(
            env.wakes(owner.session.id).is_empty(),
            "not before the settle"
        );
        env.clock.advance(Duration::seconds(6));
        env.beat(&owner).await;
        env.wake.tick().await.unwrap();
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(env.wakes(owner.session.id).len(), 1);
    }
);

store_matrix!(
    a_foreground_subagent_keeps_a_quiet_turn_busy,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let owner = busy_with_subagent(&env, None).await;
        for _ in 0..5 {
            quiet_step(&env, &owner, 4).await;
        }
        assert_eq!(turn_of(&env, &owner).await, TurnState::Busy);
        assert_eq!(env.pending(&owner).await.len(), 1);
        assert!(env.wakes(owner.session.id).is_empty());
    }
);

store_matrix!(
    a_fresh_own_turn_report_keeps_a_long_turn_busy,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        env.busy(&owner).await;
        own_busy_report(&env, &owner).await;
        for _ in 0..8 {
            env.clock.advance(Duration::minutes(5));
            env.beat(&owner).await;
            own_busy_report(&env, &owner).await;
            env.wake.tick().await.unwrap();
            assert_eq!(turn_of(&env, &owner).await, TurnState::Busy);
        }
    }
);

/// Links PR `number` of `acme/a` to `task` (held by `owner`), open at head `h<number>` with
/// `mergeable` and CI `ci`.
async fn open_pr(
    env: &Env,
    owner: &Resolved,
    task: TaskId,
    number: i64,
    mergeable: &str,
    ci: axle::domain::CiState,
) {
    env.store
        .link_pr(&axle::store::LinkPrRequest {
            task,
            pr: axle::store::NewTaskPr {
                repo: "acme/a".into(),
                number: Some(number),
                url: format!("https://github.com/acme/a/pull/{number}"),
                linked_by: axle::domain::PrLinkedBy::Agent,
                project_id: None,
            },
            actor: Actor::Agent(owner.agent.id, owner.session.id),
            token: Some(owner.session.token_id),
            now: env.now(),
        })
        .await
        .unwrap();
    set_pr(env, task, number, mergeable, ci).await;
}

async fn set_pr(env: &Env, task: TaskId, number: i64, mergeable: &str, ci: axle::domain::CiState) {
    env.store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/a".into(),
                number,
                state: axle::domain::PrState::Open,
                title: "Change".into(),
                head_ref: format!("feat/{number}"),
                head_sha: format!("h{number}"),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some(mergeable.into()),
                opened_at: None,
            },
            env.now(),
        )
        .await
        .unwrap();
    env.store
        .set_ci(&axle::store::CiWrite {
            task,
            repo: "acme/a".into(),
            number,
            head_sha: format!("h{number}"),
            state: ci,
            failing: Vec::new(),
            note: None,
            now: env.now(),
        })
        .await
        .unwrap();
}

store_matrix!(
    a_deferred_ci_wake_checks_every_pr_of_the_stack,
    |store: Arc<dyn Store>| async move {
        use axle::domain::CiState;
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "ship the stack", false).await;
        env.claim(&owner, task.id).await;
        // The bottom PR's CI fails; the top (current) PR is green.
        open_pr(&env, &owner, task.id, 7, "clean", CiState::Failing).await;
        open_pr(&env, &owner, task.id, 8, "clean", CiState::Passing).await;
        let current = env.store.task_pr(task.id).await.unwrap().unwrap();
        assert_eq!(current.number, Some(8));
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        env.busy(&owner).await;
        env.wake
            .wake_owner(&t, WakeTrigger::CiFailing, None)
            .await
            .unwrap();
        assert_eq!(env.pending(&owner).await.len(), 1);
        env.go_idle_and_tick(&owner).await;
        assert_eq!(env.wakes(owner.session.id).len(), 1, "kept for PR 7");
        // Once PR 7 is green too, a deferred CI wake is stale and dropped.
        env.clock.advance(Duration::minutes(6));
        set_pr(&env, task.id, 7, "clean", CiState::Passing).await;
        env.busy(&owner).await;
        env.wake
            .wake_owner(&t, WakeTrigger::CiFailing, None)
            .await
            .unwrap();
        assert_eq!(env.pending(&owner).await.len(), 1);
        env.go_idle_and_tick(&owner).await;
        assert!(env.pending(&owner).await.is_empty());
        assert!(env.wakes(owner.session.id).is_empty());
    }
);

store_matrix!(
    a_deferred_review_wake_keeps_its_reason_when_ci_follows,
    |store: Arc<dyn Store>| async move {
        use axle::domain::CiState;
        let mut env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the review", false).await;
        env.claim(&owner, task.id).await;
        open_pr(&env, &owner, task.id, 7, "clean", CiState::Passing).await;
        assert!(
            env.store
                .record_review(&review(task.id, 1, vec![finding(1)], vec![], env.now()))
                .await
                .unwrap()
        );
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        env.busy(&owner).await;
        // Review feedback, then CI fails, both while the owner is busy.
        env.wake
            .wake_owner(&t, WakeTrigger::ReviewActivity, None)
            .await
            .unwrap();
        set_pr(&env, task.id, 7, "clean", CiState::Failing).await;
        env.wake
            .wake_owner(&t, WakeTrigger::CiFailing, None)
            .await
            .unwrap();
        let rows = env.pending(&owner).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].trigger, WakeTrigger::ReviewActivity);
        // CI recovers before the session is free; the finding is still open: it goes.
        set_pr(&env, task.id, 7, "clean", CiState::Passing).await;
        env.go_idle_and_tick(&owner).await;
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(env.wakes(owner.session.id).len(), 1);
    }
);

/// The newest history event of `kind` on `task`: its note and payload trigger.
async fn newest_wake_event(
    env: &Env,
    task: TaskId,
    kind: TaskEventKind,
) -> Option<(Option<String>, Option<String>)> {
    env.store
        .task_events(task)
        .await
        .unwrap()
        .into_iter()
        .rfind(|e| e.kind == kind)
        .map(|e| {
            let trigger = e
                .payload
                .as_ref()
                .and_then(|p| p["trigger"].as_str().map(String::from));
            (e.note, trigger)
        })
}

store_matrix!(
    a_review_wake_folded_into_a_pending_ci_wake_is_recorded,
    |store: Arc<dyn Store>| async move {
        use axle::domain::CiState;
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the review", false).await;
        env.claim(&owner, task.id).await;
        open_pr(&env, &owner, task.id, 7, "clean", CiState::Failing).await;
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        env.busy(&owner).await;
        // CI fails while the owner is busy: deferred, a new row.
        env.wake
            .wake_owner(&t, WakeTrigger::CiFailing, None)
            .await
            .unwrap();
        assert_eq!(env.history(task.id, TaskEventKind::WakeDeferred).await, 1);
        // Review findings follow: the wake joins the row already pending, and the history
        // still says so, with why and what for.
        env.wake
            .wake_owner(&t, WakeTrigger::ReviewActivity, None)
            .await
            .unwrap();
        assert_eq!(env.pending(&owner).await.len(), 1);
        assert_eq!(env.history(task.id, TaskEventKind::WakeDeferred).await, 2);
        assert_eq!(
            newest_wake_event(&env, task.id, TaskEventKind::WakeDeferred).await,
            Some((Some("busy".into()), Some("review_activity".into())))
        );
    }
);

store_matrix!(
    a_skipped_owner_review_wake_records_wake_failed,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the review", false).await;
        env.claim(&owner, task.id).await;
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        // The session never set up a wake channel: the wake cannot be sent.
        env.wake
            .wake_owner(&t, WakeTrigger::ReviewActivity, None)
            .await
            .unwrap();
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(
            newest_wake_event(&env, task.id, TaskEventKind::WakeFailed).await,
            Some((
                Some("session has no wake channel".into()),
                Some("review_activity".into())
            ))
        );
        // A wake the owner owes no fix for leaves no history.
        env.wake
            .wake_owner(&t, WakeTrigger::PeerPost, None)
            .await
            .unwrap();
        assert_eq!(env.history(task.id, TaskEventKind::WakeFailed).await, 1);
    }
);

store_matrix!(
    a_paused_owner_review_wake_is_deferred_with_why,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the review", false).await;
        env.claim(&owner, task.id).await;
        env.idle(&owner).await;
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        env.store
            .put_server_settings(
                &axle::domain::ServerSettings {
                    wake_paused: true,
                    headless_paused: false,
                },
                env.now(),
            )
            .await
            .unwrap();
        env.wake
            .wake_owner(&t, WakeTrigger::CiFailing, None)
            .await
            .unwrap();
        env.wake
            .wake_owner(&t, WakeTrigger::ReviewActivity, None)
            .await
            .unwrap();
        // Paused wake-ups hold the wake in the queue: each one is in the history.
        assert_eq!(env.pending(&owner).await.len(), 1);
        assert_eq!(env.history(task.id, TaskEventKind::WakeDeferred).await, 2);
        assert_eq!(
            newest_wake_event(&env, task.id, TaskEventKind::WakeDeferred).await,
            Some((
                Some("wake-ups paused".into()),
                Some("review_activity".into())
            ))
        );
    }
);

/// The wake-log details of `session`'s attempts with `outcome`.
async fn details(env: &Env, session: SessionId, outcome: WakeOutcome) -> Vec<String> {
    env.wake
        .explain(None, Some(session), 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.outcome == outcome)
        .filter_map(|a| a.detail)
        .collect()
}

/// An owner holding `title`, wakeable, then asleep for an hour (its heartbeat stale).
async fn asleep(env: &Env, title: &str) -> (Resolved, Task) {
    let owner = env.session_of(PA, "laptop").await;
    let task = env.task(PA, title, false).await;
    env.claim(&owner, task.id).await;
    env.idle(&owner).await;
    env.clock.advance(Duration::hours(1));
    (owner, task)
}

store_matrix!(
    an_offline_owners_wake_is_held_and_sent_when_it_returns,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let (owner, task) = asleep(&env, "fix the build").await;
        let s = owner.session.id;

        env.human_post(task.id, "are you there?").await;
        assert_eq!(env.pending(&owner).await.len(), 1);
        assert_eq!(
            details(&env, s, WakeOutcome::Deferred).await,
            vec!["session offline".to_string()]
        );
        // Ticks while it sleeps send nothing and keep the row.
        env.wake.tick().await.unwrap();
        assert!(env.wakes(s).is_empty());
        assert_eq!(env.pending(&owner).await.len(), 1);

        // The lid opens: the bridge heartbeats idle, and the next tick sends it.
        env.idle(&owner).await;
        env.wake.tick().await.unwrap();
        let wakes = env.wakes(s);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(wakes[0].1.contains(&task.id.to_string()), "{wakes:?}");
        assert!(env.pending(&owner).await.is_empty());
    }
);

store_matrix!(a_held_wake_expires_after_a_day_offline, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let (owner, task) = asleep(&env, "fix the build").await;
    let s = owner.session.id;
    env.human_post(task.id, "are you there?").await;

    // A live session whose row is held by paused wake-ups never expires.
    let live = env.session_of(PB, "desk").await;
    let other = env.task(PB, "other", false).await;
    env.claim(&live, other.id).await;
    env.busy(&live).await;
    env.human_post(other.id, "later").await;
    env.store
        .put_server_settings(
            &axle::domain::ServerSettings {
                wake_paused: true,
                headless_paused: false,
            },
            env.now(),
        )
        .await
        .unwrap();
    env.go_idle_and_tick(&live).await;
    assert_eq!(env.pending(&live).await.len(), 1);

    env.clock.advance(Duration::hours(23));
    env.idle(&live).await;
    env.wake.tick().await.unwrap();
    assert_eq!(env.pending(&owner).await.len(), 1, "still held at 23h");

    env.clock.advance(Duration::hours(2));
    env.idle(&live).await;
    env.wake.tick().await.unwrap();
    assert!(env.pending(&owner).await.is_empty(), "gone at 25h");
    assert_eq!(
        details(&env, s, WakeOutcome::Refused).await,
        vec!["expired".to_string()]
    );
    assert!(env.wakes(s).is_empty());
    assert_eq!(env.pending(&live).await.len(), 1, "pause-held row stays");
});

store_matrix!(
    repeated_triggers_while_offline_send_one_wake,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let (owner, task) = asleep(&env, "fix the build").await;
        let s = owner.session.id;
        for body in ["one", "two", "three"] {
            env.human_post(task.id, body).await;
            env.clock.advance(Duration::minutes(10));
            env.wake.tick().await.unwrap();
            assert_eq!(env.pending(&owner).await.len(), 1, "{body}");
        }
        env.idle(&owner).await;
        env.wake.tick().await.unwrap();
        assert_eq!(env.wakes(s).len(), 1);
        assert!(env.pending(&owner).await.is_empty());

        // A session with no wake channel is not held for.
        let silent = env.session_of(PA, "silent").await;
        let quiet = env.task(PA, "quiet", false).await;
        env.claim(&silent, quiet.id).await;
        env.clock.advance(Duration::hours(1));
        env.human_post(quiet.id, "hello?").await;
        assert!(env.pending(&silent).await.is_empty());
    }
);

store_matrix!(
    a_later_trigger_kept_behind_a_human_one_extends_the_hold,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let (owner, task) = asleep(&env, "fix the build").await;
        let s = owner.session.id;
        env.human_post(task.id, "are you there?").await;
        env.clock.advance(Duration::hours(23));
        // A peer posts: the row keeps the human trigger and its time.
        let peer = env.session_of(PB, "peer").await;
        env.post(&peer, task.id, "me too").await;
        let pending = env.pending(&owner).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].trigger, WakeTrigger::HumanPost);
        assert_eq!(details(&env, s, WakeOutcome::Deferred).await.len(), 2);

        env.clock.advance(Duration::hours(2));
        env.wake.tick().await.unwrap();
        assert_eq!(
            env.pending(&owner).await.len(),
            1,
            "held a day from the peer post"
        );

        env.clock.advance(Duration::hours(23));
        env.wake.tick().await.unwrap();
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(
            details(&env, s, WakeOutcome::Refused).await,
            vec!["expired".to_string()]
        );
        assert!(env.wakes(s).is_empty());
    }
);

async fn forced(env: &Env, session: SessionId, task: TaskId, outcome: WakeOutcome) -> u32 {
    env.store
        .count_wake_attempts(&AttemptQuery {
            kind: WakeKind::Wake,
            outcome,
            session: Some(session),
            task: Some(task),
            from_agent: None,
            triggers: Some(vec![WakeTrigger::ForceWake]),
            since: T0 - Duration::days(1),
            per_prompt: false,
        })
        .await
        .unwrap()
}

store_matrix!(
    a_forced_wake_skips_quiet_hours_and_caps_but_not_the_pause,
    |store: Arc<dyn Store>| async move {
        use axle::service::wake::force::{ForceOutcome, ForceTarget, ForceWakeError};
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "fix the build", false).await;
        env.claim(&owner, task.id).await;
        env.idle(&owner).await;
        // T0 is 09:00 local: quiet hours now, and the session's minute cap is spent.
        env.quiet(PA, &[("08:00", "10:00")]).await;
        let other = env.task(PA, "something else", false).await;
        env.store
            .insert_wake_attempt(&WakeAttempt {
                id: uuid::Uuid::now_v7(),
                kind: WakeKind::Wake,
                trigger: WakeTrigger::HumanPost,
                task_id: Some(other.id),
                session_id: Some(owner.session.id),
                from_agent_id: None,
                runner_id: None,
                run_id: None,
                outcome: WakeOutcome::Sent,
                detail: None,
                pr_url: None,
                at: env.now(),
            })
            .await
            .unwrap();
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        let woken = env
            .wake
            .force_wake(&t, ForceTarget::Default, None)
            .await
            .unwrap();
        assert_eq!(woken.outcome, ForceOutcome::Sent);
        assert_eq!(
            forced(&env, owner.session.id, task.id, WakeOutcome::Sent).await,
            1
        );

        // Paused wake-ups hold: nothing is written.
        let paused = env.task(PA, "paused one", false).await;
        env.claim(&owner, paused.id).await;
        env.store
            .put_server_settings(
                &axle::domain::ServerSettings {
                    wake_paused: true,
                    headless_paused: false,
                },
                env.now(),
            )
            .await
            .unwrap();
        let t = env.store.get_task(paused.id).await.unwrap().unwrap();
        assert!(matches!(
            env.wake.force_wake(&t, ForceTarget::Default, None).await,
            Err(ForceWakeError::Paused)
        ));
        for outcome in [
            WakeOutcome::Sent,
            WakeOutcome::Deferred,
            WakeOutcome::Skipped,
            WakeOutcome::Held,
        ] {
            assert_eq!(forced(&env, owner.session.id, paused.id, outcome).await, 0);
        }
        assert!(
            env.pending(&owner)
                .await
                .iter()
                .all(|w| w.task != Some(paused.id))
        );
        assert_eq!(env.history(paused.id, TaskEventKind::WakeForced).await, 0);
    }
);

store_matrix!(
    a_forced_wake_is_held_for_offline_and_kept_for_a_non_holder,
    |store: Arc<dyn Store>| async move {
        use axle::service::wake::force::{ForceOutcome, ForceTarget};
        let mut env = Env::new(store);
        // An asleep holder: held, and woken once when it is back.
        let sleeper = env.session_of(PA, "laptop").await;
        let task = env.task(PA, "finish it", false).await;
        env.claim(&sleeper, task.id).await;
        env.idle(&sleeper).await;
        env.clock.advance(Duration::minutes(5));
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        let woken = env
            .wake
            .force_wake(&t, ForceTarget::Holder, None)
            .await
            .unwrap();
        assert_eq!(woken.outcome, ForceOutcome::HeldOffline);
        assert_eq!(env.pending(&sleeper).await.len(), 1);
        env.go_idle_and_tick(&sleeper).await;
        env.wake.tick().await.unwrap();
        assert_eq!(
            forced(&env, sleeper.session.id, task.id, WakeOutcome::Sent).await,
            1
        );
        assert!(env.pending(&sleeper).await.is_empty());

        // A busy agent that does not hold the task keeps its row until its turn ends.
        let holder = env.session_of(PA, "a").await;
        let busy = env.session_of(PA, "b").await;
        let held = env.task(PA, "held by a", false).await;
        env.claim(&holder, held.id).await;
        env.idle(&holder).await;
        env.busy(&busy).await;
        let t = env.store.get_task(held.id).await.unwrap().unwrap();
        let woken = env
            .wake
            .force_wake(&t, ForceTarget::Agent(busy.agent.id), None)
            .await
            .unwrap();
        assert_eq!(woken.outcome, ForceOutcome::Deferred);
        assert!(!woken.choice.holder);
        env.wake.tick().await.unwrap();
        assert_eq!(env.pending(&busy).await.len(), 1, "kept while busy");
        let _ = env.wakes(busy.session.id);
        env.go_idle_and_tick(&busy).await;
        let wakes = env.wakes(busy.session.id);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(
            wakes[0].1.contains("not reassigned to you"),
            "{}",
            wakes[0].1
        );
        assert!(env.pending(&busy).await.is_empty());
        let t = env.store.get_task(held.id).await.unwrap().unwrap();
        assert_eq!(t.owner_session_id, Some(holder.session.id));
        // Nudge counts are autonomy's own: a forced wake neither adds nor resets one.
        assert_eq!(env.history(held.id, TaskEventKind::AutonomyNudged).await, 0);
        assert_eq!(env.history(task.id, TaskEventKind::AutonomyNudged).await, 0);
    }
);

store_matrix!(
    two_concurrent_forced_wakes_of_one_session_send_one,
    |store: Arc<dyn Store>| async move {
        use axle::service::wake::force::{ForceTarget, ForceWakeError};
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "only once", false).await;
        env.claim(&owner, task.id).await;
        env.idle(&owner).await;
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        let (first, second) = tokio::join!(
            env.wake.force_wake(&t, ForceTarget::Default, Some("one")),
            env.wake.force_wake(&t, ForceTarget::Default, Some("two")),
        );
        let refused = [&first, &second]
            .iter()
            .filter(|r| matches!(r, Err(ForceWakeError::TooRecent)))
            .count();
        assert_eq!(refused, 1, "{first:?} {second:?}");
        assert!(first.is_ok() || second.is_ok());
        let sent = forced(&env, owner.session.id, task.id, WakeOutcome::Sent).await
            + forced(&env, owner.session.id, task.id, WakeOutcome::Deferred).await;
        assert_eq!(sent, 1);
        assert_eq!(env.history(task.id, TaskEventKind::WakeForced).await, 1);
    }
);

store_matrix!(
    a_forced_wake_held_by_a_pause_leaves_no_pending_row,
    |store: Arc<dyn Store>| async move {
        use axle::service::wake::decide::{Origin, Target, WakeIntent};
        use axle::service::wake::{RouteOpts, SubmitOutcome};
        let env = Env::new(store);
        let owner = env.session_of(PA, "a").await;
        let task = env.task(PA, "paused meanwhile", false).await;
        env.claim(&owner, task.id).await;
        env.busy(&owner).await;
        env.store
            .put_server_settings(
                &axle::domain::ServerSettings {
                    wake_paused: true,
                    headless_paused: false,
                },
                env.now(),
            )
            .await
            .unwrap();
        // What a forced wake submits when wake-ups were paused after its own check.
        let t = env.store.get_task(task.id).await.unwrap().unwrap();
        let outcome = env
            .wake
            .submit_intent(
                WakeIntent {
                    target: Target::Session(owner.session.id),
                    task: Some(task.id),
                    trigger: WakeTrigger::ForceWake,
                    priority: Some(t.priority),
                    origin: Origin::Human,
                    expires_at: None,
                    stable_id: None,
                    text: None,
                    idle_before: None,
                },
                Some(&t),
                None,
                None,
                &RouteOpts::default(),
            )
            .await
            .unwrap();
        assert_eq!(outcome, SubmitOutcome::Held("wake-ups paused"));
        assert!(env.pending(&owner).await.is_empty());
        assert_eq!(
            forced(&env, owner.session.id, task.id, WakeOutcome::Deferred).await,
            0
        );
        assert_eq!(env.history(task.id, TaskEventKind::WakeDeferred).await, 0);
    }
);
