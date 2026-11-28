//! Related links between tasks: the request, its outcome and its event payload.

use crate::domain::{AgentId, LinkKind, SessionId, Task, TaskEvent, TaskId, TaskLink, TokenId};

use super::{TransitionRequest, Transitioned};

/// A request to add and remove links of a task (see `Store::relate_tasks`).
#[derive(Debug, Clone)]
pub struct RelateRequest<'a> {
    pub task: TaskId,
    /// Links to add, written from `task` to each target. Targets are distinct and not `task`.
    pub add: &'a [(TaskId, LinkKind)],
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
    Applied {
        task: Task,
        /// The links written (empty when every addition was already there).
        added: Vec<TaskLink>,
        /// The tasks whose link was removed.
        removed: Vec<TaskId>,
        /// The duplicate's cancellation, when `cancel` applied.
        cancelled: Option<Transitioned>,
    },
}

/// The event payload for changed links.
pub fn related_payload(added: &[TaskLink], removed: &[TaskId]) -> serde_json::Value {
    serde_json::json!({
        "added": added
            .iter()
            .map(|l| serde_json::json!({ "id": l.target_id.to_string(), "kind": l.kind.as_str() }))
            .collect::<Vec<_>>(),
        "removed": removed.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
    })
}
