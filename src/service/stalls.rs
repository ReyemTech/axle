//! Stalled work (docs/superpowers/specs/2026-11-29-delegations-design.md, step 3): an open
//! delegation or a claimed task with no activity for its project's `work.stall_minutes`.
//! Computed on each read of Needs you, never stored; only the human's dismissals are.
//!
//! - A delegation's activity is its `last_activity_at`. A delegation whose linked task is
//!   `done` or `cancelled`, or whose task's PR is merged or closed, is finished work, not a
//!   stall, whatever its stored status.
//! - A claimed task's is the latest of its owner session's last tool call (an MCP call or a
//!   hook event), its last event and its last thread post.
//!
//! A dismissed stall stays hidden until its target has activity after the dismissal.

use std::collections::{HashMap, HashSet};

use time::{Duration, OffsetDateTime};

use crate::domain::{
    Actor, Address, DelegationId, Importance, PrState, ProjectId, Task, TaskId, TaskStatus,
};
use crate::service::messages::{MessageError, MessageService, NewMessage};
use crate::service::settings::AllEffective;
use crate::service::tasks::{TaskError, TaskService};
use crate::store::{
    Delegation, DelegationStatus, StallKind, Store, StoreError, StoreResult, TaskFilter,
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

/// Every stalled delegation and claimed task not dismissed since its last activity, the
/// longest-quiet first.
pub async fn stalls(
    store: &dyn Store,
    all: &AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<Stall>> {
    let dismissed: HashMap<(StallKind, uuid::Uuid), OffsetDateTime> = store
        .stall_dismissals()
        .await?
        .into_iter()
        .map(|d| ((d.kind, d.target), d.at))
        .collect();
    let visible = |kind: StallKind, id: uuid::Uuid, since: OffsetDateTime| {
        dismissed.get(&(kind, id)).is_none_or(|at| since > *at)
    };
    let limit = |project: Option<ProjectId>| all.get(project).stall_minutes();
    let mut out = Vec::new();
    let mut tasks: HashMap<TaskId, Option<Task>> = HashMap::new();
    let open = store.open_delegations(now).await?;
    let linked: Vec<TaskId> = open.iter().filter_map(|d| d.task_id).collect();
    let pr_closed: HashSet<TaskId> = if linked.is_empty() {
        HashSet::new()
    } else {
        store
            .task_prs(&linked)
            .await?
            .into_iter()
            .filter(|p| matches!(p.state, PrState::Merged | PrState::Closed))
            .map(|p| p.task_id)
            .collect()
    };

    for d in open {
        // A subagent that handed its report back is done, not stalled, even when its stop
        // never arrived (`open_delegations` leaves it out already).
        if d.status == DelegationStatus::Done {
            continue;
        }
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
        if now - since < Duration::minutes(minutes)
            || !visible(StallKind::Delegation, d.id.as_uuid(), since)
        {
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

    let claimed = store
        .list_tasks(&TaskFilter {
            status: Some(TaskStatus::Claimed),
            ..TaskFilter::default()
        })
        .await?;
    for t in claimed {
        let minutes = limit(Some(t.project_id));
        let since = task_activity(store, &t).await?;
        if now - since < Duration::minutes(minutes)
            || !visible(StallKind::Task, t.id.as_uuid(), since)
        {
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
/// event and its last thread post (the task's own update time when it has none of these).
async fn task_activity(store: &dyn Store, t: &Task) -> StoreResult<OffsetDateTime> {
    let mut at = t.updated_at;
    if let Some(s) = t.owner_session_id
        && let Some(session) = store.get_session(s).await?
    {
        at = at.max(session.last_tool_call_at);
    }
    if let Some(e) = store.task_events(t.id).await?.last() {
        at = at.max(e.at);
    }
    if let Some(m) = store.task_thread_page(t.id, None, 1).await?.first() {
        at = at.max(m.created_at);
    }
    Ok(at)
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
