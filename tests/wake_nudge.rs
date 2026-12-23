//! `WakeService::nudge_owner`: autonomy's resume wake of a task's owner. It goes only to a
//! session idle long enough, within every wake gate, and when it cannot go it leaves no
//! trace (no deferred wake, no wake-log row): the autonomy pass simply tries again later.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    ServerSettings, SessionId, Task, TaskId, TurnState, WakeChannel, WakeKind, WakeOutcome,
    WakeTrigger,
};
use axle::events::{Event, EventBus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::service::wake::{NudgeOutcome, WakeService};
use axle::settings::SettingScope;
use axle::store::{AttemptQuery, DelegationDispatch, Store};
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast;

const T0: OffsetDateTime = datetime!(2026-12-01 9:00 UTC);
const PA: &str = "github.com/acme/a";
const TEXT: &str = "[axl wake] Axle started this turn because autonomy is on (test text).";

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap()
}

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    wake: Arc<WakeService>,
    tasks: Arc<TaskService>,
    events: broadcast::Receiver<Event>,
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
                .with_events(bus)
                .with_wake(wake.clone()),
        );
        Self {
            store,
            clock,
            wake,
            tasks,
            events,
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session(&self) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PA.into()),
                host: "mbp".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
                folder: None,
            },
        )
        .await
        .unwrap()
    }

    /// Makes `s` wakeable and heartbeating now, idle since `minutes` ago.
    async fn idle_for(&self, s: &Resolved, minutes: i64) {
        self.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                self.now() - Duration::minutes(minutes),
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

    /// A task `s` holds. New-task wakes are off: creating it would otherwise announce it to
    /// the project's sessions (`work.wake_on_new_task`) and log rows these tests do not
    /// expect; the nudge is what they test.
    async fn held(&self, s: &Resolved) -> Task {
        let project_id = s.agent.project_id.unwrap();
        axle::service::settings::set(
            &*self.store,
            self.now(),
            SettingScope::Project(project_id),
            "work.autonomy",
            &json!("resume"),
        )
        .await
        .unwrap();
        axle::service::settings::set(
            &*self.store,
            self.now(),
            SettingScope::Project(project_id),
            "work.wake_on_new_task",
            &json!(false),
        )
        .await
        .unwrap();
        let task = self
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id,
                    title: "half done".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            self.tasks.claim(s, task.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        self.store.get_task(task.id).await.unwrap().unwrap()
    }

    async fn nudge(&self, task: &Task, idle_minutes: i64) -> NudgeOutcome {
        self.wake
            .nudge_owner(
                task,
                WakeTrigger::AutonomyResume,
                self.now() - Duration::minutes(idle_minutes),
                TEXT.into(),
            )
            .await
            .unwrap()
    }

    /// Every wake-log row, of any outcome.
    async fn rows(&self, task: TaskId) -> u32 {
        let mut n = 0;
        for outcome in [
            WakeOutcome::Sent,
            WakeOutcome::Skipped,
            WakeOutcome::Deferred,
            WakeOutcome::Held,
        ] {
            n += self
                .store
                .count_wake_attempts(&AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome,
                    session: None,
                    task: Some(task),
                    from_agent: None,
                    triggers: None,
                    since: T0 - Duration::days(1),
                    per_prompt: false,
                })
                .await
                .unwrap();
        }
        n
    }

    async fn skipped_reason(&self, task: TaskId) -> Option<String> {
        self.store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Skipped,
                    session: None,
                    task: Some(task),
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::AutonomyResume]),
                    since: T0 - Duration::days(1),
                    per_prompt: false,
                },
                1,
            )
            .await
            .unwrap()
            .into_iter()
            .next()
            .and_then(|attempt| attempt.detail)
    }

    /// No pending wake and no wake-log row: nothing was left behind.
    async fn no_trace(&self, s: &Resolved, task: &Task) {
        assert_eq!(self.rows(task.id).await, 0, "no wake-log row");
        assert!(
            self.store
                .pending_wakes(Some(s.session.id))
                .await
                .unwrap()
                .is_empty(),
            "no deferred wake"
        );
    }

    /// The `WakeRequested` prompts published for `session`: `(task, text, steer_ok)`.
    fn wakes(&mut self, session: SessionId) -> Vec<(Option<TaskId>, String, bool)> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            if let Event::WakeRequested {
                session: s,
                task,
                text,
                steer_ok,
                ..
            }
            | Event::AutonomyWakeRequested {
                session: s,
                task,
                text,
                steer_ok,
                ..
            } = e
                && s == session
            {
                out.push((task, text, steer_ok));
            }
        }
        out
    }
}

store_matrix!(nudge_sends_when_idle_long_enough, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let s = env.session().await;
    let task = env.held(&s).await;
    env.idle_for(&s, 20).await;
    env.wakes(s.session.id);
    assert_eq!(env.nudge(&task, 15).await, NudgeOutcome::Sent(s.session.id));
    // One `sent` row with the autonomy trigger and the task, and the text as given.
    let sent = env
        .store
        .wake_attempts(
            &AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: Some(s.session.id),
                task: Some(task.id),
                from_agent: None,
                triggers: None,
                since: T0 - Duration::days(1),
                per_prompt: false,
            },
            10,
        )
        .await
        .unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].trigger, WakeTrigger::AutonomyResume);
    assert_eq!(
        env.wakes(s.session.id),
        vec![(Some(task.id), TEXT.to_string(), false)]
    );
    // The session is reserved for the turn: a second nudge right away is held.
    assert!(matches!(env.nudge(&task, 15).await, NudgeOutcome::Held(_)));
});

store_matrix!(
    nudge_waits_for_the_idle_minutes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session().await;
        let task = env.held(&s).await;
        env.idle_for(&s, 10).await;
        assert_eq!(
            env.nudge(&task, 15).await,
            NudgeOutcome::Held("not idle long enough")
        );
        env.no_trace(&s, &task).await;
    }
);

store_matrix!(nudge_holds_without_trace_when_busy, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let s = env.session().await;
    let task = env.held(&s).await;
    env.idle_for(&s, 20).await;
    env.wake
        .on_turn(s.session.id, TurnState::Busy)
        .await
        .unwrap();
    assert_eq!(env.nudge(&task, 15).await, NudgeOutcome::Held("busy"));
    env.no_trace(&s, &task).await;
    // A session that cannot be woken at all: no channel.
    let quiet = env.session().await;
    let other = env.held(&quiet).await;
    env.store
        .report_turn(
            quiet.session.id,
            Some(TurnState::Idle),
            None,
            env.now() - Duration::minutes(30),
        )
        .await
        .unwrap();
    env.beat(&quiet).await;
    assert_eq!(
        env.nudge(&other, 15).await,
        NudgeOutcome::Held("session has no wake channel")
    );
    env.no_trace(&quiet, &other).await;
});

store_matrix!(
    nudge_respects_caps_and_task_gap,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session().await;
        let task = env.held(&s).await;
        env.idle_for(&s, 20).await;
        assert_eq!(env.nudge(&task, 15).await, NudgeOutcome::Sent(s.session.id));
        // Three minutes on, the reservation has lapsed but the task gap (5 minutes) holds.
        env.clock.advance(Duration::minutes(3));
        env.beat(&s).await;
        assert_eq!(
            env.nudge(&task, 1).await,
            NudgeOutcome::Held("task gap: 1 wake per task per 5 minutes")
        );
        assert_eq!(env.rows(task.id).await, 1, "the hold wrote nothing");
        env.clock.advance(Duration::minutes(3));
        env.beat(&s).await;
        assert_eq!(env.nudge(&task, 1).await, NudgeOutcome::Sent(s.session.id));
    }
);

store_matrix!(nudge_rechecks_open_delegations_before_send, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let s = env.session().await;
    let task = env.held(&s).await;
    env.idle_for(&s, 20).await;
    env.store
        .record_delegation(&DelegationDispatch {
            session: s.session.id,
            agent: s.agent.id,
            project: s.agent.project_id,
            call_id: Some("background-build"),
            description: "build the task while the parent checks results",
            brief: "run the build and report the result",
            model: None,
            subagent_type: Some("general-purpose"),
            isolation: None,
            task_hints: &[],
            launch: None,
            now: env.now(),
        })
        .await
        .unwrap();

    assert_eq!(
        env.nudge(&task, 15).await,
        NudgeOutcome::Held("subagent working")
    );
    assert_eq!(env.rows(task.id).await, 1, "the held decision is logged");
    assert!(
        env.store
            .pending_wakes(Some(s.session.id))
            .await
            .unwrap()
            .is_empty(),
        "a nudge hold is retried by the autonomy pass"
    );
    assert!(env.wakes(s.session.id).is_empty());
});

store_matrix!(
    nudge_holds_in_quiet_hours_with_human_mail_only,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session().await;
        let task = env.held(&s).await;
        env.idle_for(&s, 20).await;
        axle::service::settings::set(
            &*env.store,
            T0,
            SettingScope::User,
            "work.quiet_hours",
            &json!({"ranges": [{"start": "08:00", "end": "10:00"}], "human_mail_only": true}),
        )
        .await
        .unwrap();
        assert_eq!(
            env.nudge(&task, 15).await,
            NudgeOutcome::Held("quiet hours")
        );
        assert_eq!(
            env.skipped_reason(task.id).await.as_deref(),
            Some("quiet hours")
        );
        assert!(
            env.store
                .pending_wakes(Some(s.session.id))
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    nudge_holds_while_paused,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session().await;
        let task = env.held(&s).await;
        env.idle_for(&s, 20).await;
        env.store
            .put_server_settings(
                &ServerSettings {
                    wake_paused: true,
                    headless_paused: false,
                },
                T0,
            )
            .await
            .unwrap();
        assert_eq!(
            env.nudge(&task, 15).await,
            NudgeOutcome::Held("wake-ups paused")
        );
        assert_eq!(
            env.skipped_reason(task.id).await.as_deref(),
            Some("wake-ups paused")
        );
        assert!(
            env.store
                .pending_wakes(Some(s.session.id))
                .await
                .unwrap()
                .is_empty()
        );
    }
);
