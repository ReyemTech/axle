//! `claimable_tasks`: the set `claim_next_task` picks from, listed read-only.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{Eligibility, SessionId, Task, TaskStatus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::Store;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-27 9:00 UTC);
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

    async fn session_in(&self, project: Option<&str>, host: &str, harness: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: project.map(str::to_string),
                folder: None,
                host: host.into(),
                harness: harness.into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    async fn task(&self, by: &Resolved, title: &str, eligibility: Eligibility) -> Task {
        let t = self
            .svc
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: home(by),
                    title: title.into(),
                    eligibility,
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        // Distinct creation times, so the order is by age, not by id.
        self.clock.advance(Duration::seconds(1));
        t
    }

    async fn titles(&self, who: &Resolved, limit: u32) -> (Vec<String>, u64) {
        let c = self.svc.claimable(who, home(who), limit).await.unwrap();
        (c.tasks.into_iter().map(|t| t.title).collect(), c.total)
    }
}

fn home(r: &Resolved) -> axle::domain::ProjectId {
    r.project.as_ref().expect("has a project").id
}

store_matrix!(
    claimable_is_claim_nexts_set,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let claude = env.session_in(Some(PROJECT), "mac", "claude-code").await;
        let codex = env.session_in(Some(PROJECT), "mac", "codex").await;
        let other = env
            .session_in(Some("github.com/x/other"), "mac", "codex")
            .await;

        env.task(&claude, "a", Eligibility::default()).await;
        env.task(
            &claude,
            "codex only",
            Eligibility {
                harness: Some("codex".into()),
                host: None,
            },
        )
        .await;
        env.task(
            &claude,
            "linux only",
            Eligibility {
                harness: None,
                host: Some("linux".into()),
            },
        )
        .await;
        env.task(&claude, "b", Eligibility::default()).await;
        env.task(&other, "elsewhere", Eligibility::default()).await;

        // Oldest first, eligibility applied, other projects left out.
        assert_eq!(
            env.titles(&claude, 5).await,
            (vec!["a".into(), "b".into()], 2)
        );
        assert_eq!(
            env.titles(&codex, 5).await,
            (vec!["a".into(), "codex only".into(), "b".into()], 3)
        );
        // The cap limits the page, not the total.
        assert_eq!(env.titles(&codex, 1).await, (vec!["a".into()], 3));

        // Listing claims nothing: claim_next still takes the oldest, which then leaves the set.
        let next = env
            .svc
            .claim_next(&claude, home(&claude))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.title, "a");
        assert_eq!(env.titles(&claude, 5).await, (vec!["b".into()], 1));
        let a = env.store.get_task(next.id).await.unwrap().unwrap();
        assert_eq!(a.status, TaskStatus::Claimed);

        // An abandoned claim is back in the set once its lease expires, like claim_next.
        env.clock.advance(Duration::minutes(16));
        assert_eq!(
            env.titles(&claude, 5).await,
            (vec!["a".into(), "b".into()], 2)
        );
    }
);

store_matrix!(
    claimable_empty_and_homeless,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let me = env.session_in(Some(PROJECT), "mac", "codex").await;
        assert_eq!(env.titles(&me, 5).await, (Vec::<String>::new(), 0));
        env.task(&me, "x", Eligibility::default()).await;
        // A homeless caller is eligible for nothing in any project.
        let homeless = env.session_in(None, "mac", "codex").await;
        let c = env.svc.claimable(&homeless, home(&me), 5).await.unwrap();
        assert_eq!((c.tasks.len(), c.total), (0, 0));
    }
);
