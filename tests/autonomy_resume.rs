//! Autonomy's resume: the Axle block after K nudges without progress
//! (`TaskService::block_for_autonomy`) and the resume pass (`AutonomyService::tick`).

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, SessionId, Task, TaskEventKind, TaskId, TaskStatus, TurnState, WaitingOn, WakeChannel,
};
use axle::events::{Event, EventBus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::service::wake::WakeService;
use axle::store::Store;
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

    async fn session(&self, project: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(project.into()),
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
