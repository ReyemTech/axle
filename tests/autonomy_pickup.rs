//! Autonomy's pick up and chain (`AutonomyService::tick`): open tasks that sit unclaimed go
//! to idle agents holding nothing; an agent that just finished a task is handed the next one.
//!
//! With `work.wake_on_new_task` a new task already wakes every eligible session (#98), so
//! pick up only takes tasks already **sitting**: open at least the idle minutes, and with no
//! wake sent for them within that window (spec, "Ruling: pick up after new-task wakes").

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Billing, SessionId, Task, TaskId, TaskStatus, TurnState, WakeAttempt, WakeChannel, WakeKind,
    WakeOutcome, WakeTrigger,
};
use axle::events::EventBus;
use axle::service::autonomy::{AutonomyService, TickReport};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::sizing::NewEstimate;
use axle::service::tasks::{Caller, ClaimOutcome, Completion, NewTask, TaskService};
use axle::service::wake::WakeService;
use axle::settings::SettingScope;
use axle::store::{
    AccountKey, AttemptQuery, CapabilityProfile, DelegationDispatch, LimitReport, LimitSource,
    LimitWindow, NewUsage, Priced, Pricer, Store, TaskSize, UsageBatch, UsageCounts,
};
use serde_json::{Value, json};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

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

struct NoPrice;

impl Pricer for NoPrice {
    fn price(&self, _: &str, _: Option<&str>, _: &UsageCounts) -> Option<Priced> {
        None
    }
}

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: Arc<TaskService>,
    autonomy: Arc<AutonomyService>,
}

impl Env {
    /// Starts an hour before `T0`, so tasks can be created well before the passes.
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0 - Duration::hours(1)));
        let bus = EventBus::new(store.clone(), clock.clone());
        let cfg = config();
        let wake =
            Arc::new(WakeService::new(store.clone(), clock.clone(), &cfg).with_events(bus.clone()));
        let tasks = Arc::new(
            TaskService::from_config(store.clone(), clock.clone(), &cfg)
                .with_events(bus)
                .with_wake(wake.clone()),
        );
        let autonomy = Arc::new(
            AutonomyService::new(store.clone(), clock.clone(), &cfg)
                .with_wake(wake)
                .with_tasks(tasks.clone()),
        );
        Self {
            store,
            clock,
            tasks,
            autonomy,
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    fn to(&self, at: OffsetDateTime) {
        if at > self.now() {
            self.clock.advance(at - self.now());
        }
    }

    async fn session(&self, host: &str) -> Resolved {
        let s = IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PA.into()),
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        self.usage(&s).await;
        s
    }

    async fn usage(&self, s: &Resolved) {
        let records = [NewUsage {
            key: format!("u-{}", s.session.id),
            model: "m".into(),
            counts: UsageCounts {
                input: 1,
                ..UsageCounts::default()
            },
            speed: None,
            billing: Billing::Subscription,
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

    async fn set(&self, s: &Resolved, key: &str, value: Value) {
        axle::service::settings::set(
            &*self.store,
            self.now(),
            SettingScope::Project(s.agent.project_id.unwrap()),
            key,
            &value,
        )
        .await
        .unwrap();
    }

    /// A fresh reading of `s`'s account (its own `account`): both windows at `used`%.
    async fn reading(&self, s: &Resolved, account: &str, used: f64) {
        let now = self.now();
        self.store
            .record_account_limits(&LimitReport {
                account_name: None,
                key: AccountKey {
                    host: s.agent.host.clone(),
                    harness: s.agent.harness.clone(),
                    account_ref: account.into(),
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

    /// `s` is live, idle since `minutes` ago, with a fresh reading under the limit.
    async fn idle(&self, s: &Resolved, minutes: i64) {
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
        self.reading(s, &format!("acct-{}", s.agent.host), 10.0)
            .await;
    }

    /// An open, unsanctioned task an agent of the project created (what pick up covers).
    async fn open(&self, by: &Resolved, title: &str) -> Task {
        let t = self
            .tasks
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        assert!(!t.sanctioned, "an agent's task waits for a pull");
        t
    }

    async fn tick(&self) -> TickReport {
        self.autonomy.tick().await.unwrap()
    }

    async fn reserved_task(&self, s: &Resolved) -> Option<TaskId> {
        let session = self.store.get_session(s.session.id).await.unwrap().unwrap();
        session
            .wake_until
            .filter(|u| *u > self.now())
            .and(session.wake_task_id)
    }

    async fn routes(&self, task: TaskId, trigger: WakeTrigger) -> u32 {
        self.store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: None,
                task: Some(task),
                from_agent: None,
                triggers: Some(vec![trigger]),
                since: T0 - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
    }
}

store_matrix!(pickup_routes_oldest_eligible_first, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let older = env.open(&author, "older").await;
    env.clock.advance(Duration::minutes(10));
    let newer = env.open(&author, "newer").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.idle(&s, 20).await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    let report = env.tick().await;
    assert_eq!(report.routed, 1);
    assert_eq!(env.reserved_task(&s).await, Some(older.id));
    assert_eq!(env.routes(older.id, WakeTrigger::AutonomyPickup).await, 1);
    assert_eq!(env.routes(newer.id, WakeTrigger::AutonomyPickup).await, 0);
});

// Autonomy skips a hidden project: its sitting task is not offered until it is shown again.
store_matrix!(
    pickup_skips_hidden_projects,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let t = env.open(&author, "loose").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.idle(&s, 20).await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        let project = s.agent.project_id.unwrap();
        env.store
            .set_project_hidden(project, true, env.now())
            .await
            .unwrap();
        assert_eq!(env.tick().await.routed, 0);
        assert!(env.autonomy.status_on().await.unwrap().is_empty());
        env.store
            .set_project_hidden(project, false, env.now())
            .await
            .unwrap();
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(t.id));
    }
);

store_matrix!(pickup_mode_needed, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    env.open(&author, "loose").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.idle(&s, 20).await;
    env.set(&s, "work.autonomy", json!("resume")).await;
    assert_eq!(env.tick().await.routed, 0);
});

store_matrix!(
    pickup_waits_for_idle_minutes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        env.open(&author, "loose").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.idle(&s, 5).await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        assert_eq!(env.tick().await.routed, 0);
        env.clock.advance(Duration::minutes(10));
        env.beat(&s).await;
        assert_eq!(env.tick().await.routed, 1);
    }
);

store_matrix!(
    pickup_takes_only_sitting_tasks,
    |store: Arc<dyn Store>| async move {
        // #98 wakes every eligible session when a task is created; pick up never doubles that.
        let env = Env::new(store);
        env.to(T0);
        let author = env.session("author").await;
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        // Created 5 minutes ago: still inside its new-task window.
        let fresh = env.open(&author, "fresh").await;
        env.clock.advance(Duration::minutes(5));
        env.idle(&s, 20).await;
        assert_eq!(env.tick().await.routed, 0);
        // Old enough, but a wake went out for it 5 minutes ago (#98's fan-out, or the queue):
        // still inside that window.
        env.clock.advance(Duration::minutes(11));
        env.store
            .insert_wake_attempt(&WakeAttempt {
                id: uuid::Uuid::now_v7(),
                kind: WakeKind::Wake,
                trigger: WakeTrigger::Queue,
                task_id: Some(fresh.id),
                session_id: Some(author.session.id),
                from_agent_id: None,
                runner_id: None,
                run_id: None,
                outcome: WakeOutcome::Sent,
                detail: None,
                pr_url: None,
                at: env.now() - Duration::minutes(5),
            })
            .await
            .unwrap();
        env.beat(&s).await;
        assert_eq!(env.tick().await.routed, 0);
        // Once that wake went unanswered for the idle minutes, it is picked up.
        env.clock.advance(Duration::minutes(11));
        env.beat(&s).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(fresh.id));
    }
);

store_matrix!(sanctioned_tasks_left_to_the_queue, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let human = env
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: author.agent.project_id.unwrap(),
                title: "the human's".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    // Sanctioned (Start now, an approval): the wake queue's, not autonomy's.
    env.store
        .transition_task(&axle::store::TransitionRequest {
            end_live_run: false,
            task: human.id,
            from: vec![TaskStatus::Open],
            to: None,
            owner: None,
            lease: axle::store::LeaseUpdate::Keep,
            clear_owner: false,
            now: env.now(),
            token: None,
            event: axle::domain::TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: human.id,
                at: env.now(),
                actor: axle::domain::Actor::Human,
                kind: axle::domain::TaskEventKind::Edited,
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
            sanctioned: Some(true),
            plan_only: None,
        })
        .await
        .unwrap();
    let human = env.store.get_task(human.id).await.unwrap().unwrap();
    assert!(human.sanctioned);
    env.to(T0);
    let s = env.session("worker").await;
    env.idle(&s, 20).await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    env.tick().await;
    assert_eq!(env.routes(human.id, WakeTrigger::AutonomyPickup).await, 0);
});

store_matrix!(
    two_sessions_one_task_one_winner,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let task = env.open(&author, "only one").await;
        env.to(T0);
        let a = env.session("a").await;
        let b = env.session("b").await;
        env.idle(&a, 20).await;
        env.idle(&b, 30).await;
        env.set(&a, "work.autonomy", json!("pickup")).await;
        assert_eq!(env.tick().await.routed, 1);
        let held = [env.reserved_task(&a).await, env.reserved_task(&b).await];
        assert_eq!(held.iter().filter(|t| **t == Some(task.id)).count(), 1);
        // A second pass does not route it again while it is reserved.
        assert_eq!(env.tick().await.routed, 0);
    }
);

store_matrix!(
    held_account_not_picked_up,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let task = env.open(&author, "loose").await;
        env.to(T0);
        let full = env.session("full").await;
        let free = env.session("free").await;
        env.idle(&full, 40).await;
        env.idle(&free, 20).await;
        // `full`'s account is at 81% (a newer reading): skipped, though it idled longest.
        env.clock.advance(Duration::seconds(1));
        env.reading(&full, "acct-full", 81.0).await;
        env.set(&free, "work.autonomy", json!("pickup")).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&free).await, Some(task.id));
        assert_eq!(env.reserved_task(&full).await, None);
    }
);

store_matrix!(pickup_ignores_blocked_and_review_tasks, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let next = env.open(&author, "next up").await;
    env.to(T0);
    let s = env.session("worker").await;
    let blocked = env.open(&s, "blocked work").await;
    assert!(matches!(
        env.tasks.claim(&s, blocked.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.tasks.block(&s, blocked.id, "waiting").await.unwrap();
    let review = env.open(&s, "review work").await;
    assert!(matches!(
        env.tasks.claim(&s, review.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.tasks.to_review(&s, review.id, None).await.unwrap();
    env.clock.advance(Duration::minutes(16));
    env.idle(&s, 20).await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    assert_eq!(env.tick().await.routed, 1);
    assert_eq!(env.reserved_task(&s).await, Some(next.id));
});

/// A worker holding one live claim whose build runs in a subagent (so it is not resumed),
/// picked up under `work.max_parallel_builds` = `cap`.
async fn pickup_with_a_live_claim(store: Arc<dyn Store>, cap: Option<u32>) -> (Env, Resolved) {
    let env = Env::new(store);
    let author = env.session("author").await;
    env.open(&author, "next up").await;
    env.to(T0);
    let s = env.session("worker").await;
    let held = env.open(&s, "held work").await;
    assert!(matches!(
        env.tasks.claim(&s, held.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.store
        .record_delegation(&DelegationDispatch {
            session: s.session.id,
            agent: s.agent.id,
            project: s.agent.project_id,
            call_id: Some("build"),
            description: "build the held task",
            brief: "build it",
            model: None,
            subagent_type: Some("general-purpose"),
            isolation: None,
            task_hints: &[],
            launch: None,
            now: env.clock.now(),
        })
        .await
        .unwrap();
    env.idle(&s, 20).await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    if let Some(cap) = cap {
        env.set(&s, "work.max_parallel_builds", json!(cap)).await;
    }
    (env, s)
}

store_matrix!(pickup_waits_for_a_live_claim_at_the_cap, |store: Arc<
    dyn Store,
>| async move {
    let (env, _) = pickup_with_a_live_claim(store, Some(1)).await;
    assert_eq!(env.tick().await.routed, 0);
});

store_matrix!(
    pickup_with_a_live_claim_below_the_cap_routes,
    |store: Arc<dyn Store>| async move {
        let (env, s) = pickup_with_a_live_claim(store, None).await;
        assert_eq!(env.tick().await.routed, 1);
        assert!(env.reserved_task(&s).await.is_some());
    }
);

// A plan being drafted is not a build: it does not count toward `work.max_parallel_builds`.
// The offered task is urgent and the worker idle only a minute, so resume (which waits out
// the idle minutes) does not nudge the plan first and reserve the session.
store_matrix!(pickup_ignores_a_live_planning_claim, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    env.to(T0 - Duration::minutes(3));
    let hot = urgent(&env, &author, "next up").await;
    env.to(T0);
    let s = env.session("worker").await;
    let held = env
        .tasks
        .create(
            Caller::Agent(&s),
            NewTask {
                project_id: s.agent.project_id.unwrap(),
                title: "planning work".into(),
                requires_plan: Some(true),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let ClaimOutcome::Claimed(claimed) = env.tasks.claim(&s, held.id).await.unwrap() else {
        panic!("claim");
    };
    assert_eq!(claimed.status, TaskStatus::Planning);
    env.idle(&s, 1).await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    env.set(&s, "work.max_parallel_builds", json!(1)).await;
    let report = env.tick().await;
    assert_eq!((report.nudged, report.routed), (0, 1));
    assert_eq!(env.reserved_task(&s).await, Some(hot.id));
});

/// An urgent task `by` created three minutes before `T0`; `plan` makes it need a plan.
async fn urgent_task(env: &Env, by: &Resolved, title: &str, plan: bool) -> Task {
    env.to(T0 - Duration::minutes(3));
    let t = env
        .create(
            by,
            NewTask {
                title: title.into(),
                requires_plan: Some(plan),
                ..NewTask::default()
            },
        )
        .await;
    let t = env
        .tasks
        .set_priority(Caller::Human, t.id, axle::domain::Priority::Urgent)
        .await
        .unwrap();
    assert_eq!(t.needs_plan(), plan);
    t
}

/// A worker at `work.max_parallel_builds` = 1 with one live build claim, idle a minute (so
/// resume does not nudge it first), offered an urgent task (`plan`: one that needs a plan).
/// `subagent` also opens a subagent, putting it at the subagent cap too; `drafting` also has
/// it drafting a plan (a live `planning` claim).
async fn at_the_build_cap(
    store: Arc<dyn Store>,
    plan: bool,
    subagent: bool,
    drafting: bool,
) -> (Env, Resolved, Task) {
    let env = Env::new(store);
    let author = env.session("author").await;
    let hot = urgent_task(&env, &author, "next up", plan).await;
    env.to(T0);
    let s = env.session("worker").await;
    let held = env.open(&s, "held work").await;
    assert!(matches!(
        env.tasks.claim(&s, held.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    if subagent {
        env.store
            .record_delegation(&DelegationDispatch {
                session: s.session.id,
                agent: s.agent.id,
                project: s.agent.project_id,
                call_id: Some("build"),
                description: "build the held task",
                brief: "build it",
                model: None,
                subagent_type: Some("general-purpose"),
                isolation: None,
                task_hints: &[],
                launch: None,
                now: env.clock.now(),
            })
            .await
            .unwrap();
    }
    // Before the worker is idle, so the new task's own wake does not reserve it.
    if drafting {
        let draft = env
            .create(
                &s,
                NewTask {
                    title: "planning work".into(),
                    requires_plan: Some(true),
                    ..NewTask::default()
                },
            )
            .await;
        let ClaimOutcome::Claimed(claimed) = env.tasks.claim(&s, draft.id).await.unwrap() else {
            panic!("claim");
        };
        assert_eq!(claimed.status, TaskStatus::Planning);
    }
    env.idle(&s, 1).await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    env.set(&s, "work.max_parallel_builds", json!(1)).await;
    (env, s, hot)
}

// A plan takes no build slot: pick up offers it to a session at its build cap, as `route()`.
store_matrix!(pickup_offers_a_plan_task_at_the_build_cap, |store: Arc<
    dyn Store,
>| async move {
    let (env, s, hot) = at_the_build_cap(store, true, false, false).await;
    assert_eq!(env.tick().await.routed, 1);
    assert_eq!(env.reserved_task(&s).await, Some(hot.id));
});

store_matrix!(pickup_holds_a_build_task_at_the_build_cap, |store: Arc<
    dyn Store,
>| async move {
    let (env, s, _) = at_the_build_cap(store, false, false, false).await;
    assert_eq!(env.tick().await.routed, 0);
    assert_eq!(env.reserved_task(&s).await, None);
});

// Nor does the subagent cap hold a plan back (`pickup_waits_for_a_live_claim_at_the_cap`
// holds a build task there).
store_matrix!(
    pickup_offers_a_plan_task_at_the_subagent_cap,
    |store: Arc<dyn Store>| async move {
        let (env, s, hot) = at_the_build_cap(store, true, true, false).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(hot.id));
    }
);

store_matrix!(
    pickup_respects_the_plan_cap_at_the_build_cap,
    |store: Arc<dyn Store>| async move {
        let (env, s, _) = at_the_build_cap(store, true, false, true).await;
        env.set(&s, "work.max_parallel_plans", json!(1)).await;
        assert_eq!(env.tick().await.routed, 0);
        assert_eq!(env.reserved_task(&s).await, None);
        let skipped = env
            .store
            .wake_attempts(
                &AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome: WakeOutcome::Skipped,
                    session: Some(s.session.id),
                    task: None,
                    from_agent: None,
                    triggers: None,
                    since: T0 - Duration::days(1),
                    per_prompt: false,
                },
                50,
            )
            .await
            .unwrap();
        assert!(
            skipped
                .iter()
                .any(|a| a.detail.as_deref() == Some("live_plan_cap: 1/1")),
            "{skipped:?}"
        );
    }
);

store_matrix!(
    autonomy_excludes_idle_coordinator_parent_from_cap,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        env.to(T0 - Duration::minutes(3));
        let hot = urgent(&env, &author, "next up").await;
        env.to(T0);
        let s = env.session("worker").await;
        let parent = env.open(&s, "coordinator").await;
        assert!(matches!(
            env.tasks.claim(&s, parent.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        env.create(
            &s,
            NewTask {
                parent_id: Some(parent.id),
                title: "child".into(),
                ..NewTask::default()
            },
        )
        .await;
        env.idle(&s, 1).await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        env.set(&s, "work.max_parallel_builds", json!(1)).await;
        let report = env.tick().await;
        assert_eq!((report.nudged, report.routed), (0, 1));
        assert_eq!(env.reserved_task(&s).await, Some(hot.id));
    }
);

// ---------------------------------------------------------------- chain

/// `s` holds a task and completes it now.
async fn finish(env: &Env, s: &Resolved) -> Task {
    let task = env.open(s, "done soon").await;
    assert!(matches!(
        env.tasks.claim(s, task.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.tasks
        .complete(
            s,
            task.id,
            Completion {
                summary: "finished".into(),
                changed_files: vec![],
                tests: vec![],
                links: vec![],
            },
        )
        .await
        .unwrap()
}

store_matrix!(chain_after_task_complete_without_idle_wait, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let next = env.open(&author, "next up").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.set(&s, "work.autonomy", json!("chain")).await;
    let done = finish(&env, &s).await;
    assert!(matches!(
        done.status,
        TaskStatus::Done | TaskStatus::Delivering
    ));
    // The turn ended a few seconds ago: no idle minutes to wait.
    env.clock.advance(Duration::seconds(6));
    env.idle(&s, 0).await;
    env.clock.advance(Duration::seconds(6));
    env.beat(&s).await;
    assert_eq!(env.tick().await.routed, 1);
    assert_eq!(env.reserved_task(&s).await, Some(next.id));
    assert_eq!(env.routes(next.id, WakeTrigger::AutonomyChain).await, 1);
});

store_matrix!(chain_ignores_blocked_and_review_tasks, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let next = env.open(&author, "next up").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.set(&s, "work.autonomy", json!("chain")).await;
    finish(&env, &s).await;
    let review = env.open(&s, "review work").await;
    assert!(matches!(
        env.tasks.claim(&s, review.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.tasks.to_review(&s, review.id, None).await.unwrap();
    let blocked = env.open(&s, "blocked work").await;
    assert!(matches!(
        env.tasks.claim(&s, blocked.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.tasks.block(&s, blocked.id, "waiting").await.unwrap();
    env.idle(&s, 0).await;
    env.clock.advance(Duration::seconds(12));
    env.beat(&s).await;
    assert_eq!(env.tick().await.routed, 1);
    assert_eq!(env.reserved_task(&s).await, Some(next.id));
});

/// A worker that just finished a task and holds one live claim, chained under
/// `work.max_parallel_builds` = `cap`.
async fn chain_with_a_live_claim(
    store: Arc<dyn Store>,
    cap: Option<u32>,
    coordinator: bool,
) -> (Env, Resolved, Task) {
    let env = Env::new(store);
    let author = env.session("author").await;
    let next = env.open(&author, "next up").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.set(&s, "work.autonomy", json!("chain")).await;
    if let Some(cap) = cap {
        env.set(&s, "work.max_parallel_builds", json!(cap)).await;
    }
    finish(&env, &s).await;
    let held = env.open(&s, "held work").await;
    assert!(matches!(
        env.tasks.claim(&s, held.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    if coordinator {
        env.create(
            &s,
            NewTask {
                title: "child".into(),
                parent_id: Some(held.id),
                ..NewTask::default()
            },
        )
        .await;
    }
    env.idle(&s, 0).await;
    env.clock.advance(Duration::seconds(12));
    env.beat(&s).await;
    (env, s, next)
}

store_matrix!(
    chain_excludes_idle_coordinator_parent_from_cap,
    |store: Arc<dyn Store>| async move {
        let (env, s, next) = chain_with_a_live_claim(store, Some(1), true).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(next.id));
        assert_eq!(env.routes(next.id, WakeTrigger::AutonomyChain).await, 1);
    }
);

store_matrix!(chain_waits_for_a_live_claim_at_the_cap, |store: Arc<
    dyn Store,
>| async move {
    let (env, _, _) = chain_with_a_live_claim(store, Some(1), false).await;
    assert_eq!(env.tick().await.routed, 0);
});

store_matrix!(
    chain_with_a_live_claim_below_the_cap_routes,
    |store: Arc<dyn Store>| async move {
        let (env, s, next) = chain_with_a_live_claim(store, None, false).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(next.id));
        assert_eq!(env.routes(next.id, WakeTrigger::AutonomyChain).await, 1);
    }
);

store_matrix!(
    chain_only_in_chain_mode,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        env.open(&author, "next up").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        finish(&env, &s).await;
        env.clock.advance(Duration::seconds(6));
        env.idle(&s, 0).await;
        env.clock.advance(Duration::seconds(6));
        env.beat(&s).await;
        assert_eq!(
            env.tick().await.routed,
            0,
            "pick up still waits the idle minutes"
        );
    }
);

store_matrix!(chain_window_expires, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    env.open(&author, "next up").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.set(&s, "work.autonomy", json!("chain")).await;
    finish(&env, &s).await;
    env.idle(&s, 0).await;
    // 11 minutes later it is a plain pick up, which waits the 15 idle minutes.
    env.clock.advance(Duration::minutes(11));
    env.beat(&s).await;
    assert_eq!(env.tick().await.routed, 0);
    env.clock.advance(Duration::minutes(5));
    env.beat(&s).await;
    assert_eq!(env.tick().await.routed, 1);
});

store_matrix!(pickup_respects_the_machine_limit, |store: Arc<
    dyn Store,
>| async move {
    // Two idle agents on one machine, two sitting tasks, `work.max_parallel_builds = 1`:
    // one pass starts one turn.
    let env = Env::new(store);
    let author = env.session("author").await;
    env.open(&author, "one").await;
    env.open(&author, "two").await;
    env.to(T0);
    let a = IdentityService::resolve(
        &*env.store,
        &*env.clock,
        IdentityInput {
            project_key: Some(PA.into()),
            host: "mbp".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*env.store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    env.usage(&a).await;
    let b = env.session("mbp").await;
    env.idle(&a, 20).await;
    env.idle(&b, 20).await;
    env.set(&a, "work.autonomy", json!("pickup")).await;
    env.set(&a, "work.max_parallel_builds", json!(1)).await;
    assert_eq!(env.tick().await.routed, 1);
});

store_matrix!(
    sized_well_fitting_tasks_keep_the_machine_limit,
    |store: Arc<dyn Store>| async move {
        // As `pickup_respects_the_machine_limit`, with tasks sized `XS` that require a capability
        // both sessions' agent declares `capable`: neither size nor fit lifts
        // `work.max_parallel_builds` (spec acceptance 7).
        let env = Env::new(store);
        let author = env.session("author").await;
        for title in ["one", "two"] {
            env.create(
                &author,
                NewTask {
                    title: title.into(),
                    estimate: NewEstimate {
                        size: Some(TaskSize::Xs),
                        requirements: vec!["rust".into()],
                        ..NewEstimate::default()
                    },
                    ..NewTask::default()
                },
            )
            .await;
        }
        env.to(T0);
        let a = env.session("mbp").await;
        let b = env.session("mbp").await;
        for s in [&a, &b] {
            env.store
                .set_agent_capabilities(
                    s.agent.id,
                    &CapabilityProfile::from_stored(r#"{"rust":{"state":"capable"}}"#),
                )
                .await
                .unwrap();
        }
        env.idle(&a, 20).await;
        env.idle(&b, 20).await;
        env.set(&a, "work.autonomy", json!("pickup")).await;
        env.set(&a, "work.max_parallel_builds", json!(1)).await;
        assert_eq!(env.tick().await.routed, 1);
    }
);

// ---------------------------------------------------------------- review round 1 (#106)

store_matrix!(tasks_in_backoff_never_hide_newer_ones, |store: Arc<
    dyn Store,
>| async move {
    // 55 old tasks each offered two minutes ago and not claimed: none is due again before
    // the backoff (5 minutes), and none of them hides the newer task behind the offer limit.
    let env = Env::new(store);
    let author = env.session("author").await;
    let mut offered = Vec::new();
    for i in 0..55 {
        offered.push(env.open(&author, &format!("offered {i}")).await);
    }
    env.clock.advance(Duration::minutes(1));
    let newer = env.open(&author, "newer").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    for t in &offered {
        env.store
            .insert_wake_attempt(&WakeAttempt {
                id: uuid::Uuid::now_v7(),
                kind: WakeKind::Wake,
                trigger: WakeTrigger::AutonomyPickup,
                task_id: Some(t.id),
                session_id: Some(author.session.id),
                from_agent_id: None,
                runner_id: None,
                run_id: None,
                outcome: WakeOutcome::Sent,
                detail: None,
                pr_url: None,
                at: T0 - Duration::minutes(2),
            })
            .await
            .unwrap();
    }
    env.idle(&s, 20).await;
    assert_eq!(env.tick().await.routed, 1);
    assert_eq!(env.reserved_task(&s).await, Some(newer.id));
});

store_matrix!(
    chain_survives_an_early_ack,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let next = env.open(&author, "next up").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("chain")).await;
        let done = finish(&env, &s).await;
        if done.status == TaskStatus::Done {
            // The human looks at it at once.
            env.tasks.ack_done(&[done.id]).await.unwrap();
        }
        env.clock.advance(Duration::seconds(6));
        env.idle(&s, 0).await;
        env.clock.advance(Duration::seconds(6));
        env.beat(&s).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(next.id));
    }
);

store_matrix!(chain_window_reads_entry_into_delivering, |store: Arc<
    dyn Store,
>| async move {
    // A task that went `delivering` 30 minutes ago and whose stage just moved (its
    // `updated_at` is now) is not a fresh finish.
    let env = Env::new(store);
    let author = env.session("author").await;
    env.open(&author, "next up").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.set(&s, "work.autonomy", json!("chain")).await;
    let old = env.open(&author, "shipped earlier").await;
    let mut t = env.store.get_task(old.id).await.unwrap().unwrap();
    assert!(matches!(
        env.tasks.claim(&s, t.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    t = env.store.get_task(t.id).await.unwrap().unwrap();
    // Put it in `delivering` (as a completion with stages does) half an hour ago.
    env.store
        .transition_task(&axle::store::TransitionRequest {
            end_live_run: false,
            task: t.id,
            from: vec![TaskStatus::Claimed],
            to: Some(TaskStatus::Delivering),
            owner: Some(s.session.id),
            lease: axle::store::LeaseUpdate::Clear,
            clear_owner: false,
            now: env.now() - Duration::minutes(30),
            token: None,
            event: axle::domain::TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: t.id,
                at: env.now() - Duration::minutes(30),
                actor: axle::domain::Actor::Agent(s.agent.id, s.session.id),
                kind: axle::domain::TaskEventKind::Done,
                note: Some("shipped".into()),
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
        .unwrap()
        .expect("into delivering");
    // A later write touches the row now (a delivery stage advancing does the same).
    let touched = env
        .tasks
        .edit(
            &author,
            t.id,
            Some("shipped earlier (renamed)".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(touched.updated_at, env.now());
    env.idle(&s, 0).await;
    env.clock.advance(Duration::seconds(6));
    env.beat(&s).await;
    assert_eq!(
        env.tick().await.routed,
        0,
        "no chain for a finish 30 minutes old"
    );
});

store_matrix!(
    chain_respects_the_machine_limit,
    |store: Arc<dyn Store>| async move {
        // Two agents on one machine both just finished; `work.max_parallel_builds = 1` lets one
        // chained turn start, not two.
        let env = Env::new(store);
        let author = env.session("author").await;
        env.open(&author, "one").await;
        env.open(&author, "two").await;
        env.to(T0);
        let mut workers = Vec::new();
        for _ in 0..2 {
            let w = IdentityService::resolve(
                &*env.store,
                &*env.clock,
                IdentityInput {
                    project_key: Some(PA.into()),
                    host: "mbp".into(),
                    harness: "claude-code".into(),
                    session: SessionId::new(),
                    token: common::token(&*env.store).await,
                    folder: None,
                },
            )
            .await
            .unwrap();
            env.usage(&w).await;
            workers.push(w);
        }
        env.set(&workers[0], "work.autonomy", json!("chain")).await;
        env.set(&workers[0], "work.max_parallel_builds", json!(1))
            .await;
        for w in &workers {
            finish(&env, w).await;
        }
        env.clock.advance(Duration::seconds(6));
        for w in &workers {
            env.idle(w, 0).await;
        }
        env.clock.advance(Duration::seconds(6));
        for w in &workers {
            env.beat(w).await;
        }
        assert_eq!(env.tick().await.routed, 1);
    }
);

// ---------------------------------------------------------------- urgent does not sit

/// An agent's open task the human then marks urgent (agents cannot set urgent).
async fn urgent(env: &Env, by: &Resolved, title: &str) -> Task {
    let t = env.open(by, title).await;
    env.tasks
        .set_priority(Caller::Human, t.id, axle::domain::Priority::Urgent)
        .await
        .unwrap()
}

store_matrix!(
    urgent_offered_after_urgent_sit,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        env.to(T0 - Duration::minutes(3));
        let normal = env.open(&author, "normal").await;
        let hot = urgent(&env, &author, "hot").await;
        let s1 = env.session("worker1").await;
        let s2 = env.session("worker2").await;
        env.set(&s1, "work.autonomy", json!("pickup")).await;
        // One minute in: not sitting long enough yet.
        env.to(T0 - Duration::minutes(2));
        env.idle(&s1, 20).await;
        env.idle(&s2, 20).await;
        assert_eq!(env.tick().await.routed, 0);
        // Three minutes in: the urgent one is offered, the normal one still waits.
        env.to(T0);
        env.idle(&s1, 20).await;
        env.idle(&s2, 20).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.routes(hot.id, WakeTrigger::AutonomyPickup).await, 1);
        assert_eq!(env.routes(normal.id, WakeTrigger::AutonomyPickup).await, 0);
    }
);

store_matrix!(
    urgent_routes_to_settled_session,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        env.open(&author, "old normal").await;
        env.to(T0 - Duration::minutes(3));
        let hot = urgent(&env, &author, "hot").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        // Idle a minute: past the settle time, far short of the idle minutes.
        env.idle(&s, 1).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(hot.id));
    }
);

store_matrix!(
    urgent_held_by_quiet_hours,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let hot = urgent(&env, &author, "hot").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        env.set(
            &s,
            "work.quiet_hours",
            json!({"ranges": [{"start": "08:00", "end": "10:00"}], "human_mail_only": true}),
        )
        .await;
        env.idle(&s, 20).await;
        assert_eq!(env.tick().await.routed, 0);
        assert_eq!(env.routes(hot.id, WakeTrigger::AutonomyPickup).await, 0);
    }
);

// ---------------------------------------------------------------- clear the board

impl Env {
    async fn status(&self, s: &Resolved) -> axle::service::autonomy::ProjectStatus {
        self.autonomy
            .status(s.agent.project_id.unwrap())
            .await
            .unwrap()
    }

    /// The note of `task`'s newest `routed` event.
    async fn routed_note(&self, task: TaskId) -> Option<String> {
        self.store
            .task_events(task)
            .await
            .unwrap()
            .into_iter()
            .rev()
            .find(|e| e.kind == axle::domain::TaskEventKind::Routed)
            .and_then(|e| e.note)
    }

    async fn create(&self, by: &Resolved, new: NewTask) -> Task {
        self.tasks
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    ..new
                },
            )
            .await
            .unwrap()
    }
}

store_matrix!(open_task_reoffered_until_claimed, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let task = env.open(&author, "nobody took it yet").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    env.idle(&s, 20).await;
    assert_eq!(env.tick().await.routed, 1, "offer 1");
    assert_eq!(
        env.routed_note(task.id).await.as_deref(),
        Some("Picked: oldest open")
    );
    // Not claimed: the reservation lapses, and the next offer waits 5 minutes.
    env.clock.advance(Duration::minutes(3));
    env.idle(&s, 20).await;
    assert_eq!(env.tick().await.routed, 0);
    let status = env.status(&s).await;
    let (_, why) = status
        .not_offered
        .iter()
        .find(|(t, _)| t.id == task.id)
        .expect("waiting out the backoff");
    assert!(
        why.starts_with("Offered 1 time, not claimed yet; offered again at "),
        "{why}"
    );
    env.clock.advance(Duration::minutes(3));
    env.idle(&s, 20).await;
    assert_eq!(env.tick().await.routed, 1, "offer 2, after 5 minutes");
    // Then 15 minutes.
    env.clock.advance(Duration::minutes(14));
    env.idle(&s, 20).await;
    assert_eq!(env.tick().await.routed, 0);
    env.clock.advance(Duration::minutes(2));
    env.idle(&s, 20).await;
    assert_eq!(env.tick().await.routed, 1, "offer 3, after 15 more");
    assert_eq!(env.routes(task.id, WakeTrigger::AutonomyPickup).await, 3);
    // Claimed: the offers stop.
    assert!(matches!(
        env.tasks.claim(&s, task.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    for _ in 0..4 {
        env.clock.advance(Duration::minutes(61));
        env.idle(&s, 20).await;
        env.tick().await;
    }
    assert_eq!(env.routes(task.id, WakeTrigger::AutonomyPickup).await, 3);
    assert!(env.status(&s).await.not_offered.is_empty());
});

store_matrix!(
    unblocker_picked_first_and_blocked_task_never_offered,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let plain = env.open(&author, "plain, oldest").await;
        env.clock.advance(Duration::minutes(1));
        let blocker = env.open(&author, "blocker").await;
        let waiter = env
            .create(
                &author,
                NewTask {
                    title: "waits on the blocker".into(),
                    blocked_by: vec![blocker.id],
                    ..NewTask::default()
                },
            )
            .await;
        env.to(T0);
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        env.idle(&s, 20).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(blocker.id));
        assert_eq!(
            env.routed_note(blocker.id).await.as_deref(),
            Some("Picked: unblocks 1 task")
        );
        // A second worker gets the next one; the blocked task is never offered.
        let t = env.session("worker2").await;
        env.idle(&t, 20).await;
        env.tick().await;
        assert_eq!(env.reserved_task(&t).await, Some(plain.id));
        assert_eq!(env.routes(waiter.id, WakeTrigger::AutonomyPickup).await, 0);
    }
);

store_matrix!(
    eligibility_respected_and_does_not_stop_later_tasks,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        // More older tasks only another machine may take than one pass routes.
        let mut elsewhere = Vec::new();
        for i in 0..55 {
            elsewhere.push(
                env.create(
                    &author,
                    NewTask {
                        title: format!("only on another machine {i}"),
                        eligibility: axle::domain::Eligibility {
                            harness: None,
                            host: Some("elsewhere".into()),
                        },
                        ..NewTask::default()
                    },
                )
                .await,
            );
        }
        env.clock.advance(Duration::minutes(1));
        let anyone = env.open(&author, "anyone").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        env.idle(&s, 20).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(anyone.id));
        for t in &elsewhere {
            assert_eq!(env.routes(t.id, WakeTrigger::AutonomyPickup).await, 0);
        }
    }
);

store_matrix!(
    usage_cap_holds_then_resumes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let task = env.open(&author, "waits for headroom").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        env.idle(&s, 20).await;
        // The worker's account reaches 90% (the author's session has no reading at all).
        env.clock.advance(Duration::seconds(1));
        env.reading(&s, "acct-worker", 90.0).await;
        assert_eq!(env.tick().await.routed, 0);
        let waiting = env.status(&s).await.waiting.expect("waiting on agents");
        assert_eq!(waiting.count, 1);
        assert!(
            waiting.reason.starts_with("Usage cap until "),
            "{}",
            waiting.reason
        );
        // The window resets: the next reading lets autonomy go again by itself.
        env.clock.advance(Duration::minutes(1));
        env.reading(&s, "acct-worker", 5.0).await;
        env.beat(&s).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&s).await, Some(task.id));
        assert!(env.status(&s).await.waiting.is_none());
    }
);

store_matrix!(
    most_headroom_gets_the_offer,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let task = env.open(&author, "one").await;
        env.to(T0);
        let tight = env.session("tight").await;
        let roomy = env.session("roomy").await;
        env.set(&tight, "work.autonomy", json!("pickup")).await;
        env.idle(&tight, 40).await;
        env.idle(&roomy, 20).await;
        env.clock.advance(Duration::seconds(1));
        env.reading(&tight, "acct-tight", 70.0).await;
        env.reading(&roomy, "acct-roomy", 20.0).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.reserved_task(&roomy).await, Some(task.id));
    }
);

store_matrix!(
    own_work_first_no_new_task,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let mine = env.open(&author, "busy's own task").await;
        env.clock.advance(Duration::minutes(1));
        env.open(&author, "new work").await;
        env.to(T0);
        let busy = env.session("busy").await;
        let free = env.session("free").await;
        env.set(&busy, "work.autonomy", json!("pickup")).await;
        env.idle(&busy, 40).await;
        env.idle(&free, 20).await;
        env.clock.advance(Duration::seconds(1));
        // `busy` has most headroom, but a deferred wake about its own task waits.
        env.reading(&busy, "acct-busy", 1.0).await;
        env.store
            .defer_wake(&axle::store::PendingWake {
                session: busy.session.id,
                task: Some(mine.id),
                trigger: WakeTrigger::ReviewActivity,
                from: None,
                at: env.now(),
            })
            .await
            .unwrap();
        env.tick().await;
        assert_eq!(env.reserved_task(&busy).await, None);
        assert!(env.reserved_task(&free).await.is_some());
    }
);

store_matrix!(wake_now_routes_past_the_usage_cap, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let task = env.open(&author, "waits for headroom").await;
    env.to(T0);
    let s = env.session("worker").await;
    env.set(&s, "work.autonomy", json!("pickup")).await;
    env.idle(&s, 20).await;
    env.clock.advance(Duration::seconds(1));
    env.reading(&s, "acct-worker", 90.0).await;
    assert_eq!(env.tick().await.routed, 0);
    let project = s.agent.project_id.unwrap();
    assert_eq!(env.autonomy.wake_now(project).await.unwrap(), 1);
    assert_eq!(env.reserved_task(&s).await, Some(task.id));
    assert_eq!(env.routes(task.id, WakeTrigger::StartNow).await, 1);
});

store_matrix!(
    reoffer_waits_after_another_wake,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let task = env.open(&author, "offered, then started by hand").await;
        env.to(T0);
        let s = env.session("worker").await;
        env.set(&s, "work.autonomy", json!("pickup")).await;
        env.idle(&s, 20).await;
        assert_eq!(env.tick().await.routed, 1);
        // Past the 5-minute backoff, but a Start now went out a minute ago: it gets its sit.
        env.clock.advance(Duration::minutes(6));
        env.store
            .insert_wake_attempt(&WakeAttempt {
                id: uuid::Uuid::now_v7(),
                kind: WakeKind::Wake,
                trigger: WakeTrigger::StartNow,
                task_id: Some(task.id),
                session_id: Some(author.session.id),
                from_agent_id: None,
                runner_id: None,
                run_id: None,
                outcome: WakeOutcome::Sent,
                detail: None,
                pr_url: None,
                at: env.now() - Duration::minutes(1),
            })
            .await
            .unwrap();
        env.idle(&s, 20).await;
        assert_eq!(env.tick().await.routed, 0);
        env.clock.advance(Duration::minutes(15));
        env.idle(&s, 20).await;
        assert_eq!(env.tick().await.routed, 1);
        assert_eq!(env.routes(task.id, WakeTrigger::AutonomyPickup).await, 2);
    }
);
