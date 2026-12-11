//! Related links between tasks: the request, its outcome and its event payload.

use crate::domain::{
    AgentId, DependUntil, LinkKind, SessionId, Task, TaskEvent, TaskId, TaskLink, TokenId,
};

use super::{TransitionRequest, Transitioned};

/// A request to add and remove links of a task (see `Store::relate_tasks`).
#[derive(Debug, Clone)]
pub struct RelateRequest<'a> {
    pub task: TaskId,
    /// Links to add, written from `task` to each target. Targets are distinct and not `task`.
    /// A `Blocks` kind is written reversed, as the target's `BlockedBy` link (see
    /// `LinkKind::stored`).
    pub add: &'a [(TaskId, LinkKind)],
    /// The stage a `blocked-by` / `blocks` addition explicitly asks for, by target; a target
    /// missing here asked for none. Re-adding a `blocked-by` link with another `until`
    /// replaces it: the link is written again (a new `created_at`), so a release that covered
    /// the old link no longer covers it (see `release_dependents`). Re-adding one without an
    /// `until` keeps the pair's stored link as it is, read under the write's lock.
    pub until: &'a [(TaskId, DependUntil)],
    /// The stage a new `blocked-by` / `blocks` link without an explicit `until` waits for, by
    /// target (resolved by the caller); a target missing here waits for `merged`. Never
    /// applied to a pair whose link of that kind and direction already exists.
    pub default_until: &'a [(TaskId, DependUntil)],
    /// Tasks whose link with `task` (either way) is removed.
    pub remove: &'a [TaskId],
    /// `None`: the human; else the agent (allowed as creator) and its session (as holder).
    pub editor: Option<(AgentId, SessionId)>,
    pub token: Option<TokenId>,
    /// The most links any one task may have.
    pub max_links: u32,
    /// Set when an addition is a `duplicate`: the cancellation of `task`, applied in the same
    /// transaction after the links unless the task is already cancelled. A `done` task is
    /// refused (`Related::DuplicateOfDone`) and nothing is written.
    pub cancel: Option<TransitionRequest>,
    /// Appended when something changed (`at` is also the links' `created_at` and the task's
    /// new `updated_at`); its payload is filled in.
    pub event: TaskEvent,
}

/// What `relate_tasks` did. Short-lived, so the large variant is not boxed.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Related {
    /// The task does not exist or the editor may not change it.
    Denied,
    /// An added target does not exist.
    UnknownTarget(TaskId),
    /// This task would have more than `max_links` links.
    TooMany(TaskId),
    /// `cancel` was set and the task is `done` (read under the lock).
    DuplicateOfDone,
    /// A `blocked-by` link (either way) would close a cycle: the blocker is already blocked,
    /// directly or through other tasks, by the task it would block. Names the blocker.
    Cycle(TaskId),
    Applied {
        task: Task,
        /// The links written (empty when every addition was already there).
        added: Vec<TaskLink>,
        /// For each added `blocked-by` link that replaced one of the same pair and direction
        /// with another `until`: the other task and the replaced `until`.
        previous_until: Vec<(TaskId, DependUntil)>,
        /// The tasks whose link was removed.
        removed: Vec<TaskId>,
        /// For each `blocked-by` / `blocks` addition: the other task and the `until` its link
        /// holds after the write (the stored one when the link was kept as it was).
        until: Vec<(TaskId, DependUntil)>,
        /// The duplicate's cancellation, when `cancel` applied.
        cancelled: Option<Transitioned>,
    },
}

/// The most links one task may have (both directions count). `relate_tasks` takes its limit
/// from the request; a new task's `blocked-by` links (`insert_task`) are held to this.
pub const MAX_LINKS: u32 = 20;

/// How far a cycle check walks a blocker chain (`blocked-by` links) before it stops.
pub const BLOCKER_DEPTH: u32 = 64;

/// A task that keeps another from being claimed: an unsatisfied blocker (see
/// `Store::unsatisfied_blockers`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    pub id: TaskId,
    pub title: String,
}

/// The `until` a request's list (`until` or `default_until`) names for `target`, if any.
pub fn until_for(until: &[(TaskId, DependUntil)], target: TaskId) -> Option<DependUntil> {
    until.iter().find(|(t, _)| *t == target).map(|(_, u)| *u)
}

/// The event payload for changed links of `task`, each as seen from it: the other task and
/// the kind (`blocks` for a `blocked-by` link written from the other task), plus `until` for
/// a `blocked-by` link and `previous_until` when it replaced the pair's link with another.
pub fn related_payload(
    task: TaskId,
    added: &[TaskLink],
    removed: &[TaskId],
    previous_until: &[(TaskId, DependUntil)],
) -> serde_json::Value {
    serde_json::json!({
        "added": added
            .iter()
            .map(|l| {
                let kind = if l.kind == LinkKind::BlockedBy && l.task_id != task {
                    LinkKind::Blocks
                } else {
                    l.kind
                };
                let other = l.other(task);
                let mut entry =
                    serde_json::json!({ "id": other.to_string(), "kind": kind.as_str() });
                if let Some(u) = l.until {
                    entry["until"] = u.as_str().into();
                }
                if let Some((_, p)) = previous_until.iter().find(|(t, _)| *t == other) {
                    entry["previous_until"] = p.as_str().into();
                }
                entry
            })
            .collect::<Vec<_>>(),
        "removed": removed.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
    })
}
