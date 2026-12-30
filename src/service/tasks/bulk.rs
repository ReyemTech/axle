//! `TaskService`'s bulk Start and Plan this on backlog tasks (the Backlog page's selection
//! and `POST /v1/operator/backlog/bulk`). Each task goes through the one-task action
//! (`start`, `plan_this`) in its own guarded transaction; one refusal never stops the rest.
//! Plan this wakes go through the new-task announce, which holds to the usual wake caps, so
//! the cap here bounds only the work one request does.

use std::collections::HashMap;
use std::fmt;

use super::{TaskError, TaskService};
use crate::domain::{PlanState, Task, TaskId, TaskStatus, short_id};

/// The most tasks one bulk action takes.
pub const BULK_MAX: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkAction {
    Start,
    Plan,
}

impl BulkAction {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "start" => Some(Self::Start),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Plan => "plan",
        }
    }
}

/// Why a selected task was left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    NotFound,
    NotInBacklog,
    PlanApproved,
    NothingToStart,
    Changed,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NotInBacklog => "not_in_backlog",
            Self::PlanApproved => "plan_approved",
            Self::NothingToStart => "nothing_to_start",
            Self::Changed => "changed",
        }
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "Task not found",
            Self::NotInBacklog => "Not in the backlog",
            Self::PlanApproved => "Its plan is already approved: Start builds it",
            Self::NothingToStart => {
                "Nothing here to start: it sits under a task being planned only"
            }
            Self::Changed => "It changed while this ran; try again",
        })
    }
}

/// What a bulk action did to one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkOutcome {
    /// Started, moving `moved` tasks (itself and its parked subtree).
    Started {
        moved: usize,
    },
    /// An earlier Start in the same request moved it (`with`, the task it was started with).
    StartedWith {
        with: TaskId,
    },
    PlanRequested,
    Skipped {
        reason: SkipReason,
    },
    /// The store failed; logged.
    Failed,
}

impl BulkOutcome {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Started { .. } => "started",
            Self::StartedWith { .. } => "started_with",
            Self::PlanRequested => "plan_requested",
            Self::Skipped { .. } => "skipped",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for BulkOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started { moved } if *moved > 1 => {
                let n = moved - 1;
                write!(f, "Started (+{n} subtask{})", if n == 1 { "" } else { "s" })
            }
            Self::Started { .. } => f.write_str("Started"),
            Self::StartedWith { with } => write!(f, "Started with {}", short_id(*with)),
            Self::PlanRequested => f.write_str("Plan requested"),
            Self::Skipped { reason } => write!(f, "Skipped: {reason}"),
            Self::Failed => f.write_str("Failed: Axle could not save it; try again"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkInputError {
    BadId(String),
    Empty,
    TooMany(usize),
}

impl fmt::Display for BulkInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadId(raw) => write!(f, "\"{raw}\" is not a task id"),
            Self::Empty => f.write_str("Select at least one task"),
            Self::TooMany(n) => write!(f, "{n} tasks selected: at most {BULK_MAX} at once"),
        }
    }
}

/// The selected ids: parsed, deduplicated in order, at least one and at most [`BULK_MAX`].
pub fn bulk_ids<S: AsRef<str>>(
    raw: impl IntoIterator<Item = S>,
) -> Result<Vec<TaskId>, BulkInputError> {
    let mut ids: Vec<TaskId> = Vec::new();
    for r in raw {
        let r = r.as_ref().trim();
        if r.is_empty() {
            continue;
        }
        let id: TaskId = r
            .parse()
            .map_err(|_| BulkInputError::BadId(r.to_string()))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
        if ids.len() > BULK_MAX {
            return Err(BulkInputError::TooMany(ids.len()));
        }
    }
    if ids.is_empty() {
        return Err(BulkInputError::Empty);
    }
    Ok(ids)
}

/// One selected task in a preview.
#[derive(Debug, Clone)]
pub struct BulkItem {
    pub id: TaskId,
    /// `None`: no such task.
    pub task: Option<Task>,
    /// `None`: the action applies.
    pub skip: Option<SkipReason>,
    /// Start: how many tasks it moves, and how many of those wait on a parked blocker.
    pub starts: u32,
    pub gated: u32,
    /// Start on a task that requires a plan with none approved: it is planned first.
    pub plan_first: bool,
}

/// One selected task after the action.
#[derive(Debug, Clone)]
pub struct BulkApplied {
    pub id: TaskId,
    pub title: Option<String>,
    pub outcome: BulkOutcome,
}

/// Why `action` does not apply to `t` (read before it runs).
fn skip_of(action: BulkAction, t: Option<&Task>) -> Option<SkipReason> {
    match t {
        None => Some(SkipReason::NotFound),
        Some(t) if t.status != TaskStatus::Backlog => Some(SkipReason::NotInBacklog),
        Some(t) if action == BulkAction::Plan && t.plan_state == PlanState::Approved => {
            Some(SkipReason::PlanApproved)
        }
        Some(_) => None,
    }
}

impl TaskService {
    async fn read_all(&self, ids: &[TaskId]) -> Result<HashMap<TaskId, Task>, TaskError> {
        Ok(self
            .store
            .get_tasks(ids)
            .await?
            .into_iter()
            .map(|t| (t.id, t))
            .collect())
    }

    /// What `action` would do to each of `ids`, in order. Changes nothing.
    pub async fn bulk_preview(
        &self,
        action: BulkAction,
        ids: &[TaskId],
    ) -> Result<Vec<BulkItem>, TaskError> {
        let mut tasks = self.read_all(ids).await?;
        // Every Start's preview in one batch, not a tree walk per task.
        let previews = if action == BulkAction::Start {
            let roots: Vec<Task> = ids
                .iter()
                .filter_map(|id| tasks.get(id))
                .filter(|t| skip_of(action, Some(t)).is_none())
                .cloned()
                .collect();
            self.start_previews(&roots).await?
        } else {
            HashMap::new()
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let task = tasks.remove(id);
            let mut item = BulkItem {
                id: *id,
                skip: skip_of(action, task.as_ref()),
                task,
                starts: 0,
                gated: 0,
                plan_first: false,
            };
            if action == BulkAction::Start
                && item.skip.is_none()
                && let Some(t) = &item.task
            {
                let (starts, gated) = previews.get(id).copied().unwrap_or_default();
                if starts == 0 {
                    item.skip = Some(SkipReason::NothingToStart);
                }
                item.starts = starts;
                item.gated = gated;
                item.plan_first = t.requires_plan && t.plan_state != PlanState::Approved;
            }
            out.push(item);
        }
        Ok(out)
    }

    /// Runs `action` on each of `ids`, in order, each in its own guarded change; a refusal
    /// or a store failure on one task is reported and the rest still run.
    pub async fn bulk_apply(
        &self,
        action: BulkAction,
        ids: &[TaskId],
    ) -> Result<Vec<BulkApplied>, TaskError> {
        let mut tasks = self.read_all(ids).await?;
        // Each task an earlier Start in this request moved with its subtree, and the task it
        // was started on.
        let mut moved: HashMap<TaskId, TaskId> = HashMap::new();
        // Backlog ancestors an earlier Start lifted as containers: their own Start still runs
        // (it moves their other parked subtasks); with nothing left to move they count as
        // started with that task.
        let mut lifted: HashMap<TaskId, TaskId> = HashMap::new();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let task = tasks.remove(id);
            let title = task.as_ref().map(|t| t.title.clone());
            let outcome = if let Some(with) = moved.get(id) {
                BulkOutcome::StartedWith { with: *with }
            } else if let Some(reason) = skip_of(action, task.as_ref()) {
                BulkOutcome::Skipped { reason }
            } else {
                let done = match action {
                    BulkAction::Start => self.start(*id).await.map(|ts| {
                        let ups = ancestors_in(*id, &ts);
                        for t in &ts {
                            if ups.contains(&t.id) {
                                lifted.entry(t.id).or_insert(*id);
                            } else {
                                moved.insert(t.id, *id);
                            }
                        }
                        BulkOutcome::Started {
                            moved: ts.len() - ups.len(),
                        }
                    }),
                    BulkAction::Plan => self
                        .plan_this(*id)
                        .await
                        .map(|_| BulkOutcome::PlanRequested),
                };
                match (done, lifted.get(id)) {
                    (Ok(o), _) => o,
                    (Err(TaskError::BacklogAction(_)), Some(with)) => {
                        BulkOutcome::StartedWith { with: *with }
                    }
                    (Err(e), _) => refused(*id, e),
                }
            };
            out.push(BulkApplied {
                id: *id,
                title,
                outcome,
            });
        }
        Ok(out)
    }
}

/// The tasks of `moved` (what a Start on `root` moved) that are `root`'s ancestors: the
/// backlog parents it lifted as containers, not part of its subtree.
fn ancestors_in(root: TaskId, moved: &[Task]) -> Vec<TaskId> {
    let by_id: HashMap<TaskId, &Task> = moved.iter().map(|t| (t.id, t)).collect();
    let mut ups = Vec::new();
    let mut at = by_id.get(&root).and_then(|t| t.parent_id);
    while let Some(p) = at {
        let Some(t) = by_id.get(&p) else { break };
        if ups.contains(&p) {
            break;
        }
        ups.push(p);
        at = t.parent_id;
    }
    ups
}

fn refused(id: TaskId, e: TaskError) -> BulkOutcome {
    let reason = match e {
        TaskError::NotFound => SkipReason::NotFound,
        TaskError::BacklogAction(_) => SkipReason::NothingToStart,
        TaskError::TaskChanged => SkipReason::Changed,
        e => {
            eprintln!("axl: bulk backlog action on {id} failed: {e}");
            return BulkOutcome::Failed;
        }
    };
    BulkOutcome::Skipped { reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_deduplicated_in_order_and_capped() {
        let a = TaskId::new();
        let b = TaskId::new();
        let raw = [a.to_string(), b.to_string(), a.to_string()];
        assert_eq!(bulk_ids(&raw).unwrap(), vec![a, b]);
        assert_eq!(bulk_ids::<&str>([]), Err(BulkInputError::Empty));
        assert!(matches!(bulk_ids(["nope"]), Err(BulkInputError::BadId(_))));
        let many: Vec<String> = (0..=BULK_MAX).map(|_| TaskId::new().to_string()).collect();
        assert_eq!(bulk_ids(&many), Err(BulkInputError::TooMany(BULK_MAX + 1)));
    }
}
