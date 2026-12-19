//! Stalled work (docs/superpowers/specs/2026-11-29-delegations-design.md, step 3): an open
//! delegation or a claimed task with no activity for its project's `work.stall_minutes`.
//! Computed on each read of Needs you, never stored. The human's snoozes and dismissals of a
//! stalled card are Needs you hides (`ui::needs`), not this module's.
//!
//! - A delegation's activity is its `last_activity_at`. A delegation whose linked task is
//!   `done` or `cancelled`, or whose task's PR is merged or closed, is finished work, not a
//!   stall, whatever its stored status.
//! - A claimed task's is the latest of its owner session's last tool call (an MCP call or a
//!   hook event), its last event and its last thread post.
//!
//! Needs you's own history events (a card hidden or restored) are not activity.

use std::collections::{HashMap, HashSet};

use time::{Duration, OffsetDateTime};

use crate::domain::{
    Actor, Address, CiState, DelegationId, Importance, PrState, ProjectId, Task, TaskId, TaskPr,
    TaskStatus, WaitingOn, Workspace,
};
use crate::service::lifecycle::{StallDecision, StallInput};
use crate::service::messages::{MessageError, MessageService, NewMessage};
use crate::service::settings::AllEffective;
use crate::service::tasks::{TaskError, TaskService};
use crate::store::{
    Delegation, StallKind, Store, StoreError, StoreResult, TaskActivity, TaskFilter,
};

/// One stalled delegation or task.
#[derive(Debug, Clone)]
pub struct Stall {
    pub kind: StallKind,
    /// The delegation's or the task's id.
    pub id: uuid::Uuid,
    /// The stalled task, or the task a stalled delegation is linked to.
    pub task: Option<Task>,
    pub delegation: Option<Delegation>,
    /// Whose setting applied (`None`: the owner's defaults).
    pub project: Option<ProjectId>,
    /// The last activity seen.
    pub since: OffsetDateTime,
    /// The `work.stall_minutes` that applied.
    pub minutes: i64,
}

/// Every stalled delegation and claimed task, the longest-quiet first.
pub async fn stalls(
    store: &dyn Store,
    all: &AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<Stall>> {
    let claimed = store
        .list_tasks(&TaskFilter {
            status: Some(TaskStatus::Claimed),
            ..TaskFilter::default()
        })
        .await?;
    stalls_among(store, all, now, claimed).await
}

/// `stalls`, with the claimed tasks (every project) already read.
pub async fn stalls_among(
    store: &dyn Store,
    all: &AllEffective,
    now: OffsetDateTime,
    claimed: Vec<Task>,
) -> StoreResult<Vec<Stall>> {
    let limit = |project: Option<ProjectId>| all.get(project).stall_minutes();
    let mut out = Vec::new();
    let mut tasks: HashMap<TaskId, Option<Task>> = HashMap::new();
    let open = store.open_delegations(now).await?;
    let linked: Vec<TaskId> = open.iter().filter_map(|d| d.task_id).collect();
    let pr_closed: HashSet<TaskId> = if linked.is_empty() {
        HashSet::new()
    } else {
        // Closed when the task's current PR is: no PR of its stack is still open.
        crate::store::current_by_task(&store.task_prs(&linked).await?)
            .into_values()
            .filter(|p| matches!(p.state, PrState::Merged | PrState::Closed))
            .map(|p| p.task_id)
            .collect()
    };

    // The delegations' tasks not among `claimed`, in one read.
    let missing: Vec<TaskId> = open
        .iter()
        .filter_map(|d| d.task_id)
        .filter(|t| !tasks.contains_key(t))
        .collect();
    if !missing.is_empty() {
        let found = store.get_tasks(&missing).await?;
        for t in missing {
            tasks.insert(t, found.iter().find(|f| f.id == t).cloned());
        }
    }
    for d in open {
        let task = match d.task_id {
            Some(t) => match tasks.get(&t) {
                Some(found) => found.clone(),
                None => {
                    let found = store.get_task(t).await?;
                    tasks.insert(t, found.clone());
                    found
                }
            },
            None => None,
        };
        let finished = task
            .as_ref()
            .is_some_and(|t| matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled))
            || d.task_id.is_some_and(|t| pr_closed.contains(&t));
        if finished {
            continue;
        }
        let project = d.project_id.or(task.as_ref().map(|t| t.project_id));
        let minutes = limit(project);
        let since = d.last_activity_at;
        if now - since < Duration::minutes(minutes) {
            continue;
        }
        out.push(Stall {
            kind: StallKind::Delegation,
            id: d.id.as_uuid(),
            task,
            delegation: Some(d),
            project,
            since,
            minutes,
        });
    }

    // Every claimed task's activity in one read, not three per task.
    let ids: Vec<TaskId> = claimed.iter().map(|t| t.id).collect();
    let activity: HashMap<TaskId, TaskActivity> = if ids.is_empty() {
        HashMap::new()
    } else {
        store
            .task_activity(&ids)
            .await?
            .into_iter()
            .map(|a| (a.task_id, a))
            .collect()
    };
    for t in claimed {
        let minutes = limit(Some(t.project_id));
        let since = task_activity(&t, activity.get(&t.id));
        if now - since < Duration::minutes(minutes) {
            continue;
        }
        out.push(Stall {
            kind: StallKind::Task,
            id: t.id.as_uuid(),
            project: Some(t.project_id),
            task: Some(t),
            delegation: None,
            since,
            minutes,
        });
    }
    out.sort_by_key(|s| (s.since, s.id));
    Ok(out)
}

/// A claimed task's last activity: the latest of its owner session's last tool call, its last
/// event that is not a Needs you event and its last thread post (the task's own update time
/// when it has none of these), from what `Store::task_activity` read.
fn task_activity(t: &Task, read: Option<&TaskActivity>) -> OffsetDateTime {
    let Some(a) = read else {
        return t.updated_at;
    };
    [a.owner_tool_call_at, a.last_event_at, a.last_post_at]
        .into_iter()
        .flatten()
        .fold(t.updated_at, OffsetDateTime::max)
}

/// A held `blocked`, `review` or `delivering` task, with what the stall policy decides on
/// (`LifecyclePolicy::stall`). A task blocked on the human or on another task is never one.
#[derive(Debug, Clone)]
pub struct StaleHolder {
    pub task: Task,
    /// The newest tool call of any session of the holder's agent (the task's own update
    /// time when there is none).
    pub quiet_since: OffsetDateTime,
    /// A workspace is recorded, no clean push is, and no PR is open: the work is only on the
    /// holder's host.
    pub unpushed: bool,
    /// The task's current PR, if any.
    pub pr: Option<TaskPr>,
}

impl StaleHolder {
    /// The policy's input at `now`, under `work.stall_release_hours = release_hours`.
    pub fn input(&self, now: OffsetDateTime, release_hours: u32) -> StallInput {
        StallInput::new(
            self.task.status,
            now - self.quiet_since,
            release_hours,
            self.unpushed,
        )
        .with_pr_needs_work(self.pr_needs_work())
    }

    /// The current PR is open and conflicts with its base or fails CI.
    pub fn pr_needs_work(&self) -> bool {
        self.pr.as_ref().is_some_and(|p| {
            p.state == PrState::Open
                && (p.ci_state == CiState::Failing
                    || crate::service::delivery::conflict::conflict_word(p.mergeable.as_deref())
                        == Some(true))
        })
    }
}

/// Every held `blocked`, `review` and `delivering` task that waits on nobody in Axle, the longest-quiet
/// first. Quiet time is per agent, as `Store::release_stale_holder` guards it.
pub async fn stale_holders(store: &dyn Store) -> StoreResult<Vec<StaleHolder>> {
    let mut held = Vec::new();
    for status in [
        TaskStatus::Blocked,
        TaskStatus::Review,
        TaskStatus::Delivering,
    ] {
        held.extend(
            store
                .list_tasks(&TaskFilter {
                    status: Some(status),
                    ..TaskFilter::default()
                })
                .await?
                .into_iter()
                .filter(|t| {
                    t.owner_session_id.is_some()
                        && !matches!(
                            t.block.as_ref().and_then(|b| b.waiting_on.as_ref()),
                            Some(WaitingOn::Human | WaitingOn::Task(_))
                        )
                }),
        );
    }
    let ids: Vec<TaskId> = held.iter().map(|t| t.id).collect();
    let prs = if ids.is_empty() {
        Vec::new()
    } else {
        store.task_prs(&ids).await?
    };
    holders_among(store, held, &prs, |_| true).await
}

/// `stale_holders`' reading of `held` (chosen by the caller, whatever they wait on): each
/// holder's quiet time, unpushed work and current PR (from `prs`, their `task_prs` rows), the
/// longest-quiet first. Only holders
/// `keep` accepts (asked before `unpushed` is read, so it must not look at it) are returned.
pub async fn holders_among(
    store: &dyn Store,
    held: Vec<Task>,
    prs: &[TaskPr],
    keep: impl Fn(&StaleHolder) -> bool,
) -> StoreResult<Vec<StaleHolder>> {
    if held.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<TaskId> = held.iter().map(|t| t.id).collect();
    let activity: HashMap<TaskId, TaskActivity> = store
        .task_activity(&ids)
        .await?
        .into_iter()
        .map(|a| (a.task_id, a))
        .collect();
    let mut prs = crate::store::current_by_task(prs);
    let mut out = Vec::with_capacity(held.len());
    for task in held {
        let pr = prs.remove(&task.id);
        let pr_open = pr.as_ref().is_some_and(|p| p.state == PrState::Open);
        let quiet_since = activity
            .get(&task.id)
            .and_then(|a| a.agent_tool_call_at)
            .unwrap_or(task.updated_at);
        let mut h = StaleHolder {
            task,
            quiet_since,
            unpushed: false,
            pr,
        };
        if !keep(&h) {
            continue;
        }
        h.unpushed = unpushed_workspace(store, h.task.id, Some(pr_open))
            .await?
            .is_some();
        out.push(h);
    }
    out.sort_by_key(|h| (h.quiet_since, h.task.id));
    Ok(out)
}

/// The task's recorded workspace when its work is on that host only: no clean push is
/// recorded and its current PR is not open (`pr_open`, read here when `None`). Releasing such a
/// task leaves the work behind on that host.
pub async fn unpushed_workspace(
    store: &dyn Store,
    task: TaskId,
    pr_open: Option<bool>,
) -> StoreResult<Option<Workspace>> {
    if pr_open == Some(true) {
        return Ok(None);
    }
    let Some(ws) = store.task_workspace(task).await? else {
        return Ok(None);
    };
    if store.task_push(task).await?.is_some_and(|p| !p.unpushed) {
        return Ok(None);
    }
    let pr_open = match pr_open {
        Some(open) => open,
        None => crate::store::current_by_task(&store.task_prs(&[task]).await?)
            .get(&task)
            .is_some_and(|p| p.state == PrState::Open),
    };
    Ok((!pr_open).then_some(ws))
}

/// Applies the policy's `decision` on `holder`. A release is guarded on what `holder` read
/// (owner, version, quiet time); `None` when nothing was done or the guard missed.
pub async fn apply(
    tasks: &TaskService,
    holder: &StaleHolder,
    decision: StallDecision,
) -> Result<Option<Task>, TaskError> {
    match decision {
        StallDecision::Release => {
            tasks
                .release_stale_holder(&holder.task, holder.quiet_since)
                .await
        }
        StallDecision::Escalate => {
            tasks
                .escalate_stale_holder(&holder.task, holder.quiet_since)
                .await
        }
        StallDecision::Nothing => Ok(None),
    }
}

/// One run of the `lifecycle-stalls` job: every stale holder, the policy's decision under its
/// project's `work.stall_release_hours`, carried out by `apply` (whose writes are guarded,
/// so workers running it together do each change once). A task that fails is logged and
/// skipped. Returns how many tasks changed.
pub async fn release_pass(
    store: &dyn Store,
    tasks: &TaskService,
    now: OffsetDateTime,
) -> Result<usize, TaskError> {
    let holders = stale_holders(store).await?;
    if holders.is_empty() {
        return Ok(0);
    }
    let all = crate::service::settings::all_effective(store).await?;
    let mut changed = 0;
    for h in holders {
        let hours = all.get(Some(h.task.project_id)).stall_release_hours();
        let decision = tasks.stall_decision(h.task.project_id, &h.input(now, hours));
        match apply(tasks, &h, decision).await {
            Ok(Some(_)) => changed += 1,
            Ok(None) => {}
            Err(e) => eprintln!("axl: stale holder {}: {e}", h.task.id),
        }
    }
    Ok(changed)
}

#[derive(Debug, thiserror::Error)]
pub enum StallError {
    #[error("No such delegation.")]
    NoDelegation,
    #[error("That delegation is not open any more.")]
    NotOpen,
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Message(#[from] MessageError),
    #[error(transparent)]
    Task(#[from] TaskError),
}

/// Asks the dispatching agent to dispatch a stalled delegation again from its saved brief:
/// a high-importance note from the human in the linked task's thread (to its owner), or to
/// the dispatching agent when it is linked to none. Axle cannot launch a subagent itself.
pub async fn redispatch(
    store: &dyn Store,
    messages: &MessageService,
    id: DelegationId,
    now: OffsetDateTime,
) -> Result<(), StallError> {
    let d = store
        .get_delegation(id, now)
        .await?
        .ok_or(StallError::NoDelegation)?;
    let to = match d.task_id {
        Some(t) => Address::Task(t),
        None => Address::Agent(d.agent_id),
    };
    // Only the id: the delegation's description is the agent's words, and this note is the
    // human's, so quoting it would put agent text inside the human frame.
    messages
        .send(
            &Actor::Human,
            NewMessage {
                to,
                subject: Some("Re-dispatch a stalled delegation".to_string()),
                body: format!(
                    "Delegation {id} has had no activity for a while. Re-dispatch this \
                     delegation: `delegation_get {id}` returns its saved brief."
                ),
                importance: Importance::High,
                reply_to: None,
            },
        )
        .await?;
    Ok(())
}

/// Releases stalled work: a task through the human's force release, a delegation by marking
/// it `lost` (its brief stays saved for `delegation_get`).
pub async fn release(
    store: &dyn Store,
    tasks: &TaskService,
    kind: StallKind,
    id: uuid::Uuid,
    now: OffsetDateTime,
) -> Result<(), StallError> {
    match kind {
        StallKind::Task => {
            tasks.force_release(TaskId::from(id)).await?;
        }
        StallKind::Delegation => {
            store
                .release_delegation(DelegationId::from(id), now)
                .await?
                .ok_or(StallError::NotOpen)?;
        }
    }
    Ok(())
}
