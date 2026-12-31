//! Autonomy's resume: the Axle block after K nudges without progress
//! (`TaskService::block_for_autonomy`) and the resume pass (`AutonomyService::tick`).

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, SessionId, Task, TaskEventKind, TaskId, TaskStatus, TurnState, WaitingOn, WakeChannel,
};
use axle::domain::{
    Address, Billing, Importance, ServerSettings, WakeKind, WakeOutcome, WakeTrigger,
};
use axle::events::{Event, EventBus};
use axle::service::autonomy::{AutonomyService, TickReport};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{MessageService, NewMessage};
use axle::service::sizing::NewEstimate;
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::service::wake::WakeService;
use axle::settings::SettingScope;
use axle::store::{
    AccountKey, AttemptQuery, CapabilityProfile, LimitReport, LimitSource, LimitWindow, NewUsage,
    Priced, Pricer, Store, UsageBatch, UsageCounts,
};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast;

const T0: OffsetDateTime = datetime!(2026-12-01 9:00 UTC);
const PA: &str = "github.com/acme/a";

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap()
}

#[allow(dead_code)]
struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    wake: Arc<WakeService>,
    tasks: Arc<TaskService>,
    messages: Arc<MessageService>,
    autonomy: Arc<AutonomyService>,
    events: broadcast::Receiver<Event>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        Self::with_policy(store, None)
    }

    /// `new`, with the resume decision made by `policy` (the built-in one when `None`).
    fn with_policy(
        store: Arc<dyn Store>,
        policy: Option<Arc<dyn axle::embed::policy::LifecyclePolicy>>,
    ) -> Self {
        let lifecycle = Arc::new(axle::service::lifecycle::Lifecycle::builtin());
        if let Some(p) = policy {
            lifecycle.set_policy(p);
        }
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
        let autonomy = Arc::new(
            AutonomyService::new(store.clone(), clock.clone(), &cfg)
                .with_wake(wake.clone())
                .with_tasks(tasks.clone())
                .with_lifecycle(lifecycle),
        );
        Self {
            store,
            clock,
            wake,
            tasks,
            messages,
            autonomy,
            events,
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session(&self, project: &str) -> Resolved {
        self.session_on(project, "mbp").await
    }

    /// A session of the agent on `host` in `project`.
    async fn session_on(&self, project: &str, host: &str) -> Resolved {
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

    /// Makes `s` wakeable and heartbeating now, idle since `minutes` ago.
    #[allow(dead_code)]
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
        self.store
            .touch_heartbeat(s.session.id, self.now())
            .await
            .unwrap();
    }

    async fn create(&self, s: &Resolved, title: &str, requires_plan: bool) -> Task {
        self.tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: s.agent.project_id.unwrap(),
                    title: title.into(),
                    requires_plan: Some(requires_plan),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    /// A task `s` holds (`planning` when it needs a plan).
    async fn held(&self, s: &Resolved, requires_plan: bool) -> Task {
        let task = self.create(s, "half done", requires_plan).await;
        assert!(matches!(
            self.tasks.claim(s, task.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        self.get(task.id).await
    }

    async fn get(&self, id: TaskId) -> Task {
        self.store.get_task(id).await.unwrap().unwrap()
    }
}

// ---------------------------------------------------------------- the Axle block

const REASON: &str = "No progress after 3 autonomous nudges";
const UNBLOCK: &str = "Reply in the thread to send the agent on, or release the task. Axle \
                       will not nudge it again until something changes.";

store_matrix!(autonomy_block_sets_detail_and_payload, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let s = env.session(PA).await;
    let task = env.held(&s, false).await;
    let since = env.now();
    env.clock.advance(Duration::hours(2));
    let blocked = env
        .tasks
        .block_for_autonomy(task.id, s.session.id, task.version, 3, since)
        .await
        .unwrap()
        .expect("blocked");
    assert_eq!(blocked.status, TaskStatus::Blocked);
    let block = blocked.block.clone().unwrap();
    assert_eq!(block.reason, REASON);
    assert_eq!(block.waiting_on, Some(WaitingOn::Human));
    assert_eq!(block.unblock.as_deref(), Some(UNBLOCK));
    let events = env.store.task_events(task.id).await.unwrap();
    let ev = events
        .iter()
        .rev()
        .find(|e| e.kind == TaskEventKind::Blocked)
        .unwrap();
    assert_eq!(ev.actor, Actor::Human, "Axle's own event");
    let payload = ev.payload.clone().unwrap();
    assert_eq!(payload["by"], "autonomy");
    assert_eq!(payload["nudges"], 3);
    assert_eq!(payload["since"], since.format(&Rfc3339).unwrap());
    assert_eq!(ev.note.as_deref(), Some(REASON));
});

store_matrix!(
    autonomy_block_loses_to_progress,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session(PA).await;
        let task = env.held(&s, false).await;
        let since = env.now();
        // (Within the lease, so the agent's own actions below still go through.)
        env.clock.advance(Duration::minutes(5));
        // The pass read the task; then the agent declares paths before the block is written.
        env.tasks
            .declare_paths(&s, task.id, &["src/**".to_string()])
            .await
            .unwrap();
        assert_eq!(
            env.tasks
                .block_for_autonomy(task.id, s.session.id, task.version, 3, since)
                .await
                .unwrap(),
            None
        );
        assert_eq!(env.get(task.id).await.status, TaskStatus::Claimed);
        // A changed version (here, the agent edited the task) misses too.
        env.tasks
            .edit(&s, task.id, Some("renamed".into()), None)
            .await
            .unwrap();
        // (The edit is the owner's own progress too; a re-arm after it isolates the version.)
        let now_since = env.now() + Duration::seconds(1);
        assert_eq!(
            env.tasks
                .block_for_autonomy(task.id, s.session.id, task.version, 3, now_since)
                .await
                .unwrap(),
            None
        );
        // Another session's lease: the owner guard misses.
        let fresh = env.get(task.id).await;
        let other = env.session(PA).await;
        assert_eq!(
            env.tasks
                .block_for_autonomy(task.id, other.session.id, fresh.version, 3, env.now())
                .await
                .unwrap(),
            None
        );
    }
);

store_matrix!(
    autonomy_block_only_from_claimed,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session(PA).await;
        let task = env.held(&s, true).await;
        assert_eq!(task.status, TaskStatus::Planning);
        let since = env.now();
        env.clock.advance(Duration::hours(2));
        assert_eq!(
            env.tasks
                .block_for_autonomy(task.id, s.session.id, task.version, 3, since)
                .await
                .unwrap(),
            None
        );
        assert_eq!(env.get(task.id).await.status, TaskStatus::Planning);
    }
);

// ---------------------------------------------------------------- the resume pass

struct NoPrice;

impl Pricer for NoPrice {
    fn price(&self, _: &str, _: Option<&str>, _: &UsageCounts) -> Option<Priced> {
        None
    }
}

impl Env {
    async fn set(&self, scope: SettingScope, key: &str, value: Value) {
        axle::service::settings::set(&*self.store, self.now(), scope, key, &value)
            .await
            .unwrap();
    }

    /// Autonomy `mode` for `s`'s project.
    async fn mode(&self, s: &Resolved, mode: &str) {
        self.set(
            SettingScope::Project(s.agent.project_id.unwrap()),
            "work.autonomy",
            json!(mode),
        )
        .await;
    }

    /// `s` runs on a subscription (its newest usage record says so).
    async fn subscription(&self, s: &Resolved) {
        self.usage(s, Billing::Subscription).await;
    }

    async fn usage(&self, s: &Resolved, billing: Billing) {
        let records = [NewUsage {
            key: format!("u-{}-{}", s.session.id, self.now().unix_timestamp()),
            model: "m".into(),
            counts: UsageCounts {
                input: 1,
                ..UsageCounts::default()
            },
            speed: None,
            billing,
            occurred_at: self.now(),
            task: None,
        }];
        self.store
            .insert_usage(
                &UsageBatch {
                    session: s.session.id,
                    agent: &s.agent,
                    token: s.session.token_id,
                    parser: "test/1",
                    harness_session_id: None,
                    records: &records,
                    now: self.now(),
                },
                &NoPrice,
            )
            .await
            .unwrap();
    }

    /// A fresh limit reading of `s`'s account: both windows at `used`%.
    async fn reading(&self, s: &Resolved, used: f64) {
        let now = self.now();
        self.store
            .record_account_limits(&LimitReport {
                account_name: None,
                key: AccountKey {
                    host: s.agent.host.clone(),
                    harness: s.agent.harness.clone(),
                    account_ref: "default".into(),
                },
                source: LimitSource::ClaudeStatusline,
                plan: None,
                session: s.session.id,
                observed_at: now,
                received_at: now,
                windows: [300, 10080]
                    .into_iter()
                    .map(|minutes| LimitWindow {
                        minutes,
                        used_percent: used,
                        resets_at: Some(now + Duration::hours(4)),
                    })
                    .collect(),
            })
            .await
            .unwrap();
    }

    /// What a live, idle harness does every pass: heartbeats (renewing its leases, as the
    /// bridge's heartbeat does) and its statusline reader keeps the reading fresh.
    async fn alive(&self, s: &Resolved) {
        self.store
            .touch_heartbeat(s.session.id, self.now())
            .await
            .unwrap();
        // (Long enough that the test's jumps never let a lease lapse between passes.)
        self.store
            .extend_session_leases(s.session.id, self.now(), Duration::hours(4))
            .await
            .unwrap();
        self.reading(s, 10.0).await;
    }

    /// The agent's turn after a wake: busy now, idle a minute later.
    async fn turn(&self, s: &Resolved) {
        self.store
            .report_turn(
                s.session.id,
                Some(TurnState::Busy),
                Some(WakeChannel::ClaudeSocket),
                self.now(),
            )
            .await
            .unwrap();
        self.clock.advance(Duration::minutes(1));
        self.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                self.now(),
            )
            .await
            .unwrap();
    }

    /// Advances the clock to `minutes` after T0.
    async fn to_minute(&self, minutes: i64) {
        let target = T0 + Duration::minutes(minutes);
        if target > self.now() {
            self.clock.advance(target - self.now());
        }
    }

    /// Advances to `minutes` after T0, keeps `s` alive, and runs one pass.
    async fn at(&self, minutes: i64, s: &Resolved) -> TickReport {
        let target = T0 + Duration::minutes(minutes);
        if target > self.now() {
            self.clock.advance(target - self.now());
        }
        self.alive(s).await;
        self.autonomy.tick().await.unwrap()
    }

    /// A subscription session holding a task, idle since 16 minutes before T0, autonomy on.
    async fn holding(&self, mode: &str) -> (Resolved, Task) {
        let s = self.session(PA).await;
        self.subscription(&s).await;
        let task = self.held(&s, false).await;
        self.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                self.now() - Duration::minutes(16),
            )
            .await
            .unwrap();
        self.mode(&s, mode).await;
        (s, task)
    }

    /// The resume wakes sent for `task`.
    async fn nudges(&self, task: TaskId) -> u32 {
        self.store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: None,
                task: Some(task),
                from_agent: None,
                triggers: Some(vec![WakeTrigger::AutonomyResume]),
                since: T0 - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
    }

    /// Every wake-log row for `task`, of any outcome.
    async fn rows(&self, task: TaskId) -> u32 {
        let mut n = 0;
        for outcome in [
            WakeOutcome::Sent,
            WakeOutcome::Skipped,
            WakeOutcome::Deferred,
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

    /// `(nudge, of)` of the newest `autonomy_nudged` history event of `task`.
    async fn last_nudge(&self, task: TaskId) -> (u64, u64) {
        let events = self.store.task_events(task).await.unwrap();
        let e = events
            .iter()
            .rev()
            .find(|e| e.kind == TaskEventKind::AutonomyNudged)
            .expect("a nudge");
        let p = e.payload.clone().unwrap();
        (p["nudge"].as_u64().unwrap(), p["of"].as_u64().unwrap())
    }

    /// The prompts published for `session`.
    fn prompts(&mut self, session: SessionId) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            if let Event::AutonomyWakeRequested {
                session: s, text, ..
            } = e
                && s == session
            {
                out.push(text);
            }
        }
        out
    }

    async fn human_post(&self, task: TaskId) {
        self.messages
            .send(
                &Actor::Human,
                NewMessage {
                    to: Address::Task(task),
                    subject: None,
                    body: "go on".into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }

    async fn agent_post(&self, s: &Resolved, task: TaskId) {
        self.messages
            .send(
                &Actor::Agent(s.agent.id, s.session.id),
                NewMessage {
                    to: Address::Task(task),
                    subject: None,
                    body: "still working on it".into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }
}

store_matrix!(
    resume_after_idle_minutes,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        env.prompts(s.session.id);
        let report = env.at(0, &s).await;
        assert_eq!(report.nudged, 1);
        assert_eq!(env.nudges(task.id).await, 1);
        let prompts = env.prompts(s.session.id);
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].starts_with(&format!(
                "[axl wake] Axle started this turn because autonomy is on for {PA} and you have \
             been idle for 15 minutes holding an unfinished task (nudge 1 of 3)."
            )),
            "{}",
            prompts[0]
        );
    }
);

store_matrix!(
    turning_autonomy_off_cancels_the_reserved_wake_id,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let (s, _task) = env.holding("resume").await;
        assert_eq!(env.at(0, &s).await.nudged, 1);
        let wake_id = loop {
            match env.events.recv().await.unwrap() {
                Event::AutonomyWakeRequested {
                    session,
                    trigger: WakeTrigger::AutonomyResume,
                    id: Some(id),
                    ..
                } if session == s.session.id => break id,
                _ => {}
            }
        };
        assert!(
            env.wake
                .validate_autonomy_wake(s.session.id, &wake_id)
                .await
                .unwrap()
        );

        assert_eq!(
            env.autonomy
                .turn_off(s.agent.project_id.expect("project"))
                .await
                .unwrap(),
            1
        );
        assert!(
            !env.wake
                .validate_autonomy_wake(s.session.id, &wake_id)
                .await
                .unwrap()
        );
        loop {
            match env.events.recv().await.unwrap() {
                Event::WakeCancelled { session, id } if session == s.session.id => {
                    assert_eq!(id, wake_id);
                    break;
                }
                _ => {}
            }
        }
    }
);

store_matrix!(
    no_nudge_before_idle_minutes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        // Idle only 10 minutes.
        env.store
            .report_turn(
                s.session.id,
                Some(TurnState::Busy),
                Some(WakeChannel::ClaudeSocket),
                env.now() - Duration::minutes(11),
            )
            .await
            .unwrap();
        env.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                env.now() - Duration::minutes(10),
            )
            .await
            .unwrap();
        assert_eq!(env.at(0, &s).await.nudged, 0);
        assert_eq!(env.rows(task.id).await, 0, "holding writes nothing");
        assert_eq!(env.at(5, &s).await.nudged, 1);
    }
);

store_matrix!(nudge_timeline_backs_off_never_gives_up, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let (s, task) = env.holding("resume").await;
    env.prompts(s.session.id);
    // An agent that never answers. Nudge 1 at once (idle 16 minutes).
    assert_eq!(env.at(0, &s).await.nudged, 1);
    // Then 5 minutes (the 5-minute task gap holds the exact minute), 15, 30.
    assert_eq!(env.at(4, &s).await.nudged, 0);
    assert_eq!(env.at(6, &s).await.nudged, 1);
    assert!(env.autonomy.stopped_planning().await.unwrap().is_empty());
    assert_eq!(env.at(20, &s).await.nudged, 0);
    assert_eq!(env.at(21, &s).await.nudged, 1);
    // K = 3 unanswered: flagged to the human as No progress, and never blocked.
    let flagged = env.autonomy.stopped_planning().await.unwrap();
    assert_eq!(flagged.len(), 1);
    assert_eq!((flagged[0].task.id, flagged[0].nudge), (task.id, 3));
    // Past K: 30 minutes, then hourly, for as long as it is held.
    let fourth = env.at(50, &s).await;
    assert_eq!((fourth.nudged, fourth.blocked), (0, 0));
    assert_eq!(env.at(51, &s).await.nudged, 1);
    assert_eq!(env.at(110, &s).await.nudged, 0);
    assert_eq!(env.at(111, &s).await.nudged, 1);
    assert_eq!(env.at(170, &s).await.nudged, 0);
    assert_eq!(env.at(171, &s).await.nudged, 1);
    assert_eq!(env.nudges(task.id).await, 6);
    assert_eq!(env.prompts(s.session.id).len(), 6);
    assert_eq!(env.get(task.id).await.status, TaskStatus::Claimed);
});

/// Stops after the first unanswered nudge instead of `work.autonomy_max_nudges`.
struct OneNudge;

impl axle::embed::policy::LifecyclePolicy for OneNudge {
    fn resume(
        &self,
        ctx: &axle::embed::policy::PolicyCtx,
        input: &axle::embed::policy::ResumeInput,
    ) -> axle::embed::policy::ResumeAction {
        use axle::embed::policy::{BuiltinPolicy, ResumeAction};
        match BuiltinPolicy.resume(ctx, input) {
            ResumeAction::Nudge(n) if n > 1 => ResumeAction::Stop,
            other => other,
        }
    }
}

store_matrix!(a_lifecycle_policy_changes_the_nudge_count, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::with_policy(store, Some(Arc::new(OneNudge)));
    let (s, task) = env.holding("resume").await;
    env.prompts(s.session.id);
    assert_eq!(env.at(0, &s).await.nudged, 1);
    env.turn(&s).await;
    // Where the built-in sends nudge 2 (minute 16), this policy stops instead.
    assert_eq!(env.at(15, &s).await.nudged, 0);
    let stop = env.at(16, &s).await;
    assert_eq!((stop.nudged, stop.blocked), (0, 1));
    assert_eq!(env.nudges(task.id).await, 1);
    assert_eq!(env.get(task.id).await.status, TaskStatus::Blocked);
});

store_matrix!(
    progress_resets_the_count,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        env.at(0, &s).await;
        env.turn(&s).await;
        env.at(16, &s).await;
        assert_eq!(env.nudges(task.id).await, 2);
        // A minute into its turn, the agent declares its paths: progress.
        env.clock.advance(Duration::minutes(1));
        env.tasks
            .declare_paths(&s, task.id, &["src/**".to_string()])
            .await
            .unwrap();
        env.turn(&s).await; // idle from 18
        // The count starts over: the next nudge is 1 of 3, after 15 idle minutes (not gap(2)).
        let mut env = env;
        env.prompts(s.session.id);
        assert_eq!(env.at(33, &s).await.nudged, 1);
        assert_eq!(env.last_nudge(task.id).await, (1, 3));
    }
);

store_matrix!(
    posts_do_not_reset_the_count,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        env.at(0, &s).await;
        env.agent_post(&s, task.id).await;
        env.turn(&s).await;
        env.prompts(s.session.id);
        assert_eq!(env.at(16, &s).await.nudged, 1);
        assert_eq!(env.last_nudge(task.id).await, (2, 3));
    }
);

store_matrix!(human_post_rearms, |store: Arc<dyn Store>| async move {
    let mut env = Env::new(store);
    let (s, task) = env.holding("resume").await;
    env.at(0, &s).await;
    env.turn(&s).await;
    env.at(16, &s).await;
    env.turn(&s).await;
    env.clock.advance(Duration::minutes(2));
    env.human_post(task.id).await;
    // The human's post wakes the agent on its own (human_post); after its turn the count
    // starts again at 1.
    env.turn(&s).await;
    env.prompts(s.session.id);
    assert_eq!(env.at(40, &s).await.nudged, 1);
    assert_eq!(env.last_nudge(task.id).await, (1, 3));
});

store_matrix!(
    planning_keeps_being_nudged,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session(PA).await;
        env.subscription(&s).await;
        let task = env.held(&s, true).await;
        env.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                env.now() - Duration::minutes(16),
            )
            .await
            .unwrap();
        env.mode(&s, "resume").await;
        env.at(0, &s).await;
        env.turn(&s).await;
        env.at(16, &s).await;
        env.turn(&s).await;
        env.at(46, &s).await;
        env.turn(&s).await;
        // K = 3 went unanswered: flagged, not blocked, and nudge 4 still goes.
        let fourth = env.at(106, &s).await;
        assert_eq!((fourth.nudged, fourth.blocked), (1, 0));
        assert_eq!(env.nudges(task.id).await, 4);
        assert_eq!(env.get(task.id).await.status, TaskStatus::Planning);
        let flagged = env.autonomy.stopped_planning().await.unwrap();
        assert_eq!(flagged.len(), 1);
        assert_eq!(flagged[0].task.id, task.id);
    }
);

store_matrix!(exits_stop_resume, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let (s, task) = env.holding("resume").await;
    env.tasks
        .block(&s, task.id, "waiting on CI access")
        .await
        .unwrap();
    assert_eq!(env.at(0, &s).await.nudged, 0);
    assert_eq!(env.nudges(task.id).await, 0);
});

store_matrix!(every_gate_holds, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let (s, task) = env.holding("resume").await;
    let held = |r: TickReport| r.nudged == 0;
    // Off.
    env.mode(&s, "off").await;
    assert!(held(env.at(0, &s).await));
    env.mode(&s, "resume").await;
    // Paused.
    env.store
        .put_server_settings(
            &ServerSettings {
                wake_paused: true,
                headless_paused: false,
            },
            env.now(),
        )
        .await
        .unwrap();
    assert!(held(env.at(1, &s).await));
    env.store
        .put_server_settings(&ServerSettings::default(), env.now())
        .await
        .unwrap();
    // Quiet hours, even with the human's mail let through.
    env.set(
        SettingScope::User,
        "work.quiet_hours",
        json!({"ranges": [{"start": "08:00", "end": "10:00"}], "human_mail_only": true}),
    )
    .await;
    assert!(held(env.at(2, &s).await));
    env.set(
        SettingScope::User,
        "work.quiet_hours",
        json!({"ranges": [], "human_mail_only": false}),
    )
    .await;
    // At the subscription limit (80.0 holds).
    env.clock.advance(Duration::minutes(1));
    env.store
        .touch_heartbeat(s.session.id, env.now())
        .await
        .unwrap();
    env.reading(&s, 80.0).await;
    assert!(held(env.autonomy.tick().await.unwrap()));
    // A reading that is stale holds too.
    env.clock.advance(Duration::minutes(16));
    env.store
        .touch_heartbeat(s.session.id, env.now())
        .await
        .unwrap();
    env.store
        .extend_session_leases(s.session.id, env.now(), Duration::minutes(15))
        .await
        .unwrap();
    assert!(held(env.autonomy.tick().await.unwrap()));
    assert_eq!(env.rows(task.id).await, 0, "holding writes no wake-log row");
    // 79.9 passes.
    env.reading(&s, 79.9).await;
    assert_eq!(env.autonomy.tick().await.unwrap().nudged, 1);
});

store_matrix!(unknown_billing_and_host_busy_hold, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    // No usage record: billing unknown. With a usable reading it is gated like a
    // subscription; without one it is never a target.
    let s = env.session(PA).await;
    let task = env.held(&s, false).await;
    env.store
        .report_turn(
            s.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            env.now() - Duration::minutes(16),
        )
        .await
        .unwrap();
    env.mode(&s, "resume").await;
    env.store
        .touch_heartbeat(s.session.id, env.now())
        .await
        .unwrap();
    assert_eq!(env.autonomy.tick().await.unwrap().nudged, 0);
    // Three sessions busy on its machine.
    let mut busy = Vec::new();
    for _ in 0..3 {
        let b = env.session("github.com/acme/b").await;
        env.store
            .report_turn(
                b.session.id,
                Some(TurnState::Busy),
                Some(WakeChannel::ClaudeSocket),
                env.now(),
            )
            .await
            .unwrap();
        busy.push(b);
    }
    env.subscription(&s).await;
    env.reading(&s, 10.0).await;
    assert_eq!(env.autonomy.tick().await.unwrap().nudged, 0);
    assert_eq!(env.nudges(task.id).await, 0);
});

store_matrix!(
    kill_switch_stops_next_pass,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        env.at(0, &s).await;
        env.turn(&s).await;
        env.mode(&s, "off").await;
        assert_eq!(env.at(16, &s).await.nudged, 0);
        assert_eq!(env.nudges(task.id).await, 1);
    }
);

store_matrix!(
    restart_rederives_state,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        env.at(0, &s).await;
        env.turn(&s).await;
        env.at(16, &s).await;
        env.turn(&s).await;
        // A new service over the same store (a server restart) carries on at nudge 3.
        env.autonomy = Arc::new(
            AutonomyService::new(env.store.clone(), env.clock.clone(), &config())
                .with_wake(env.wake.clone())
                .with_tasks(env.tasks.clone()),
        );
        env.prompts(s.session.id);
        assert_eq!(env.at(46, &s).await.nudged, 1);
        assert_eq!(env.last_nudge(task.id).await, (3, 3));
        assert_eq!(env.nudges(task.id).await, 3);
    }
);

store_matrix!(
    history_records_the_nudge,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        env.at(0, &s).await;
        let events = env.store.task_events(task.id).await.unwrap();
        let nudged: Vec<_> = events
            .iter()
            .filter(|e| e.kind == TaskEventKind::AutonomyNudged)
            .collect();
        assert_eq!(nudged.len(), 1);
        assert_eq!(nudged[0].actor, Actor::Human, "Axle's own note");
        assert_eq!(
            nudged[0].note.as_deref(),
            Some(
                "Autonomy nudge 1 of 3: Axle started this turn because the agent was idle 15 minutes holding this task"
            )
        );
        let payload = nudged[0].payload.clone().unwrap();
        assert_eq!(payload["nudge"], 1);
        assert_eq!(payload["of"], 3);
        assert_eq!(payload["session_id"], json!(s.session.id));
        // The note is not progress: the count goes on.
        let marks = env.store.autonomy_marks(task.id, s.agent.id).await.unwrap();
        assert!(marks.progress_at.is_none_or(|p| p <= nudged[0].at));
    }
);

store_matrix!(a_parent_with_live_children_is_not_nudged, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let (s, parent) = env.holding("resume").await;
    let child = env
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: s.agent.project_id.unwrap(),
                parent_id: Some(parent.id),
                title: "sub".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(child.parent_id, Some(parent.id));
    // Worked on by another agent's (offline) session: one of the holder's own agent would
    // be adopted by it.
    let other = env.session_on(PA, "mini").await;
    assert!(matches!(
        env.tasks.claim(&other, child.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    // Its progress is the child's: the idle holder is neither nudged nor stopped.
    for minute in [0, 16, 46, 106, 300] {
        env.at(minute, &s).await;
    }
    assert_eq!(env.nudges(parent.id).await, 0);
    let p = env.get(parent.id).await;
    assert_eq!(p.status, TaskStatus::Claimed);
    // A stop decided before the child was taken on loses to it in the write.
    assert_eq!(
        env.tasks
            .block_for_autonomy(parent.id, s.session.id, p.version, 3, T0)
            .await
            .unwrap(),
        None
    );
    // An open child does not count: the holder is nudged to start it.
    env.tasks.force_release(child.id).await.unwrap();
    assert_eq!(env.at(301, &s).await.nudged, 1);
    assert_eq!(env.nudges(parent.id).await, 1);
});

// ---------------------------------------------------------------- review round 1 (#103)

store_matrix!(shared_task_follows_its_home_project, |store: Arc<
    dyn Store,
>| async move {
    // A task of project A (autonomy off) spans project B (autonomy on) and is held by a B
    // session: B's pass must not nudge it.
    let env = Env::new(store);
    let a = env.session(PA).await;
    let b = env.session("github.com/acme/b").await;
    env.subscription(&b).await;
    let task = env.create(&a, "A's work", false).await;
    env.tasks
        .add_projects(Caller::Human, task.id, &[b.agent.project_id.unwrap()])
        .await
        .unwrap();
    assert!(matches!(
        env.tasks.claim(&b, task.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.store
        .report_turn(
            b.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            env.now() - Duration::minutes(16),
        )
        .await
        .unwrap();
    env.mode(&b, "resume").await;
    assert_eq!(env.at(0, &b).await.nudged, 0);
    assert_eq!(env.nudges(task.id).await, 0);
    // A's own opt-in does it.
    env.mode(&a, "resume").await;
    assert_eq!(env.at(1, &b).await.nudged, 1);
});

store_matrix!(
    autonomy_block_guard_reads_marks_in_the_transaction,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let s = env.session(PA).await;
        let task = env.held(&s, false).await;
        let since = env.now();
        env.clock.advance(Duration::minutes(5));
        // A human post lands after the pass read the task: the block misses.
        env.human_post(task.id).await;
        assert_eq!(
            env.tasks
                .block_for_autonomy(task.id, s.session.id, task.version, 3, since)
                .await
                .unwrap(),
            None
        );
        // The store write itself carries the guard: called with a stale `since` it refuses
        // whatever the service read.
        let t = env.get(task.id).await;
        let req_since = since;
        assert!(
            env.store
                .block_for_autonomy(
                    &axle::store::AutonomyBlock {
                        task: t.id,
                        owner: s.session.id,
                        owner_agent: s.agent.id,
                        version: t.version,
                        since: req_since,
                    },
                    &probe_request(&t, s.session.id, env.now()),
                )
                .await
                .unwrap()
                .is_none()
        );
        // With `since` after the post, it applies.
        assert!(
            env.store
                .block_for_autonomy(
                    &axle::store::AutonomyBlock {
                        task: t.id,
                        owner: s.session.id,
                        owner_agent: s.agent.id,
                        version: t.version,
                        since: env.now(),
                    },
                    &probe_request(&t, s.session.id, env.now()),
                )
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(env.get(task.id).await.status, TaskStatus::Blocked);
    }
);

/// A plain `claimed → blocked` request for the store-level guard test.
fn probe_request(
    t: &Task,
    owner: SessionId,
    now: OffsetDateTime,
) -> axle::store::TransitionRequest {
    axle::store::TransitionRequest {
        end_live_run: false,
        task: t.id,
        from: vec![TaskStatus::Claimed],
        to: Some(TaskStatus::Blocked),
        owner: Some(owner),
        lease: axle::store::LeaseUpdate::Clear,
        clear_owner: false,
        now,
        token: None,
        event: axle::domain::TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: t.id,
            at: now,
            actor: Actor::Human,
            kind: TaskEventKind::Blocked,
            note: Some("probe".into()),
            payload: None,
        },
        plan_from: None,
        plan_to: None,
        message: None,
        latest_plan: None,
        archive_plans: false,
        block: Some(axle::store::BlockWrite {
            ask: None,
            options: None,
            question_revision: None,
            question_since: None,
            reason: Some("probe".into()),
            waiting_on: Some(WaitingOn::Human),
            unblock: None,
            record_previous: false,
            until: None,
        }),
        unblock: None,
        lease_epoch: None,
        version: Some(t.version),
        sanctioned: None,
        plan_only: None,
    }
}

store_matrix!(
    open_subagent_holds_the_stop,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        env.at(0, &s).await;
        env.turn(&s).await;
        env.at(16, &s).await;
        env.turn(&s).await;
        env.at(46, &s).await;
        env.turn(&s).await;
        // After the last nudge the agent started a background subagent, still working.
        env.store
            .record_delegation(&axle::store::DelegationDispatch {
                session: s.session.id,
                agent: s.agent.id,
                project: s.agent.project_id,
                call_id: Some("call-9"),
                description: "run the suite",
                brief: "…",
                model: None,
                subagent_type: Some("general-purpose"),
                isolation: None,
                task_hints: &[],
                launch: None,
                now: env.now(),
            })
            .await
            .unwrap();
        let stop = env.at(106, &s).await;
        assert_eq!(
            stop.blocked, 0,
            "a working subagent is not an unanswered nudge"
        );
        assert_eq!(env.get(task.id).await.status, TaskStatus::Claimed);
    }
);

store_matrix!(subagent_hold_survives_a_busy_host, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let (s, task) = env.holding("resume").await;
    env.at(0, &s).await;
    env.turn(&s).await;
    env.at(16, &s).await;
    env.turn(&s).await;
    env.at(46, &s).await;
    env.turn(&s).await;
    env.store
        .record_delegation(&axle::store::DelegationDispatch {
            session: s.session.id,
            agent: s.agent.id,
            project: s.agent.project_id,
            call_id: Some("call-10"),
            description: "run the suite",
            brief: "…",
            model: None,
            subagent_type: Some("general-purpose"),
            isolation: None,
            task_hints: &[],
            launch: None,
            now: env.now(),
        })
        .await
        .unwrap();
    // Its machine is also at the busy limit (3 other sessions mid-turn).
    env.clock.advance(T0 + Duration::minutes(106) - env.now());
    for _ in 0..3 {
        let b = env.session("github.com/acme/b").await;
        env.store
            .report_turn(
                b.session.id,
                Some(TurnState::Busy),
                Some(WakeChannel::ClaudeSocket),
                env.now(),
            )
            .await
            .unwrap();
    }
    let stop = env.at(106, &s).await;
    assert_eq!(stop.blocked, 0, "the running subagent still holds the stop");
    assert_eq!(env.get(task.id).await.status, TaskStatus::Claimed);
});

store_matrix!(
    pickup_fit_filters_incapable_and_keeps_unknown,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.set(SettingScope::User, "work.wake_on_new_task", json!(false))
            .await;
        let capable = env.session_on(PA, "host-capable").await;
        let incapable = env.session_on(PA, "host-incapable").await;
        let unknown = env.session_on(PA, "host-unknown").await;
        for s in [&capable, &incapable, &unknown] {
            env.subscription(s).await;
            env.idle_for(s, 20).await;
            env.alive(s).await;
        }
        let capable_profile = CapabilityProfile::from_stored(r#"{"rust":{"state":"capable"}}"#);
        let incapable_profile = CapabilityProfile::from_stored(r#"{"rust":{"state":"incapable"}}"#);
        env.store
            .set_agent_capabilities(capable.agent.id, &capable_profile)
            .await
            .unwrap();
        env.store
            .set_agent_capabilities(incapable.agent.id, &incapable_profile)
            .await
            .unwrap();
        let project = capable.agent.project_id.unwrap();
        let make = |title: &str, requirement: &str| NewTask {
            project_id: project,
            title: title.into(),
            estimate: NewEstimate {
                requirements: vec![requirement.into()],
                ..NewEstimate::default()
            },
            ..NewTask::default()
        };
        let unknown_task = env
            .tasks
            .create(Caller::Human, make("unknown fit", "go"))
            .await
            .unwrap();
        let known_task = env
            .tasks
            .create(Caller::Human, make("known fit", "rust"))
            .await
            .unwrap();
        env.to_minute(15).await;
        for s in [&capable, &incapable, &unknown] {
            env.alive(s).await;
        }
        env.mode(&capable, "pickup").await;
        let report = env.autonomy.tick().await.unwrap();
        assert_eq!(report.routed, 2);
        let attempts = |task| AttemptQuery {
            kind: WakeKind::Wake,
            outcome: WakeOutcome::Sent,
            session: None,
            task: Some(task),
            from_agent: None,
            triggers: Some(vec![WakeTrigger::AutonomyPickup]),
            since: T0 - Duration::days(1),
            per_prompt: false,
        };
        let known_rows = env
            .store
            .wake_attempts(&attempts(known_task.id), 20)
            .await
            .unwrap();
        let unknown_rows = env
            .store
            .wake_attempts(&attempts(unknown_task.id), 20)
            .await
            .unwrap();
        assert_eq!(known_rows.len(), 1);
        assert_ne!(known_rows[0].session_id, Some(incapable.session.id));
        assert_eq!(unknown_rows.len(), 1, "unknown profile remains eligible");
    }
);

store_matrix!(
    chain_ranks_each_offer_for_its_recipient_session,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.set(SettingScope::User, "work.wake_on_new_task", json!(false))
            .await;
        let rust = env.session_on(PA, "host-rust").await;
        let go = env.session_on(PA, "host-go").await;
        for s in [&rust, &go] {
            env.subscription(s).await;
            env.idle_for(s, 20).await;
            env.alive(s).await;
        }
        env.store
            .set_agent_capabilities(
                rust.agent.id,
                &CapabilityProfile::from_stored(
                    r#"{"rust":{"state":"capable"},"go":{"state":"unknown"}}"#,
                ),
            )
            .await
            .unwrap();
        env.store
            .set_agent_capabilities(
                go.agent.id,
                &CapabilityProfile::from_stored(
                    r#"{"rust":{"state":"unknown"},"go":{"state":"capable"}}"#,
                ),
            )
            .await
            .unwrap();

        let project = rust.agent.project_id.unwrap();
        let make = |title: &str, requirement: &str| NewTask {
            project_id: project,
            title: title.into(),
            estimate: NewEstimate {
                requirements: vec![requirement.into()],
                ..NewEstimate::default()
            },
            ..NewTask::default()
        };
        let rust_task = env
            .tasks
            .create(Caller::Human, make("Rust task", "rust"))
            .await
            .unwrap();
        env.clock.advance(Duration::minutes(1));
        let go_task = env
            .tasks
            .create(Caller::Human, make("Go task", "go"))
            .await
            .unwrap();
        // Let both open offers satisfy the project's default 15-minute sitting window.
        env.clock.advance(Duration::minutes(20));

        // Go finished last, so it is the first chain target. A project-wide max score ties
        // both tasks at 100 and would give it the older Rust task; recipient-specific scoring
        // gives it the Go task instead.
        env.mode(&rust, "chain").await;
        let rust_finished = env.held(&rust, false).await;
        env.tasks
            .complete(
                &rust,
                rust_finished.id,
                axle::service::tasks::Completion {
                    summary: "finished Rust work".into(),
                    changed_files: vec![],
                    tests: vec![],
                    links: vec![],
                },
            )
            .await
            .unwrap();
        env.clock.advance(Duration::minutes(1));
        let go_finished = env.held(&go, false).await;
        env.tasks
            .complete(
                &go,
                go_finished.id,
                axle::service::tasks::Completion {
                    summary: "finished Go work".into(),
                    changed_files: vec![],
                    tests: vec![],
                    links: vec![],
                },
            )
            .await
            .unwrap();
        env.alive(&rust).await;
        env.alive(&go).await;

        let report = env.autonomy.tick().await.unwrap();
        assert_eq!(report.routed, 2);
        let attempts = |task| AttemptQuery {
            kind: WakeKind::Wake,
            outcome: WakeOutcome::Sent,
            session: None,
            task: Some(task),
            from_agent: None,
            triggers: Some(vec![WakeTrigger::AutonomyChain]),
            since: T0 - Duration::days(1),
            per_prompt: false,
        };
        let rust_rows = env
            .store
            .wake_attempts(&attempts(rust_task.id), 20)
            .await
            .unwrap();
        let go_rows = env
            .store
            .wake_attempts(&attempts(go_task.id), 20)
            .await
            .unwrap();
        assert_eq!(rust_rows.len(), 1);
        assert_eq!(rust_rows[0].session_id, Some(rust.session.id));
        assert_eq!(go_rows.len(), 1);
        assert_eq!(go_rows[0].session_id, Some(go.session.id));
    }
);

store_matrix!(one_pass_respects_the_machine_limit, |store: Arc<
    dyn Store,
>| async move {
    // Two idle owners on one machine with `work.max_parallel_builds = 1`: one pass starts
    // one turn, not two. (New-task wakes are off: the second task's announcement would
    // reserve the first owner and fill the machine before the pass.)
    let env = Env::new(store);
    env.set(SettingScope::User, "work.wake_on_new_task", json!(false))
        .await;
    let (a, task_a) = env.holding("resume").await;
    let b = env.session(PA).await;
    env.subscription(&b).await;
    let task_b = env.held(&b, false).await;
    env.store
        .report_turn(
            b.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            env.now() - Duration::minutes(16),
        )
        .await
        .unwrap();
    env.set(
        SettingScope::Project(a.agent.project_id.unwrap()),
        "work.max_parallel_builds",
        json!(1),
    )
    .await;
    env.alive(&b).await;
    let report = env.at(0, &a).await;
    assert_eq!(report.nudged, 1);
    assert_eq!(env.nudges(task_a.id).await + env.nudges(task_b.id).await, 1);
});

store_matrix!(
    reserved_owner_is_not_stopped,
    |store: Arc<dyn Store>| async move {
        // Just before the stop is due, another wake (a peer's post) reserved the owner: it has
        // not started that turn yet, and the task must not be blocked under it.
        let env = Env::new(store);
        let (s, task) = env.holding("resume").await;
        env.at(0, &s).await;
        env.turn(&s).await;
        env.at(16, &s).await;
        env.turn(&s).await;
        env.at(46, &s).await;
        env.turn(&s).await;
        env.to_minute(106).await;
        env.alive(&s).await;
        assert!(
            env.store
                .reserve_session(&axle::store::Reservation {
                    session: s.session.id,
                    task: None,
                    now: env.now(),
                    until: env.now() + Duration::minutes(2),
                    live_since: env.now() - Duration::seconds(90),
                    idle_before: env.now() - Duration::seconds(5),
                    new_job: false,
                    claim_cap: 1,
                    allow_unsanctioned: false,
                })
                .await
                .unwrap()
        );
        let stop = env.autonomy.tick().await.unwrap();
        assert_eq!(stop.blocked, 0);
        assert_eq!(env.get(task.id).await.status, TaskStatus::Claimed);
    }
);

store_matrix!(autonomy_block_of_a_subtask_races_cleanly, |store: Arc<
    dyn Store,
>| async move {
    // The block of a subtask and an ordinary transition of the same subtask take their
    // locks in the same order: run together, both finish without a deadlock abort.
    let env = Env::new(store);
    let s = env.session(PA).await;
    for round in 0..10 {
        let parent = env.create(&s, &format!("parent {round}"), false).await;
        let sub = env
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: s.agent.project_id.unwrap(),
                    parent_id: Some(parent.id),
                    title: format!("sub {round}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            env.tasks.claim(&s, sub.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        let sub = env.get(sub.id).await;
        let since = env.now();
        env.clock.advance(Duration::seconds(1));
        let (tasks_a, tasks_b) = (env.tasks.clone(), env.tasks.clone());
        let s2 = s.clone();
        let (blocked, edited) = tokio::join!(
            tokio::spawn(async move {
                tasks_a
                    .block_for_autonomy(sub.id, s2.session.id, sub.version, 3, since)
                    .await
            }),
            tokio::spawn(async move { tasks_b.force_release(sub.id).await }),
        );
        // Whichever wins, neither fails with a store error (a deadlock abort is one).
        let blocked = blocked.unwrap();
        assert!(
            !matches!(blocked, Err(axle::service::tasks::TaskError::Store(_))),
            "{blocked:?}"
        );
        let edited = edited.unwrap();
        assert!(
            !matches!(edited, Err(axle::service::tasks::TaskError::Store(_))),
            "{edited:?}"
        );
    }
});

store_matrix!(autonomy_block_loses_to_a_new_turn, |store: Arc<
    dyn Store,
>| async move {
    // The pass read the owner idle; then the owner started a turn (or was reserved for
    // one) before the block was written: the block must not land under it.
    let env = Env::new(store);
    let s = env.session(PA).await;
    let task = env.held(&s, false).await;
    let since = env.now();
    env.clock.advance(Duration::minutes(5));
    env.store
        .report_turn(
            s.session.id,
            Some(TurnState::Busy),
            Some(WakeChannel::ClaudeSocket),
            env.now(),
        )
        .await
        .unwrap();
    assert_eq!(
        env.tasks
            .block_for_autonomy(task.id, s.session.id, task.version, 3, since)
            .await
            .unwrap(),
        None
    );
    assert_eq!(env.get(task.id).await.status, TaskStatus::Claimed);
    // Idle again, but reserved for a wake that has not started yet: still no block.
    env.store
        .report_turn(
            s.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            env.now(),
        )
        .await
        .unwrap();
    let now = env.now();
    assert!(
        env.store
            .reserve_session(&axle::store::Reservation {
                session: s.session.id,
                task: None,
                now,
                until: now + Duration::minutes(2),
                live_since: now - Duration::minutes(5),
                idle_before: now,
                new_job: false,
                claim_cap: 1,
                allow_unsanctioned: false,
            })
            .await
            .unwrap()
    );
    assert_eq!(
        env.tasks
            .block_for_autonomy(task.id, s.session.id, task.version, 3, since)
            .await
            .unwrap(),
        None
    );
    // Once the reservation lapses, the block goes through.
    env.clock.advance(Duration::minutes(3));
    assert!(
        env.tasks
            .block_for_autonomy(task.id, s.session.id, task.version, 3, since)
            .await
            .unwrap()
            .is_some()
    );
});

store_matrix!(
    an_orphaned_task_is_nudged_in_the_agents_live_session,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let (old, task) = env.holding("resume").await;
        assert_eq!(env.at(0, &old).await.nudged, 1);
        // The holding session ends; the same agent (project, host, harness) is back.
        env.clock.advance(Duration::minutes(10));
        let live = env.session(PA).await;
        assert_eq!(live.agent.id, old.agent.id);
        env.subscription(&live).await;
        env.idle_for(&live, 16).await;
        env.prompts(live.session.id);
        assert_eq!(env.at(30, &live).await.nudged, 1);
        let t = env.get(task.id).await;
        assert_eq!(t.owner_session_id, Some(live.session.id));
        assert_eq!(t.status, TaskStatus::Claimed);
        assert_eq!(env.prompts(live.session.id).len(), 1);
    }
);
