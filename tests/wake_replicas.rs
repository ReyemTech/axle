//! Wake routing from two replicas on one Postgres database: each replica has its own
//! `WakeService` (its own in-process routing locks) over its own pool, as two `axl serve`
//! processes would. The cluster locks (`Store::cluster_lock`) and the guarded steer
//! reservation keep the wake caps and the one-steer rule across both.
#![cfg(feature = "pg-tests")]

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, Address, Eligibility, Importance, Message, MessageId, MessageKind, PlanState, ProjectId,
    SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus, TurnState, WakeChannel,
    WakeKind, WakeOutcome, WakeTrigger,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::wake::WakeService;
use axle::store::postgres::PostgresStore;
use axle::store::{AttemptQuery, ClusterLock, Store, TaskInsert};
use common::pg::TestSchema;
use sqlx::postgres::PgPoolOptions;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap()
}

/// A second store on `schema`, with a pool of its own, as another replica opens it.
async fn replica(schema: &TestSchema) -> Arc<dyn Store> {
    replica_with(schema, schema.options_as(common::APP_ROLE)).await
}

async fn replica_with(
    schema: &TestSchema,
    options: sqlx::postgres::PgConnectOptions,
) -> Arc<dyn Store> {
    let admin = schema.admin_pool().await;
    let runtime = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .expect("connect the second replica");
    let store = PostgresStore::from_pools(&admin, runtime)
        .await
        .expect("open the second replica");
    admin.close().await;
    Arc::new(store)
}

struct Env {
    a: Arc<dyn Store>,
    clock: Arc<TestClock>,
    wakes: [Arc<WakeService>; 2],
}

impl Env {
    async fn new(schema: &TestSchema, a: Arc<dyn Store>) -> Self {
        let b = replica(schema).await;
        let clock = Arc::new(TestClock::new(T0));
        let wake = |s: &Arc<dyn Store>| {
            Arc::new(WakeService::new(s.clone(), clock.clone(), &config()).with_idle_check(false))
        };
        let wakes = [wake(&a), wake(&b)];
        Self { a, clock, wakes }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session(&self, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.a,
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
                host: host.into(),
                harness: "codex".into(),
                session: SessionId::new(),
                token: common::token(&*self.a).await,
                folder: None,
            },
        )
        .await
        .unwrap()
    }

    async fn turn(&self, s: &Resolved, state: TurnState, channel: WakeChannel, ago: Duration) {
        self.a
            .report_turn(s.session.id, Some(state), Some(channel), self.now() - ago)
            .await
            .unwrap();
        self.a
            .touch_heartbeat(s.session.id, self.now())
            .await
            .unwrap();
    }

    async fn task(&self, project: ProjectId, title: &str) -> Task {
        let now = self.now();
        let task = Task {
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
            sanctioned: true,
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
        };
        let event = TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task.id,
            at: now,
            actor: Actor::Human,
            kind: TaskEventKind::Created,
            note: None,
            payload: None,
        };
        let first = Message {
            id: MessageId::new(),
            project_id: Some(project),
            from: Actor::Human,
            to: Address::Task(task.id),
            subject: Some(task.title.clone()),
            body: String::new(),
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::Message,
            options: Vec::new(),
        };
        assert_eq!(
            self.a
                .insert_task(&task, &[], None, None, &event, &first, &[])
                .await
                .unwrap(),
            TaskInsert::Inserted { sanctioned: true }
        );
        task
    }

    async fn sent(&self, session: SessionId) -> u32 {
        self.a
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: Some(session),
                task: None,
                from_agent: None,
                triggers: None,
                since: T0 - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
    }
}

/// Runs `body` with a fresh store and drops the schema afterwards, even on a panic.
async fn with_schema<F, Fut>(body: F)
where
    F: FnOnce(Arc<TestSchema>, Arc<dyn Store>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (store, schema) = common::pg_store().await;
    let schema = Arc::new(schema);
    let outcome = common::catch_body(body(schema.clone(), store)).await;
    Arc::into_inner(schema)
        .expect("the test body let go of its schema")
        .drop()
        .await;
    common::resume(outcome);
}

/// Six tasks, each routed from both replicas at once, compete for two idle sessions with an
/// automatic (non-human) trigger: every task routes at most once, and no session gets more
/// than the per-minute cap of one wake.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_routing_from_two_replicas_keeps_the_caps() {
    with_schema(|schema, store| async move {
        let env = Arc::new(Env::new(&schema, store).await);
        let s1 = env.session("one").await;
        let s2 = env.session("two").await;
        for s in [&s1, &s2] {
            env.turn(
                s,
                TurnState::Idle,
                WakeChannel::ClaudeSocket,
                Duration::seconds(30),
            )
            .await;
        }
        let project = s1.project.as_ref().unwrap().id;
        let mut tasks = Vec::new();
        for n in 0..6 {
            tasks.push(env.task(project, &format!("task {n}")).await);
        }
        let mut routes = Vec::new();
        for task in &tasks {
            for wake in &env.wakes {
                let (wake, task) = (wake.clone(), task.clone());
                routes.push(tokio::spawn(async move {
                    wake.route(&task, WakeTrigger::AutoStart, None).await
                }));
            }
        }
        for r in routes {
            r.await.unwrap().unwrap();
        }
        for task in &tasks {
            let routed = env
                .a
                .task_events(task.id)
                .await
                .unwrap()
                .iter()
                .filter(|e| e.kind == TaskEventKind::Routed)
                .count();
            assert!(routed <= 1, "{} routed {routed} times", task.title);
        }
        let (one, two) = (env.sent(s1.session.id).await, env.sent(s2.session.id).await);
        assert!(
            one <= 1 && two <= 1,
            "per-minute cap broken: {one} and {two}"
        );
        assert_eq!(one + two, 2, "both idle sessions were woken");
    })
    .await;
}

/// A busy Codex session gets the owner's direct message from both replicas, four times each,
/// at once: it is steered exactly once, and the rest wait for the turn to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_session_is_steered_once_across_replicas() {
    with_schema(|schema, store| async move {
        let env = Arc::new(Env::new(&schema, store).await);
        let s = env.session("busy").await;
        env.turn(
            &s,
            TurnState::Busy,
            WakeChannel::CodexAppServer,
            Duration::ZERO,
        )
        .await;
        let mut wakes = Vec::new();
        for _ in 0..4 {
            for wake in &env.wakes {
                let (wake, id) = (wake.clone(), s.session.id);
                wakes.push(tokio::spawn(async move {
                    wake.wake_session(id, WakeTrigger::DirectMessage).await
                }));
            }
        }
        let mut steered = 0;
        for w in wakes {
            if w.await.unwrap().unwrap().is_some() {
                steered += 1;
            }
        }
        assert_eq!(steered, 1, "one wake steered the turn");
        assert_eq!(env.sent(s.session.id).await, 1, "one steer logged as sent");
    })
    .await;
}

/// The routing lock of one project is held across replicas: while one store holds it, the
/// other's attempt waits until the guard drops; another project's lock is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cluster_locks_exclude_across_replicas_and_release_on_drop() {
    with_schema(|schema, a| async move {
        let b = replica(&schema).await;
        let p = ProjectId::new().to_string();
        let q = ProjectId::new().to_string();
        let held = a
            .cluster_lock(ClusterLock::WakeRouting, &[p.clone(), q.clone()])
            .await
            .unwrap();
        assert!(held.is_shared());
        // Another class with the same key is another lock.
        let merge = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            b.cluster_lock(ClusterLock::UiMerge, std::slice::from_ref(&p)),
        )
        .await
        .expect("another class is free")
        .unwrap();
        drop(merge);
        let other = ProjectId::new().to_string();
        let free = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            b.cluster_lock(ClusterLock::WakeRouting, &[other]),
        )
        .await
        .expect("another project is free")
        .unwrap();
        drop(free);

        // Keys in the other order wait for the same locks, never deadlock.
        let b2 = b.clone();
        let (p2, q2) = (p.clone(), q.clone());
        let waiter =
            tokio::spawn(async move { b2.cluster_lock(ClusterLock::WakeRouting, &[q2, p2]).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!waiter.is_finished(), "the other replica waits");
        drop(held);
        let got = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
            .await
            .expect("released when the guard dropped")
            .unwrap()
            .unwrap();
        drop(got);

        // A waiter cancelled mid-wait leaks nothing.
        let held = a
            .cluster_lock(ClusterLock::WakeRouting, std::slice::from_ref(&p))
            .await
            .unwrap();
        let b3 = b.clone();
        let p3 = p.clone();
        let cancelled =
            tokio::spawn(async move { b3.cluster_lock(ClusterLock::WakeRouting, &[p3]).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        cancelled.abort();
        let _ = cancelled.await;
        drop(held);
        let again = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            a.cluster_lock(ClusterLock::WakeRouting, std::slice::from_ref(&p)),
        )
        .await
        .expect("nothing leaked")
        .unwrap();
        drop(again);
    })
    .await;
}

/// Callers waiting on locks another replica holds do not keep lock-pool connections: with
/// more waiters than the pool has connections, a caller whose lock is free still gets it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiters_do_not_starve_free_locks() {
    with_schema(|schema, a| async move {
        let b = replica(&schema).await;
        let held: Vec<String> = (0..6).map(|_| ProjectId::new().to_string()).collect();
        let guard = a
            .cluster_lock(ClusterLock::WakeRouting, &held)
            .await
            .unwrap();
        let waiters: Vec<_> = held
            .iter()
            .map(|k| {
                let (b, k) = (b.clone(), k.clone());
                // Each lets go as soon as it has its lock: six guards held at once would need
                // more connections than the pool has.
                tokio::spawn(async move {
                    b.cluster_lock(ClusterLock::WakeRouting, &[k])
                        .await
                        .map(drop)
                })
            })
            .collect();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let free = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            b.cluster_lock(ClusterLock::WakeRouting, &[ProjectId::new().to_string()]),
        )
        .await
        .expect("a free lock is taken while six callers wait")
        .unwrap();
        drop(free);
        assert!(waiters.iter().all(|w| !w.is_finished()), "they still wait");
        drop(guard);
        for w in waiters {
            tokio::time::timeout(std::time::Duration::from_secs(10), w)
                .await
                .expect("each waiter gets its lock once released")
                .unwrap()
                .unwrap();
        }
    })
    .await;
}

/// A server or role that ends idle transactions (`idle_in_transaction_session_timeout`) does
/// not end a held cluster lock: it lasts as long as its guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_lock_outlives_the_idle_transaction_timeout() {
    with_schema(|schema, b| async move {
        let options = schema
            .options_as(common::APP_ROLE)
            .options([("idle_in_transaction_session_timeout", "200")]);
        let a = replica_with(&schema, options).await;
        let key = [ProjectId::new().to_string()];
        let held = a
            .cluster_lock(ClusterLock::WakeRouting, &key)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        let other = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            b.cluster_lock(ClusterLock::WakeRouting, &key),
        )
        .await;
        assert!(other.is_err(), "the lock is still held");
        drop(held);
        let again = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            b.cluster_lock(ClusterLock::WakeRouting, &key),
        )
        .await
        .expect("released with its guard")
        .unwrap();
        drop(again);
    })
    .await;
}
