//! The `metrics` store area: `metrics_counts`, the grouped counts `/metrics` reports as
//! scrape-time gauges, and `db_stats`, the pool, table-size and WAL readings.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Eligibility, HandoffBy, HandoffState, HandoffTrigger, ProjectId, SessionId, Task, TaskStatus,
    WakeTrigger,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::store::{
    Delegation, DelegationDispatch, DelegationStatus, GROWING_TABLES, Handoff, HandoffChange,
    MetricsCounts, NewHandoff, PendingWake, Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-02 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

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

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session(&self) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
                folder: None,
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    /// A task in `by`'s project: the human's **Start now** (sanctioned, so the wake queue
    /// holds it) or an agent's own (not sanctioned).
    async fn task(&self, by: &Resolved, start_now: bool) -> Task {
        let caller = if start_now {
            Caller::Human
        } else {
            Caller::Agent(by)
        };
        self.svc
            .create(
                caller,
                NewTask {
                    project_id: project_of(by),
                    title: "count me".into(),
                    eligibility: Eligibility::default(),
                    requires_plan: Some(false),
                    start_now,
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn handoff(&self, by: &Resolved) -> Handoff {
        self.store
            .create_handoff(&NewHandoff {
                session: by.session.id,
                agent: by.agent.id,
                project: project_of(by),
                trigger: HandoffTrigger::Human,
                by: HandoffBy::Human,
                origin: None,
                task: None,
                context_percent: None,
                detail: None,
                now: self.now(),
            })
            .await
            .unwrap()
            .expect("the session holds no live handoff")
    }

    async fn delegate(&self, by: &Resolved) -> Delegation {
        self.store
            .record_delegation(&DelegationDispatch {
                session: by.session.id,
                agent: by.agent.id,
                project: by.project.as_ref().map(|p| p.id),
                call_id: None,
                description: "count me",
                brief: "count me",
                model: None,
                subagent_type: None,
                isolation: None,
                task_hints: &[],
                launch: None,
                now: self.now(),
            })
            .await
            .unwrap()
    }

    async fn cancel(&self, h: &Handoff) {
        self.store
            .transition_handoff(
                h.id,
                &[HandoffState::Requested],
                &HandoffChange::to(HandoffState::Cancelled, self.now()),
            )
            .await
            .unwrap()
            .expect("cancelled");
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

store_matrix!(
    metrics_counts_empty_store,
    |store: Arc<dyn Store>| async move {
        let counts = store
            .metrics_counts(T0, T0 - Duration::seconds(90))
            .await
            .unwrap();
        assert_eq!(counts, MetricsCounts::default());
    }
);

store_matrix!(
    metrics_counts_group_by_status,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        // Two sessions start at T0; their first handoffs end at T0, so by T0 + 25 h they are
        // older than the 24 h window. One stays live (requested) however old it gets.
        let old = env.session().await;
        let waiting = env.session().await;
        let first = env.handoff(&old).await;
        env.cancel(&first).await;
        env.handoff(&waiting).await;
        // Active since T0, so quiet by T0 + 25 h.
        env.delegate(&old).await;

        env.clock.advance(Duration::hours(25));
        let live = env.session().await;
        // A second handoff of `old`, cancelled within the window.
        let second = env.handoff(&old).await;
        env.cancel(&second).await;

        // Four tasks: two sanctioned open (queued), one open the human has not sanctioned
        // (not queued) and one claimed under a live lease (not queued).
        env.task(&live, true).await;
        env.task(&live, true).await;
        env.task(&live, false).await;
        let claimed = env.task(&live, false).await;
        match env.svc.claim(&live, claimed.id).await.unwrap() {
            ClaimOutcome::Claimed(_) => {}
            other => panic!("expected Claimed, got {other:?}"),
        }

        env.store
            .defer_wake(&PendingWake {
                session: waiting.session.id,
                task: None,
                trigger: WakeTrigger::HumanPost,
                from: None,
                at: env.now(),
            })
            .await
            .unwrap();

        // One active now, and one the human released (lost).
        env.delegate(&live).await;
        let released = env.delegate(&live).await;
        env.store
            .release_delegation(released.id, env.now())
            .await
            .unwrap()
            .expect("released");

        let now = env.now();
        let counts = env
            .store
            .metrics_counts(now, now - Duration::seconds(90))
            .await
            .unwrap();
        assert_eq!(
            counts.tasks,
            vec![(TaskStatus::Claimed, 1), (TaskStatus::Open, 3)]
        );
        assert_eq!(counts.queued_tasks, 2);
        assert_eq!(
            counts.queued_tasks,
            env.store.list_queued(now).await.unwrap().len() as u64,
            "queued counts the rule list_queued lists by"
        );
        assert_eq!(counts.pending_wakes, 1);
        assert_eq!(
            counts.live_sessions, 1,
            "only the session started at T0 + 25 h"
        );
        assert_eq!(
            counts.handoffs,
            vec![(HandoffState::Cancelled, 1), (HandoffState::Requested, 1)],
            "the live handoff counts at any age, a terminal one only within 24 h"
        );

        assert_eq!(
            counts.delegations,
            vec![
                (DelegationStatus::Active, 1),
                (DelegationStatus::Lost, 1),
                (DelegationStatus::Quiet, 1),
            ],
            "stored active ones split by QUIET_AFTER, lost ones count too"
        );

        // Every session is live when the presence window reaches back to T0.
        let all = env.store.metrics_counts(now, T0).await.unwrap();
        assert_eq!(all.live_sessions, 3);
    }
);

store_matrix!(db_stats_reports_pool_rows_and_wal, |store: Arc<
    dyn Store,
>| async move {
    let waits = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = waits.clone();
    store.observe_pool_acquire(Arc::new(move |_| {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    for i in 0..3 {
        store
            .insert_outbox("TaskChanged", None, &serde_json::json!({ "i": i }), T0)
            .await
            .unwrap();
    }
    assert!(
        waits.load(std::sync::atomic::Ordering::SeqCst) >= 3,
        "every checkout reports its wait"
    );

    // Without row counts it runs no query: nothing checked out, no rows.
    let before = waits.load(std::sync::atomic::Ordering::SeqCst);
    let quick = store.db_stats(false).await.unwrap();
    assert_eq!(waits.load(std::sync::atomic::Ordering::SeqCst), before);
    assert_eq!(quick.table_rows, None);
    assert!(quick.pool_size >= 1, "{quick:?}");
    assert!(quick.pool_idle <= quick.pool_size, "{quick:?}");
    assert!(quick.pool_max >= quick.pool_size, "{quick:?}");

    let full = store.db_stats(true).await.unwrap();
    let rows = full.table_rows.expect("asked for rows");
    let names: Vec<&str> = rows.iter().map(|(t, _)| *t).collect();
    assert_eq!(names, GROWING_TABLES);
    match full.sqlite_wal_bytes {
        // SQLite (a file in WAL mode): exact counts in the scope.
        Some(wal) => {
            assert!(wal > 0, "the writes went through the WAL");
            assert_eq!(rows[0], ("outbox", 3));
            assert_eq!(rows[1], ("messages", 0));
        }
        // Postgres: the statistics collector's estimate, which lags the writes by up
        // to its flush interval, so only its shape is checked.
        None => assert!(rows.iter().all(|(_, n)| *n < 1_000_000)),
    }
});
