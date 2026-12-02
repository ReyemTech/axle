//! The `metrics` store area: `metrics_counts`, the grouped counts `/metrics` reports as
//! scrape-time gauges.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Eligibility, HandoffBy, HandoffState, HandoffTrigger, ProjectId, SessionId, Task, TaskStatus,
    WakeTrigger,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::store::{Handoff, HandoffChange, MetricsCounts, NewHandoff, PendingWake, Store};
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
                task: None,
                context_percent: None,
                now: self.now(),
            })
            .await
            .unwrap()
            .expect("the session holds no live handoff")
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

        // Every session is live when the presence window reaches back to T0.
        let all = env.store.metrics_counts(now, T0).await.unwrap();
        assert_eq!(all.live_sessions, 3);
    }
);
