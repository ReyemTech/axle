//! The lifecycle policy through the builder: a policy changes the lease and the plan gate
//! and can refuse a release; the guard rails hold against a hostile one.

use super::*;
use axle::clock::{Clock, TestClock};
use axle::domain::{SessionId, Task, TaskStatus};
use axle::embed::policy::{
    LifecyclePolicy, MAX_LEASE, MIN_LEASE, PlanGateInput, PolicyCtx, ReleaseBy, StallDecision,
    StallInput,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskError};
use time::macros::datetime;

pub(super) const T0: time::OffsetDateTime = datetime!(2026-12-01 9:00 UTC);

/// A policy with a fixed lease, a forced plan gate and no releases by owners.
struct Strict {
    lease: time::Duration,
}

impl LifecyclePolicy for Strict {
    fn lease_ttl(&self, _: &PolicyCtx, _: time::Duration) -> time::Duration {
        self.lease
    }

    fn requires_plan(&self, _: &PolicyCtx, _: &PlanGateInput) -> bool {
        true
    }

    fn may_release(&self, _: &PolicyCtx, _: &Task, by: ReleaseBy) -> bool {
        by == ReleaseBy::Human
    }
}

pub(super) struct Env {
    pub(super) scope: ScopeContext,
    pub(super) clock: Arc<TestClock>,
}

impl Env {
    pub(super) async fn new(policy: Option<Arc<dyn LifecyclePolicy>>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let mut b = builder().await.with_clock(clock.clone());
        if let Some(p) = policy {
            b = b.with_lifecycle_policy(p);
        }
        let server = b.build().unwrap();
        let scope = server.context().scopes()[0].clone();
        Self { scope, clock }
    }

    pub(super) async fn agent(&self) -> Resolved {
        self.agent_on("mbp").await
    }

    pub(super) async fn agent_on(&self, host: &str) -> Resolved {
        let store = self.scope.store();
        let token = axle::domain::TokenId::new();
        store
            .insert_token(token, "test", &format!("hash-{token}"), T0)
            .await
            .unwrap();
        IdentityService::resolve(
            &**store,
            &*self.clock,
            IdentityInput {
                project_key: Some("github.com/acme/a".into()),
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
                folder: None,
            },
        )
        .await
        .unwrap()
    }

    async fn create(&self, a: &Resolved, requires_plan: Option<bool>) -> Task {
        self.scope
            .tasks()
            .create(
                Caller::Human,
                NewTask {
                    project_id: a.agent.project_id.unwrap(),
                    title: "work".into(),
                    requires_plan,
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    pub(super) async fn claimed(&self, a: &Resolved) -> Task {
        let task = self.create(a, Some(false)).await;
        match self.scope.tasks().claim(a, task.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("not claimed: {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_policy_sets_the_lease_of_a_claim() {
    let env = Env::new(Some(Arc::new(Strict {
        lease: time::Duration::hours(2),
    })))
    .await;
    let a = env.agent().await;
    let task = env.claimed(&a).await;
    assert_eq!(task.lease_expires_at, Some(T0 + time::Duration::hours(2)));
}

#[tokio::test]
async fn the_builtin_lease_is_the_configured_one() {
    let env = Env::new(None).await;
    let a = env.agent().await;
    let task = env.claimed(&a).await;
    assert_eq!(
        task.lease_expires_at,
        Some(T0 + config().lease_ttl),
        "AXL_LEASE_TTL, unchanged"
    );
}

#[tokio::test]
async fn a_hostile_lease_is_clamped() {
    for (asked, got) in [
        (time::Duration::seconds(1), MIN_LEASE),
        (time::Duration::days(1000), MAX_LEASE),
    ] {
        let env = Env::new(Some(Arc::new(Strict { lease: asked }))).await;
        let a = env.agent().await;
        let task = env.claimed(&a).await;
        assert_eq!(task.lease_expires_at, Some(T0 + got), "asked {asked}");
    }
}

#[tokio::test]
async fn a_policy_decides_the_plan_gate() {
    let env = Env::new(Some(Arc::new(Strict {
        lease: time::Duration::hours(1),
    })))
    .await;
    let a = env.agent().await;
    assert!(env.create(&a, None).await.requires_plan);
    let builtin = Env::new(None).await;
    let b = builtin.agent().await;
    assert!(
        !builtin.create(&b, None).await.requires_plan,
        "the default is off"
    );
}

#[tokio::test]
async fn a_policy_can_refuse_a_release_but_never_grant_one() {
    let env = Env::new(Some(Arc::new(Strict {
        lease: time::Duration::hours(1),
    })))
    .await;
    let a = env.agent().await;
    let task = env.claimed(&a).await;
    let refused = env.scope.tasks().release(&a, task.id, None).await;
    assert!(
        matches!(refused, Err(TaskError::ReleaseRefused)),
        "{refused:?}"
    );
    let still = env.scope.store().get_task(task.id).await.unwrap().unwrap();
    // (This policy's plan gate put the claim in `planning`.)
    assert_eq!(still.status, TaskStatus::Planning);
    assert_eq!(still.owner_session_id, Some(a.session.id));
    // The human's force release is allowed by this policy.
    let released = env.scope.tasks().force_release(task.id).await.unwrap();
    assert_eq!(released.status, TaskStatus::Open);

    // A permissive policy (the built-in) still cannot let a non-owner release.
    let open = Env::new(None).await;
    let owner = open.agent().await;
    let other = open.agent_on("other-host").await;
    let task = open.claimed(&owner).await;
    let r = open.scope.tasks().release(&other, task.id, None).await;
    assert!(matches!(r, Err(TaskError::NotOwner)), "{r:?}");
}

/// A policy that releases every quiet blocked holder after an hour, whatever the setting.
struct Eager;

impl LifecyclePolicy for Eager {
    fn stall(&self, _: &PolicyCtx, input: &StallInput) -> StallDecision {
        if input.status == TaskStatus::Blocked && input.quiet >= time::Duration::hours(1) {
            StallDecision::Release
        } else {
            StallDecision::Nothing
        }
    }
}

/// Blocks a claimed task, lets two hours pass and runs the stale-holder check once with
/// `work.stall_release_hours` at 0 (its value until the setting ships). Returns the task.
async fn stale_pass(env: &Env) -> Task {
    let a = env.agent().await;
    let task = env.claimed(&a).await;
    env.scope
        .tasks()
        .block(&a, task.id, "waiting")
        .await
        .unwrap();
    env.clock.advance(time::Duration::hours(2));
    let store = env.scope.store();
    let now = env.clock.now();
    for h in axle::service::stalls::stale_holders(&**store)
        .await
        .unwrap()
    {
        let decision = env
            .scope
            .tasks()
            .stall_decision(h.task.project_id, &h.input(now, 0));
        axle::service::stalls::apply(env.scope.tasks(), &h, decision)
            .await
            .unwrap();
    }
    store.get_task(task.id).await.unwrap().unwrap()
}

#[tokio::test]
async fn a_policy_can_release_a_stale_holder() {
    let env = Env::new(Some(Arc::new(Eager))).await;
    let task = stale_pass(&env).await;
    assert_eq!(task.status, TaskStatus::Open);
    assert_eq!(task.owner_session_id, None);

    let builtin = Env::new(None).await;
    let kept = stale_pass(&builtin).await;
    assert_eq!(
        kept.status,
        TaskStatus::Blocked,
        "the built-in does nothing at 0"
    );
}
