//! The task lifecycle policy: the decision points where the services read a constant or a
//! setting and then branch (spec "Seam 6: task lifecycle policy", layer 2).
//!
//! A policy returns a decision; the services apply it through the same guarded transitions
//! they always use, so a decision that lost a race (the task moved meanwhile) is refused by
//! the store like any other. A policy cannot add a status, add a transition or write task
//! state. [`BuiltinPolicy`] is today's behaviour: every default method of
//! [`LifecyclePolicy`] is the code the services ran before the seam existed.
//!
//! Embedders reach this module through `axle::embed` (`ServerBuilder::with_lifecycle_policy`).

use std::sync::{Arc, RwLock};

use time::Duration;

use crate::delivery::engine::model::PrSnapshot;
use crate::domain::{ProjectId, ScopeId, Task, TaskStatus};
use crate::service::autonomy::rules::{ResumeAction, ResumeInput, resume_decision};
use crate::service::handoff::rules::{ContextInput, Mode as ResetMode, context_due, task_done_due};

/// The shortest lease a policy may give (a guard rail; the built-in lease is never clamped).
pub const MIN_LEASE: Duration = Duration::minutes(1);
/// The longest lease a policy may give.
pub const MAX_LEASE: Duration = Duration::hours(24);

/// Where a decision is made: the scope and, when the decision is about one task or one new
/// task, its project. Settings a decision reads are in its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PolicyCtx {
    pub scope: Option<ScopeId>,
    pub project: Option<ProjectId>,
}

impl PolicyCtx {
    pub fn new(scope: Option<ScopeId>, project: Option<ProjectId>) -> Self {
        Self { scope, project }
    }
}

/// What the plan gate of a new task looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanGateInput {
    /// What the creator asked for (`requires_plan`), if anything.
    pub asked: Option<bool>,
    /// The project's `work.require_plan_default`. Read only when nothing was asked (so a
    /// create that names its gate costs no settings read); otherwise it repeats `asked`.
    pub project_default: bool,
}

impl PlanGateInput {
    pub fn new(asked: Option<bool>, project_default: bool) -> Self {
        Self {
            asked,
            project_default,
        }
    }
}

/// Who is giving a task back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReleaseBy {
    /// The owner (`task_release`); the store still checks that the caller holds it.
    Owner,
    /// The human's force release; agents can never force-release.
    Human,
}

/// What the task-done handoff trigger looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TaskDoneInput {
    /// `handoff.enabled`.
    pub enabled: bool,
    /// `handoff.on_task_done`.
    pub on_task_done: bool,
    /// How the session would be reset.
    pub mode: ResetMode,
    /// The session holds another task.
    pub holds_other: bool,
}

impl TaskDoneInput {
    pub fn new(enabled: bool, on_task_done: bool, mode: ResetMode, holds_other: bool) -> Self {
        Self {
            enabled,
            on_task_done,
            mode,
            holds_other,
        }
    }
}

/// Which handoff trigger is asking.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum HandoffInput<'a> {
    /// A fresh context reading (`handoff.on_context`).
    Context(&'a ContextInput),
    /// The session's task finished (`handoff.on_task_done`).
    TaskDone(&'a TaskDoneInput),
}

/// What the stale-holder check looks at for one held `blocked`, `review` or `delivering` task
/// (`service::stalls::stale_holders`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StallInput {
    pub status: TaskStatus,
    /// How long no session of the holder's agent made a tool call.
    pub quiet: Duration,
    /// `work.stall_release_hours` (0: never release).
    pub release_hours: u32,
    /// The holder's worktree has work no other host can reach: a workspace is recorded, no
    /// clean push is, and no PR is open.
    pub unpushed: bool,
    /// The task's current PR is open and conflicts with its base or fails CI.
    pub pr_needs_work: bool,
}

impl StallInput {
    pub fn new(status: TaskStatus, quiet: Duration, release_hours: u32, unpushed: bool) -> Self {
        Self {
            status,
            quiet,
            release_hours,
            unpushed,
            pr_needs_work: false,
        }
    }

    pub fn with_pr_needs_work(mut self, needs_work: bool) -> Self {
        self.pr_needs_work = needs_work;
        self
    }
}

/// What to do about a stale holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StallDecision {
    /// Leave the task with its holder.
    Nothing,
    /// Take the task from its holder and reopen it (`TaskService::release_stale_holder`).
    Release,
    /// Leave the task, and tell the human once in a high-importance note
    /// (`TaskService::escalate_stale_holder`).
    Escalate,
}

/// The built-in stall decision, once the holder has been quiet for `release_hours` (never at
/// 0): release a `blocked` task, and a `review` or `delivering` one whose PR conflicts or
/// fails CI. Unpushed work is never released: the human is told instead.
pub fn stall_decision(input: &StallInput) -> StallDecision {
    let due = input.release_hours > 0
        && input.quiet >= Duration::hours(i64::from(input.release_hours))
        && match input.status {
            TaskStatus::Blocked => true,
            TaskStatus::Review | TaskStatus::Delivering => input.pr_needs_work,
            _ => false,
        };
    match (due, input.unpushed) {
        (false, _) => StallDecision::Nothing,
        (true, false) => StallDecision::Release,
        (true, true) => StallDecision::Escalate,
    }
}

/// The lifecycle decisions a deployment may change. Every method is synchronous and pure
/// over its inputs; each default is the built-in behaviour, so a policy overrides only what
/// it changes (or calls `BuiltinPolicy` to fall back).
///
/// Guard rails the core keeps whatever a policy answers: a lease is between [`MIN_LEASE`]
/// and [`MAX_LEASE`]; `may_auto_complete` is asked only after the built-in criteria passed
/// (it can only narrow); `may_release` cannot let a caller release a task it does not hold
/// (the guarded transition checks ownership), and force release stays human-only.
pub trait LifecyclePolicy: Send + Sync {
    /// The lease for a claimed or renewed task that sets no TTL of its own (a task's own
    /// `lease_ttl` still wins). `configured` is `AXL_LEASE_TTL`. Asked per scope (`ctx`
    /// has no project): a heartbeat renews every lease of a session in one write.
    fn lease_ttl(&self, ctx: &PolicyCtx, configured: Duration) -> Duration {
        let _ = ctx;
        configured
    }

    /// Autonomy resume: whether to nudge an idle owner now, wait, or stop after the last
    /// unanswered nudge (`autonomy::rules::resume_decision`, with `gap` and
    /// `work.autonomy_max_nudges` in the input).
    fn resume(&self, ctx: &PolicyCtx, input: &ResumeInput) -> ResumeAction {
        let _ = ctx;
        resume_decision(input)
    }

    /// Whether a new task requires a plan before work starts: what the creator asked, else
    /// the project's `work.require_plan_default`. A step subtask its parent's holder creates
    /// under a sanctioned parent needs no plan regardless (the covering rule).
    fn requires_plan(&self, ctx: &PolicyCtx, input: &PlanGateInput) -> bool {
        let _ = ctx;
        input.asked.unwrap_or(input.project_default)
    }

    /// Extra conditions before the delivery engine's auto-complete completes `task` from
    /// `pr`. Asked only when the built-in criteria hold; `false` holds it back.
    fn may_auto_complete(&self, ctx: &PolicyCtx, task: &Task, pr: &PrSnapshot) -> bool {
        let _ = (ctx, task, pr);
        true
    }

    /// Whether `task` may be given back by `by`. `false` refuses the release.
    fn may_release(&self, ctx: &PolicyCtx, task: &Task, by: ReleaseBy) -> bool {
        let _ = (ctx, task, by);
        true
    }

    /// What to do about a `blocked`, `review` or `delivering` task whose holder's agent has been quiet
    /// (`stall_decision`). The store still refuses a release while the task waits on the human
    /// or another task, or once any session of the holder's agent made a tool call.
    fn stall(&self, ctx: &PolicyCtx, input: &StallInput) -> StallDecision {
        let _ = ctx;
        stall_decision(input)
    }

    /// Whether a handoff trigger asks the session to save its context now
    /// (`handoff::rules::context_due` and `task_done_due`).
    fn handoff(&self, ctx: &PolicyCtx, input: &HandoffInput<'_>) -> bool {
        let _ = ctx;
        match input {
            HandoffInput::Context(i) => context_due(i),
            HandoffInput::TaskDone(i) => {
                task_done_due(i.enabled, i.on_task_done, &i.mode, i.holds_other)
            }
        }
    }
}

/// Today's behaviour: every method is the trait's default.
#[derive(Debug, Clone, Copy, Default)]
pub struct BuiltinPolicy;

impl LifecyclePolicy for BuiltinPolicy {}

/// The fleet's tier limits (fleets design, "Tier limits (SaaS seams)"): a sibling of
/// [`LifecyclePolicy`] taking the same [`PolicyCtx`]. The policy returns numbers; the store
/// enforces them inside the guarded queue and claim statements, so they hold under races.
pub trait FleetPolicy: Send + Sync {
    /// Limits applied to autonomy's run admission and to claims in this scope.
    fn fleet_limits(&self, ctx: &PolicyCtx) -> FleetLimits {
        let _ = ctx;
        FleetLimits::default()
    }
}

/// What [`FleetPolicy::fleet_limits`] returns. `None` is unlimited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FleetLimits {
    /// Live runs of every placement at once: a claim waits while the scope holds this many
    /// claimed, preparing or running runs, and autonomy queues no run past this many live.
    pub max_concurrent_runs: Option<u32>,
}

impl FleetLimits {
    pub fn new(max_concurrent_runs: Option<u32>) -> Self {
        Self {
            max_concurrent_runs,
        }
    }
}

/// Self-hosted: no limits.
#[derive(Debug, Clone, Copy, Default)]
pub struct BuiltinFleetPolicy;

impl FleetPolicy for BuiltinFleetPolicy {}

/// The policy a state's services share, and the scope its decisions are made in. Cheap to
/// read; replaced by `AppState::with_lifecycle_policy` and told the scope by
/// `AppState::with_scope_id`.
pub struct Lifecycle {
    policy: RwLock<Arc<dyn LifecyclePolicy>>,
    fleet: RwLock<Arc<dyn FleetPolicy>>,
    scope: RwLock<Option<ScopeId>>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self::builtin()
    }
}

impl std::fmt::Debug for Lifecycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lifecycle").finish_non_exhaustive()
    }
}

impl Lifecycle {
    pub fn builtin() -> Self {
        Self::new(Arc::new(BuiltinPolicy))
    }

    pub fn new(policy: Arc<dyn LifecyclePolicy>) -> Self {
        Self {
            policy: RwLock::new(policy),
            fleet: RwLock::new(Arc::new(BuiltinFleetPolicy)),
            scope: RwLock::new(None),
        }
    }

    pub fn set_policy(&self, policy: Arc<dyn LifecyclePolicy>) {
        *self.policy.write().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    pub fn set_fleet_policy(&self, policy: Arc<dyn FleetPolicy>) {
        *self.fleet.write().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// The fleet policy's limits for `project` (or the whole scope).
    pub fn fleet_limits(&self, project: Option<ProjectId>) -> FleetLimits {
        let policy = self.fleet.read().unwrap_or_else(|e| e.into_inner()).clone();
        policy.fleet_limits(&self.ctx(project))
    }

    /// Records the scope the services' store serves. The first scope set stays: a state
    /// cloned and given another scope still shares these services, whose store (and so
    /// whose decisions) belong to the first scope.
    pub fn set_scope(&self, scope: Option<ScopeId>) {
        let mut current = self.scope.write().unwrap_or_else(|e| e.into_inner());
        match (*current, scope) {
            (None, _) => *current = scope,
            (Some(had), Some(asked)) if had != asked => eprintln!(
                "axl: lifecycle policy: these services already serve scope {had}; keeping it \
                 for their decisions (build a separate AppState for scope {asked})"
            ),
            _ => {}
        }
    }

    pub fn policy(&self) -> Arc<dyn LifecyclePolicy> {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The context of a decision about `project` (or the whole scope).
    pub fn ctx(&self, project: Option<ProjectId>) -> PolicyCtx {
        PolicyCtx::new(
            *self.scope.read().unwrap_or_else(|e| e.into_inner()),
            project,
        )
    }

    /// The policy's lease for a task without its own TTL, inside the guard rails: a lease
    /// other than `configured` is clamped to [`MIN_LEASE`]..=[`MAX_LEASE`].
    pub fn lease_ttl(&self, configured: Duration) -> Duration {
        clamp_lease(
            self.policy().lease_ttl(&self.ctx(None), configured),
            configured,
        )
    }

    pub fn resume(&self, project: ProjectId, input: &ResumeInput) -> ResumeAction {
        self.policy().resume(&self.ctx(Some(project)), input)
    }

    pub fn requires_plan(&self, project: ProjectId, input: &PlanGateInput) -> bool {
        self.policy().requires_plan(&self.ctx(Some(project)), input)
    }

    pub fn may_auto_complete(&self, task: &Task, pr: &PrSnapshot) -> bool {
        self.policy()
            .may_auto_complete(&self.ctx(Some(task.project_id)), task, pr)
    }

    pub fn may_release(&self, task: &Task, by: ReleaseBy) -> bool {
        self.policy()
            .may_release(&self.ctx(Some(task.project_id)), task, by)
    }

    pub fn stall(&self, project: ProjectId, input: &StallInput) -> StallDecision {
        self.policy().stall(&self.ctx(Some(project)), input)
    }

    pub fn handoff(&self, project: Option<ProjectId>, input: &HandoffInput<'_>) -> bool {
        self.policy().handoff(&self.ctx(project), input)
    }
}

/// `decided` within the guard rails. The configured lease itself is never clamped, so a
/// server whose `AXL_LEASE_TTL` is outside the bounds keeps it under the built-in policy.
pub fn clamp_lease(decided: Duration, configured: Duration) -> Duration {
    if decided == configured {
        decided
    } else {
        decided.clamp(MIN_LEASE, MAX_LEASE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_guard_rails_clamp_only_a_changed_lease() {
        let configured = Duration::seconds(5);
        assert_eq!(clamp_lease(configured, configured), configured);
        assert_eq!(clamp_lease(Duration::ZERO, configured), MIN_LEASE);
        assert_eq!(clamp_lease(Duration::days(30), configured), MAX_LEASE);
        assert_eq!(
            clamp_lease(Duration::minutes(30), configured),
            Duration::minutes(30)
        );
    }

    #[test]
    fn the_builtin_fleet_policy_has_no_limits_and_a_set_one_is_asked() {
        struct Two;
        impl FleetPolicy for Two {
            fn fleet_limits(&self, _: &PolicyCtx) -> FleetLimits {
                FleetLimits::new(Some(2))
            }
        }
        let l = Lifecycle::builtin();
        assert_eq!(l.fleet_limits(None), FleetLimits::default());
        assert_eq!(l.fleet_limits(None).max_concurrent_runs, None);
        l.set_fleet_policy(Arc::new(Two));
        assert_eq!(l.fleet_limits(None).max_concurrent_runs, Some(2));
    }

    #[test]
    fn the_first_scope_stays() {
        let l = Lifecycle::builtin();
        let (a, b) = (ScopeId::new(), ScopeId::new());
        l.set_scope(Some(a));
        l.set_scope(Some(b));
        assert_eq!(l.ctx(None).scope, Some(a));
    }

    #[test]
    fn builtin_stall_releases_quiet_holders_when_enabled() {
        let h = |n| Duration::hours(n);
        let d = |status, quiet, hours, unpushed| {
            stall_decision(&StallInput::new(status, quiet, hours, unpushed))
        };
        assert_eq!(
            d(TaskStatus::Blocked, h(24), 24, false),
            StallDecision::Release
        );
        assert_eq!(
            d(TaskStatus::Blocked, h(23), 24, false),
            StallDecision::Nothing
        );
        assert_eq!(
            d(TaskStatus::Blocked, h(999), 0, false),
            StallDecision::Nothing
        );
        assert_eq!(
            d(TaskStatus::Blocked, h(48), 24, true),
            StallDecision::Escalate
        );
        assert_eq!(
            d(TaskStatus::Review, h(48), 24, false),
            StallDecision::Nothing
        );
        for status in [TaskStatus::Review, TaskStatus::Delivering] {
            let needs_work = |quiet| {
                stall_decision(&StallInput::new(status, quiet, 24, false).with_pr_needs_work(true))
            };
            assert_eq!(needs_work(h(24)), StallDecision::Release);
            assert_eq!(needs_work(h(23)), StallDecision::Nothing);
        }
        assert_eq!(
            d(TaskStatus::Claimed, h(48), 24, false),
            StallDecision::Nothing
        );
    }

    #[test]
    fn builtin_plan_gate_is_asked_else_default() {
        let p = BuiltinPolicy;
        let ctx = PolicyCtx::new(None, None);
        assert!(p.requires_plan(&ctx, &PlanGateInput::new(None, true)));
        assert!(!p.requires_plan(&ctx, &PlanGateInput::new(Some(false), true)));
        assert!(p.requires_plan(&ctx, &PlanGateInput::new(Some(true), false)));
    }
}
