//! Delivery types and rules: PR links, completion, stage moves and the parent rule.

use time::OffsetDateTime;

use crate::delivery::stages::{
    ChildState, CompletionTarget, completion_target, last_enabled, parent_stage,
};
use crate::domain::{
    Actor, DeliveryStage, PlanState, PrLinkedBy, ProjectDelivery, ProjectId, Task, TaskEvent,
    TaskEventKind, TaskId, TaskPr, TaskStatus, TokenId,
};

use super::{StoreError, StoreResult, TransitionRequest, Transitioned, UnblockRule, Unblocked};

/// Check the current linked stack under the task lock, including parents on other
/// tasks in the same repository. A parent proves landing but only the task's own
/// numbered PRs contribute to its total. The observer may also have verified that
/// a squash merge or an unlinked parent brought the work to the default branch.
pub(super) fn expected_prs_landed(
    task: TaskId,
    total: i64,
    known: &[TaskPr],
    snapshots: &[crate::delivery::engine::model::PrSnapshot],
) -> bool {
    use crate::delivery::engine::decide::auto_complete::{landing_commit, parent_chain};
    use crate::delivery::engine::model::CrState;
    use crate::delivery::landing::{Landing, landing};
    use crate::domain::PrState;
    let mut landed = std::collections::HashSet::new();
    // This is only a minimum. The merge, clean-stack and release rules each
    // decide independently whether another open or unlanded PR holds them back.
    for pr in known
        .iter()
        .filter(|p| p.task_id == task && p.state == PrState::Merged)
    {
        let Some(number) = pr.number else { continue };
        let same_repo = |s: &&crate::delivery::engine::model::PrSnapshot| {
            s.repo.path.eq_ignore_ascii_case(&pr.repo)
        };
        if let Some(s) = snapshots
            .iter()
            .filter(same_repo)
            .find(|s| s.change.number == number)
        {
            // Do not let an older projection (or older snapshot) certify a different head.
            if s.change.state != CrState::Merged
                || pr.head_sha.as_deref() != Some(s.change.head_sha.as_str())
                || pr.merge_commit_sha != s.change.merge_commit_sha
            {
                continue;
            }
            let candidates: Vec<_> = snapshots.iter().filter(same_repo).cloned().collect();
            let parents = parent_chain(s, &candidates, &|n| {
                known
                    .iter()
                    .find(|p| p.repo == pr.repo && p.number == Some(n))
                    .and_then(|p| p.stacked_on.map(|(_, parent)| parent))
            });
            if landing_commit(s, &parents).is_err() {
                continue;
            }
        } else if !matches!(landing(pr, known), Landing::Default { .. }) {
            continue;
        }
        landed.insert((pr.repo.to_ascii_lowercase(), number));
    }
    landed.len() as i64 >= total
}

/// A PR to link to a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskPr {
    /// `owner/name`.
    pub repo: String,
    /// `None` for a link-only PR (a host Axle cannot read).
    pub number: Option<i64>,
    pub url: String,
    pub linked_by: PrLinkedBy,
    /// The project whose repository holds the PR, stored on its row: `None` for the task's
    /// own project. A PR in a participating project's repository names that project.
    pub project_id: Option<ProjectId>,
}

/// A request to link a PR (see `Store::link_pr`).
#[derive(Debug, Clone)]
pub struct LinkPrRequest {
    pub task: TaskId,
    pub pr: NewTaskPr,
    pub actor: Actor,
    pub token: Option<TokenId>,
    pub now: OffsetDateTime,
}

/// What `link_pr` did.
// Outcomes carry whole rows by design and are short-lived values, so boxing would only add
// noise (as for `ClaimOutcome`).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkOutcome {
    /// The PR was added to the task's stack, at `position` of `of`.
    Linked {
        task: Task,
        position: u32,
        of: u32,
    },
    /// The task already has this PR.
    Unchanged(Task),
    /// The PR belongs to this other task.
    TakenBy(TaskId),
    /// The task reached `merged` (via the PR numbered `number`); new work needs a new task.
    AlreadyMerged {
        number: Option<i64>,
    },
    Closed(TaskStatus),
    NotFound,
}

/// What `link_pr_and_transition` did.
// Outcomes carry whole rows by design and are short-lived values (as for `LinkOutcome`).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum LinkedTransition {
    /// Both applied; `link` is `Linked` or `Unchanged`.
    Applied {
        link: LinkOutcome,
        transitioned: Transitioned,
    },
    /// The link was refused; nothing was written.
    LinkRefused(LinkOutcome),
    /// The transition's guard did not match; nothing was written.
    Missed,
}

/// Whether a `link_pr` outcome lets the rest of its write go ahead.
pub(crate) fn link_applies(outcome: &LinkOutcome) -> bool {
    matches!(
        outcome,
        LinkOutcome::Linked { .. } | LinkOutcome::Unchanged(_)
    )
}

/// The direct child's state used to validate an explicit parent completion.
/// The latest check is for this push's head. Membership and every field are
/// compared under the completion transaction's locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpecGuard {
    pub child: TaskId,
    pub status: TaskStatus,
    pub version: i64,
    pub push: Option<super::TaskPush>,
    pub check: Option<uuid::Uuid>,
}

/// `task_complete`'s write (see `Store::complete_task`).
#[derive(Debug, Clone)]
pub struct CompleteRequest {
    pub transition: TransitionRequest,
    /// A PR from the completion's links, linked when the task has none.
    pub link: Option<NewTaskPr>,
    /// The push the guardrail gate approved (`guardrails.enforce = block`): the completion
    /// applies only while the task's recorded push head is still this (`Some(None)`: still
    /// no push). Checked under the task's lock in the same transaction. `None`: no guard.
    pub push_head: Option<Option<String>>,
    /// All direct children in ID order for child-backed explicit completion.
    pub child_specs: Option<Vec<ChildSpecGuard>>,
    /// The released sweep's completion (`complete_released`): applies only while
    /// `released_complete` holds under the task's lock; otherwise nothing is written.
    pub released_only: bool,
}

/// A completion that applied, and where it sent the task.
#[derive(Debug, Clone)]
pub struct Completed {
    pub transitioned: Transitioned,
    pub target: CompletionTarget,
}

/// A forward stage move (see `Store::advance_stage`).
#[derive(Debug, Clone)]
pub struct StageMove {
    pub task: TaskId,
    pub to: DeliveryStage,
    /// Stages passed over on the way (`implied_between`), recorded as `implied`.
    pub implied: Vec<DeliveryStage>,
    /// The signal that caused the move, if one did.
    pub signal_id: Option<uuid::Uuid>,
    /// `version`, `environment` and `url` when known, stored on the `m.to` row.
    pub detail: Option<serde_json::Value>,
    pub actor: Actor,
    pub token: Option<TokenId>,
    pub now: OffsetDateTime,
    /// Unblocks the waiting tasks of every task the move made `done`; `None` leaves them.
    pub unblock: Option<UnblockRule>,
}

/// What `set_project_delivery` changed.
#[derive(Debug, Clone, Default)]
pub struct StagesApplied {
    /// The stage configuration used for this recomputation.
    pub stages: Vec<DeliveryStage>,
    /// The tasks moved to `done`, as updated, parents included.
    pub moved: Vec<Task>,
    /// The tasks the stages finished themselves (not through the parent rule), in the order
    /// finished.
    pub finished: Vec<Finished>,
    /// The tasks those unblocked.
    pub unblocked: Vec<Unblocked>,
}

/// A task a stage save finished itself (see `StagesApplied::finished`).
#[derive(Debug, Clone)]
pub struct Finished {
    /// The task, as updated.
    pub task: Task,
    /// The tasks on which finishing it recorded `children_complete` (see
    /// `Transitioned::children_complete`).
    pub children_complete: Vec<TaskId>,
    /// The ancestors the parent rule moved because this task finished, as it left them. A
    /// later sibling's finish can move one of them again; it is then in that list too.
    pub ancestors: Vec<Task>,
}

/// A stage move that applied.
#[derive(Debug, Clone)]
pub struct StageMoved {
    /// The task as updated.
    pub task: Task,
    /// Whether the move finished the task (`delivering → done`).
    pub delivered: bool,
    /// The tasks on which the move recorded `children_complete` (see
    /// `Transitioned::children_complete`).
    pub children_complete: Vec<TaskId>,
    /// Tasks unblocked because the move made a task `done` (see `StageMove::unblock`).
    pub unblocked: Vec<Unblocked>,
    /// The ancestors the parent rule moved, as it left them (see `Transitioned::ancestors`).
    pub ancestors: Vec<Task>,
}

/// What `insert_signal` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalInsert {
    Inserted,
    /// The project already logged this `delivery_id`, or a signal with this id exists.
    Duplicate,
}

/// The `stage_reached` event of a stage move.
pub(crate) fn stage_reached_event(m: &StageMove) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: m.task,
        at: m.now,
        actor: m.actor,
        kind: TaskEventKind::StageReached,
        note: None,
        payload: Some(serde_json::json!({
            "stage": m.to.as_str(),
            "implied": m.implied.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        })),
    }
}

/// The `delivered` event of a stage move that reached the last enabled stage.
pub(crate) fn stage_delivered_event(m: &StageMove) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: m.task,
        at: m.now,
        actor: m.actor,
        kind: TaskEventKind::Delivered,
        note: None,
        payload: Some(serde_json::json!({ "stage": m.to.as_str() })),
    }
}

/// The `delivered` event of the human's **Mark done**.
pub(crate) fn marked_done_event(task: TaskId, actor: Actor, now: OffsetDateTime) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task,
        at: now,
        actor,
        kind: TaskEventKind::Delivered,
        note: Some("marked done by the human".to_string()),
        payload: None,
    }
}

/// Whether a stage move to `to` finishes a task in `status` (`has_children`: the parent rule
/// decides instead): a `delivering` leaf reaching the last enabled stage.
pub(crate) fn move_delivers(
    stages: &[DeliveryStage],
    status: TaskStatus,
    has_children: bool,
    to: DeliveryStage,
) -> bool {
    status == TaskStatus::Delivering
        && !has_children
        && last_enabled(stages).is_some_and(|last| to >= last)
}

/// Whether a live task's delivery is finished, so the released sweep may complete it: the
/// project has stages, every child is `done` or `cancelled`, no PR of its stack is open
/// (`open_pr`), its plan (if required) is approved, and it has delivery evidence: its own PR
/// reached the last enabled stage, or it has no PR and a `done` child that delivered.
#[allow(clippy::too_many_arguments)]
pub fn released_complete(
    stages: &[DeliveryStage],
    own: Option<DeliveryStage>,
    has_pr: bool,
    open_pr: bool,
    children: &[ChildState],
    requires_plan: bool,
    plan_state: PlanState,
) -> bool {
    let Some(last) = last_enabled(stages) else {
        return false;
    };
    let evidence = if has_pr {
        own.is_some_and(|o| o >= last)
    } else {
        children
            .iter()
            .any(|c| c.status == TaskStatus::Done && c.stage.is_some())
    };
    children
        .iter()
        .all(|c| matches!(c.status, TaskStatus::Done | TaskStatus::Cancelled))
        && !open_pr
        && (!requires_plan || plan_state == PlanState::Approved)
        && evidence
        && completion_target(stages, own, has_pr, children) == CompletionTarget::Done
}

/// The `pr_linked` event of a link (payload `url`). `pr_relinked` is history only: a link
/// now adds to the stack.
pub(crate) fn pr_linked_event(
    task: TaskId,
    url: &str,
    actor: Actor,
    at: OffsetDateTime,
) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task,
        at,
        actor,
        kind: TaskEventKind::PrLinked,
        note: None,
        payload: Some(serde_json::json!({ "url": url })),
    }
}

/// The `pr_linked` event of a link `resume_late_links` moved into `delivering`: a late link
/// (`late`: made while the task was done, before links started delivery themselves), or an
/// open PR of a task completed while delivery was off.
pub(crate) fn late_link_resumed_event(
    task: TaskId,
    url: &str,
    late: bool,
    at: OffsetDateTime,
) -> TaskEvent {
    let note = if late {
        "Delivery resumed: this PR was linked after the task was done"
    } else {
        "Delivery resumed: the task was done while delivery was off and this PR is still open"
    };
    TaskEvent {
        note: Some(note.into()),
        payload: Some(serde_json::json!({ "url": url, "resumed": true })),
        ..pr_linked_event(task, url, Actor::Human, at)
    }
}

/// The `pr_unlinked` event, keeping the removed URL.
pub(crate) fn pr_unlinked_event(
    task: TaskId,
    previous: &TaskPr,
    actor: Actor,
    at: OffsetDateTime,
) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task,
        at,
        actor,
        kind: TaskEventKind::PrUnlinked,
        note: None,
        payload: Some(serde_json::json!({ "previous_url": previous.url })),
    }
}

/// Whether `existing` is the PR `new` names (same URL, or same repo and number).
pub(crate) fn same_pr(existing: &TaskPr, new: &NewTaskPr) -> bool {
    existing.url == new.url
        || (new.number.is_some() && existing.repo == new.repo && existing.number == new.number)
}

/// The completion's `done` event; completing into `delivering` adds `"delivering"` to it, and
/// completing straight to `done` in a project with stages adds `"delivery_on": true`, so
/// `resume_late_links` leaves the task alone once more stages are turned on. A completion
/// without stages is written as before.
pub(crate) fn completion_event(
    event: &TaskEvent,
    target: CompletionTarget,
    stages: &[DeliveryStage],
) -> TaskEvent {
    let (key, value): (&str, serde_json::Value) = match target {
        CompletionTarget::Delivering(stage) => ("delivering", stage.as_str().into()),
        CompletionTarget::Done if !stages.is_empty() => ("delivery_on", true.into()),
        CompletionTarget::Done => return event.clone(),
    };
    let mut event = event.clone();
    let mut payload = match event.payload.take() {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    payload.insert(key.into(), value);
    event.payload = Some(payload.into());
    event
}

/// Whether a `done` event is a completion into `delivering` (its payload names the stage).
pub(crate) fn completes_into_delivering(event: &TaskEvent) -> bool {
    event.kind == TaskEventKind::Done
        && event
            .payload
            .as_ref()
            .is_some_and(|p| p.get("delivering").is_some())
}

/// What the parent rule reads about a `delivering` parent (under its row lock).
///
/// **Own stage vs shown stage (binding rule).** A task's *own* furthest stage is always the
/// greatest of its `task_stages` rows (for a task without children it equals
/// `tasks.delivery_stage`). `tasks.delivery_stage` of a `delivering` parent holds the derived
/// minimum the board shows, so it is never read as the parent's own stage. Every writer
/// keeps this: a stage reached by the task's own PR (link, `advance_stage`) is a
/// `task_stages` row, and on a `delivering` parent the move recomputes the parent
/// (`recompute_parent`, forward only) instead of writing the PR's stage into
/// `delivery_stage`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ParentState {
    /// `tasks.delivery_stage`: the stage the parent shows (the minimum).
    pub stage: Option<DeliveryStage>,
    pub has_pr: bool,
    /// The furthest stage the parent's own PR reached (max of its `task_stages` rows).
    pub own: Option<DeliveryStage>,
}

/// Why `link_pr` refuses before looking for another holder of the PR, if it does: the
/// task's own stage is `own` (its `task_stages`), never a parent's derived `delivery_stage`.
/// `stack` is the task's PRs in stack order.
pub(crate) fn link_refusal(
    task: &Task,
    stack: &[TaskPr],
    own: Option<DeliveryStage>,
    req: &LinkPrRequest,
) -> Option<LinkOutcome> {
    // A done task still takes a late link while its own PR has not merged; a cancelled one
    // takes none.
    if task.status == TaskStatus::Cancelled {
        return Some(LinkOutcome::Closed(task.status));
    }
    if stack.iter().any(|e| same_pr(e, &req.pr)) {
        return Some(LinkOutcome::Unchanged(task.clone()));
    }
    (own >= Some(DeliveryStage::Merged)).then(|| LinkOutcome::AlreadyMerged {
        number: current_pr(stack).and_then(|e| e.number),
    })
}

/// Where the parent rule moves a `delivering` parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentMove {
    /// Forward to this stage (the minimum over its own PR and its delivering children).
    Stage(DeliveryStage),
    /// Every non-cancelled child is `done` and its own PR (if any) reached the last stage.
    Done,
}

/// The parent rule, shared by both stores and run after every change of a child whose
/// parent is `delivering`. Moves are forward only; `None` when nothing changes.
pub(crate) fn recompute_parent(
    stages: &[DeliveryStage],
    parent: &ParentState,
    children: &[ChildState],
) -> Option<ParentMove> {
    let own = parent.has_pr.then(|| {
        parent
            .own
            .map_or(DeliveryStage::InPr, |s| s.max(DeliveryStage::InPr))
    });
    let children_done = children
        .iter()
        .all(|c| matches!(c.status, TaskStatus::Done | TaskStatus::Cancelled));
    let own_done = match (own, last_enabled(stages)) {
        (Some(own), Some(last)) => own >= last,
        _ => true,
    };
    if children_done && own_done {
        return Some(ParentMove::Done);
    }
    let target = parent_stage(own, children)?;
    (Some(target) > parent.stage).then_some(ParentMove::Stage(target))
}

/// The event the parent rule records on a parent it moved.
pub(crate) fn parent_move_event(
    parent: TaskId,
    change: ParentMove,
    source: &TaskEvent,
) -> TaskEvent {
    let (kind, note, payload) = match change {
        ParentMove::Stage(stage) => (
            TaskEventKind::StageReached,
            None,
            Some(serde_json::json!({ "stage": stage.as_str() })),
        ),
        ParentMove::Done => (
            TaskEventKind::Delivered,
            Some("every child task is done".to_string()),
            None,
        ),
    };
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: parent,
        at: source.at,
        actor: source.actor,
        kind,
        note,
        payload,
    }
}

/// What one step of the parent rule did to a child's parent (both stores' `parent_step`).
#[derive(Debug, Clone)]
pub(crate) enum ParentStep {
    Unchanged,
    /// The last open child closed: `children_complete` was recorded on the parent, and a
    /// `claimed` parent moved to `review` (the row as updated, if it moved).
    ChildrenComplete(Option<Task>),
    /// The last open child of a `claimed` parent Axle created (`auto_parent`) closed:
    /// `children_complete` was recorded and the parent finished on its own (`done`,
    /// `delivering` or `cancelled`, see `auto_finish`; the row as updated). The event
    /// recording the finish has not been appended yet: the caller appends it and continues
    /// with the grandparent, since such parents can nest.
    Finished(Task, TaskEvent),
    /// The rule moved a `delivering` parent (as updated) and this event records it; it has
    /// not been appended yet, so the caller appends it and continues with the grandparent.
    Moved(Task, TaskEvent),
}

/// How a parent Axle created finishes when its last child closes (see
/// `ParentStep::Finished`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoFinish {
    Done,
    /// Its own PR has not reached the last enabled stage yet.
    Delivering(DeliveryStage),
    /// Every child was cancelled.
    Cancelled,
}

impl AutoFinish {
    pub(crate) fn status(self) -> TaskStatus {
        match self {
            AutoFinish::Done => TaskStatus::Done,
            AutoFinish::Delivering(_) => TaskStatus::Delivering,
            AutoFinish::Cancelled => TaskStatus::Cancelled,
        }
    }

    pub(crate) fn stage(self) -> Option<DeliveryStage> {
        match self {
            AutoFinish::Delivering(s) => Some(s),
            _ => None,
        }
    }
}

/// Where a parent Axle created goes once none of its `children` is open: `cancelled` when
/// every child was cancelled, otherwise where `task_complete` would send it
/// (`completion_target`: `done`, or `delivering` while a PR of its own is short of the last
/// enabled stage).
pub(crate) fn auto_finish(
    stages: &[DeliveryStage],
    own: Option<DeliveryStage>,
    has_pr: bool,
    children: &[ChildState],
) -> AutoFinish {
    if !children.is_empty() && children.iter().all(|c| c.status == TaskStatus::Cancelled) {
        return AutoFinish::Cancelled;
    }
    match completion_target(stages, own, has_pr, children) {
        CompletionTarget::Done => AutoFinish::Done,
        CompletionTarget::Delivering(stage) => AutoFinish::Delivering(stage),
    }
}

/// The event recording `finish` on `parent`, for the change `source` that closed its last
/// child: `done` (with the `delivering` stage in its payload when it delivers, as
/// `task_complete` records it) or `cancelled`.
pub(crate) fn auto_finish_event(
    parent: TaskId,
    finish: AutoFinish,
    source: &TaskEvent,
) -> TaskEvent {
    let (kind, note, payload) = match finish {
        AutoFinish::Done => (
            TaskEventKind::Done,
            "all subtasks finished",
            serde_json::json!({ "auto_parent": true }),
        ),
        AutoFinish::Delivering(stage) => (
            TaskEventKind::Done,
            "all subtasks finished",
            serde_json::json!({ "auto_parent": true, "delivering": stage.as_str() }),
        ),
        AutoFinish::Cancelled => (
            TaskEventKind::Cancelled,
            "every subtask was cancelled",
            serde_json::json!({ "auto_parent": true }),
        ),
    };
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: parent,
        at: source.at,
        actor: source.actor,
        kind,
        note: Some(note.to_string()),
        payload: Some(payload),
    }
}

/// Adds `task` to the tasks a write moved, replacing an earlier entry for the same task.
pub(crate) fn push_moved(moved: &mut Vec<Task>, task: Task) {
    moved.retain(|t| t.id != task.id);
    moved.push(task);
}

/// One task's PRs in stack order, with `position` and `of` filled in.
///
/// A root is a PR whose `base_ref` is not the `head_ref` of a sibling; after each PR comes
/// the sibling whose `base_ref` is its `head_ref`. Roots, forks and PRs off any chain follow
/// by `linked_at` (then URL). Closed, unmerged PRs (superseded) sit last. Positions are
/// computed on every read, never stored.
pub fn stack_order(prs: &[TaskPr]) -> Vec<TaskPr> {
    use crate::domain::PrState;
    let mut sorted: Vec<&TaskPr> = prs.iter().collect();
    sorted.sort_by(|a, b| {
        let closed = |p: &TaskPr| p.state == PrState::Closed;
        (closed(a), a.linked_at, &a.url).cmp(&(closed(b), b.linked_at, &b.url))
    });
    let (live, closed): (Vec<&TaskPr>, Vec<&TaskPr>) =
        sorted.into_iter().partition(|p| p.state != PrState::Closed);
    // A branch names a PR within its repository: a task may link PRs of several.
    let heads: std::collections::HashSet<(&str, &str)> = live
        .iter()
        .filter_map(|p| p.head_ref.as_deref().map(|h| (p.repo.as_str(), h)))
        .collect();
    let is_root = |p: &TaskPr| {
        p.base_ref
            .as_deref()
            .is_none_or(|b| !heads.contains(&(p.repo.as_str(), b)))
    };
    let mut placed = vec![false; live.len()];
    let mut out: Vec<&TaskPr> = Vec::with_capacity(prs.len());
    // Depth first from each root, children by `linked_at`; a cycle (no root) is picked up
    // by the second pass, which starts from the first PR not yet placed.
    for roots_only in [true, false] {
        for i in 0..live.len() {
            if placed[i] || (roots_only && !is_root(live[i])) {
                continue;
            }
            let mut stack = vec![i];
            while let Some(j) = stack.pop() {
                if placed[j] {
                    continue;
                }
                placed[j] = true;
                out.push(live[j]);
                if let Some(head) = live[j].head_ref.as_deref() {
                    // Pushed in reverse so the earliest-linked child comes next.
                    for k in (0..live.len()).rev() {
                        if !placed[k]
                            && live[k].repo == live[j].repo
                            && live[k].base_ref.as_deref() == Some(head)
                        {
                            stack.push(k);
                        }
                    }
                }
            }
        }
    }
    out.extend(closed);
    let of = u32::try_from(out.len()).unwrap_or(u32::MAX);
    out.into_iter()
        .zip(1..)
        .map(|(p, position)| TaskPr {
            position,
            of,
            ..p.clone()
        })
        .collect()
}

/// Rows of several tasks, grouped by task (in the order each task first appears) and each
/// task's PRs in stack order (see `stack_order`).
pub fn stacks(rows: Vec<TaskPr>) -> Vec<TaskPr> {
    let mut groups: Vec<(TaskId, Vec<TaskPr>)> = Vec::new();
    for pr in rows {
        match groups.iter_mut().find(|(t, _)| *t == pr.task_id) {
            Some((_, g)) => g.push(pr),
            None => groups.push((pr.task_id, vec![pr])),
        }
    }
    groups
        .into_iter()
        .flat_map(|(_, g)| stack_order(&g))
        .collect()
}

/// The one PR a caller means by "the task's PR", from a stack-ordered list: the last open
/// PR, else the last merged one, else the last (a closed PR).
pub fn current_pr(stack: &[TaskPr]) -> Option<&TaskPr> {
    use crate::domain::PrState;
    let last = |state: PrState| stack.iter().rev().find(|p| p.state == state);
    last(PrState::Open)
        .or_else(|| last(PrState::Merged))
        .or_else(|| stack.last())
}

/// Each task's current PR (`current_pr`) from `task_prs` rows, by task.
pub fn current_by_task(rows: &[TaskPr]) -> std::collections::HashMap<TaskId, TaskPr> {
    let mut by_task: std::collections::HashMap<TaskId, Vec<TaskPr>> =
        std::collections::HashMap::new();
    for p in rows {
        by_task.entry(p.task_id).or_default().push(p.clone());
    }
    by_task
        .into_iter()
        .filter_map(|(t, stack)| current_pr(&stack).map(|p| (t, p.clone())))
        .collect()
}

/// Where the PR `url` sits in a stack-ordered list: `(position, of)`.
pub(crate) fn linked_at_position(stack: &[TaskPr], url: &str) -> (u32, u32) {
    let of = u32::try_from(stack.len()).unwrap_or(u32::MAX);
    stack
        .iter()
        .find(|p| p.url == url)
        .map_or((of, of), |p| (p.position, p.of))
}

/// The `project_delivery.stages` column: a JSON array of stage strings.
pub fn stages_to_json(stages: &[DeliveryStage]) -> String {
    serde_json::Value::from(stages.iter().map(|s| s.as_str()).collect::<Vec<_>>()).to_string()
}

/// Reads `project_delivery.stages` back.
pub fn stages_from_json(text: &str) -> StoreResult<Vec<DeliveryStage>> {
    let names: Vec<String> = serde_json::from_str(text)
        .map_err(|e| StoreError::Corrupt(format!("delivery stages: {e}")))?;
    names
        .iter()
        .map(|s| s.parse().map_err(StoreError::Corrupt))
        .collect()
}

/// The furthest of a task's `task_stages` names, read back as one comma-separated list
/// (`group_concat` / `string_agg`); `None` without a row.
pub fn own_stages_max(list: Option<&str>) -> StoreResult<Option<DeliveryStage>> {
    let mut max = None;
    for name in list.into_iter().flat_map(|l| l.split(',')) {
        let stage: DeliveryStage = name.parse().map_err(StoreError::Corrupt)?;
        max = max.max(Some(stage));
    }
    Ok(max)
}

/// The history note of a task that a stage change finished.
pub fn delivered_note(stages: &[DeliveryStage]) -> String {
    match crate::delivery::stages::last_enabled(stages) {
        None => "delivery stages turned off".to_string(),
        Some(last) => format!("{} is now the last delivery stage", last.label()),
    }
}

/// One delivering task as the settings recompute reads it (under the write lock).
#[derive(Debug, Clone)]
pub(crate) struct DeliveringRow {
    pub task: TaskId,
    /// The task's own furthest stage (its `task_stages`; see `ParentState`).
    pub stage: Option<DeliveryStage>,
    pub has_pr: bool,
    pub children: Vec<ChildState>,
}

/// Whether new stages finish a delivering task. A task with a child that is not `done` or
/// `cancelled` (one reopened by a force release, say) stays delivering, as under the parent
/// rule (`recompute_parent`).
pub(crate) fn finished_by(stages: &[DeliveryStage], row: &DeliveringRow) -> bool {
    row.children
        .iter()
        .all(|c| matches!(c.status, TaskStatus::Done | TaskStatus::Cancelled))
        && completion_target(stages, row.stage, row.has_pr, &row.children) == CompletionTarget::Done
}

/// The `delivered` event a stage change records on a task it finished (the human acts).
/// What `Store::sync_project_delivery` writes for `project` (key `key`): its stored row
/// (or the defaults without one) with the five Release and deploy fields `effective` gives,
/// stamped `now`. `None` when the row already holds them and `force` is off.
pub fn synced_delivery(
    effective: &crate::settings::Effective,
    project: ProjectId,
    key: &str,
    row: Option<ProjectDelivery>,
    now: OffsetDateTime,
    force: bool,
) -> Option<ProjectDelivery> {
    let base = row.unwrap_or_else(|| ProjectDelivery::defaults_for(project, key, now));
    let mut want = effective.delivery(key, base.clone());
    if !force && want.same_release_fields(&base) {
        return None;
    }
    want.updated_at = now;
    Some(want)
}

pub(crate) fn stages_delivered_event(task: TaskId, d: &ProjectDelivery) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task,
        at: d.updated_at,
        actor: Actor::Human,
        kind: TaskEventKind::Delivered,
        note: Some(delivered_note(&d.stages)),
        payload: None,
    }
}

#[cfg(test)]
mod released_tests {
    use super::*;
    use DeliveryStage::{InPr, Merged, Released};

    const STAGES: &[DeliveryStage] = &[InPr, Merged, Released];

    fn child(status: TaskStatus, stage: Option<DeliveryStage>) -> ChildState {
        ChildState { status, stage }
    }

    fn ok(own: Option<DeliveryStage>, has_pr: bool, children: &[ChildState]) -> bool {
        released_complete(STAGES, own, has_pr, false, children, false, PlanState::None)
    }

    #[test]
    fn own_pr_at_last_stage_completes() {
        assert!(ok(Some(Released), true, &[]));
        assert!(!ok(Some(Merged), true, &[]));
        assert!(released_complete(
            &[InPr, Merged],
            Some(Merged),
            true,
            false,
            &[],
            false,
            PlanState::None
        ));
    }

    #[test]
    fn no_stages_open_pr_or_plan_refuse() {
        assert!(!released_complete(
            &[],
            Some(Released),
            true,
            false,
            &[],
            false,
            PlanState::None
        ));
        assert!(!released_complete(
            STAGES,
            Some(Released),
            true,
            true,
            &[],
            false,
            PlanState::None
        ));
        assert!(!released_complete(
            STAGES,
            Some(Released),
            true,
            false,
            &[],
            true,
            PlanState::Submitted
        ));
        assert!(released_complete(
            STAGES,
            Some(Released),
            true,
            false,
            &[],
            true,
            PlanState::Approved
        ));
    }

    #[test]
    fn children_gate_and_evidence() {
        let done = child(TaskStatus::Done, Some(Released));
        assert!(ok(None, false, &[done, child(TaskStatus::Cancelled, None)]));
        assert!(!ok(
            Some(Released),
            true,
            &[child(TaskStatus::Claimed, None)]
        ));
        assert!(!ok(
            Some(Released),
            true,
            &[child(TaskStatus::Delivering, Some(InPr))]
        ));
        // No PR: only a done child that delivered is evidence.
        assert!(!ok(None, false, &[]));
        assert!(!ok(None, false, &[child(TaskStatus::Done, None)]));
    }
}

#[cfg(test)]
mod stack_tests {
    use super::*;
    use crate::domain::{CiState, PrState, ReviewState};
    use time::macros::datetime;

    fn pr(n: i64, head: &str, base: &str, minute: u8, state: PrState) -> TaskPr {
        TaskPr {
            task_id: TaskId::new(),
            project_id: crate::domain::ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(n),
            url: format!("https://github.com/acme/web/pull/{n}"),
            linked_by: PrLinkedBy::Agent,
            head_ref: Some(head.into()),
            base_ref: Some(base.into()),
            head_sha: None,
            title: None,
            state,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: CiState::None,
            ci_failing: Vec::new(),
            checked_at: None,
            mergeable: None,
            review_state: ReviewState::None,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 0,
            review_marks: Default::default(),
            linked_at: datetime!(2026-12-02 10:00 UTC) + time::Duration::minutes(minute.into()),
            position: 0,
            of: 0,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
            merge_queue: None,
        }
    }

    fn order(prs: &[TaskPr]) -> Vec<(Option<i64>, u32, u32)> {
        stack_order(prs)
            .into_iter()
            .map(|p| (p.number, p.position, p.of))
            .collect()
    }

    #[test]
    fn single_pr_is_one_of_one() {
        let one = [pr(1, "a", "main", 0, PrState::Open)];
        assert_eq!(order(&one), vec![(Some(1), 1, 1)]);
        assert!(stack_order(&[]).is_empty());
    }

    #[test]
    fn chain_follows_bases_not_link_order() {
        let prs = [
            pr(3, "c", "b", 0, PrState::Open),
            pr(1, "a", "main", 1, PrState::Open),
            pr(2, "b", "a", 2, PrState::Open),
        ];
        assert_eq!(
            order(&prs),
            vec![(Some(1), 1, 3), (Some(2), 2, 3), (Some(3), 3, 3)]
        );
    }

    #[test]
    fn independent_prs_and_forks_follow_linked_at() {
        // #1 and #4 are both roots; #2 and #3 both stack on #1 (a fork).
        let prs = [
            pr(4, "d", "main", 3, PrState::Open),
            pr(3, "c", "a", 2, PrState::Open),
            pr(2, "b", "a", 1, PrState::Open),
            pr(1, "a", "main", 0, PrState::Open),
        ];
        let numbers: Vec<_> = order(&prs).into_iter().map(|o| o.0).collect();
        assert_eq!(numbers, vec![Some(1), Some(2), Some(3), Some(4)]);
    }

    #[test]
    fn gap_in_the_chain_starts_a_new_root() {
        // #2 (b on a) was unlinked: #3 (c on b) is a root of its own.
        let prs = [
            pr(3, "c", "b", 2, PrState::Open),
            pr(1, "a", "main", 0, PrState::Open),
        ];
        assert_eq!(order(&prs), vec![(Some(1), 1, 2), (Some(3), 2, 2)]);
    }

    #[test]
    fn closed_unmerged_prs_sit_last() {
        let prs = [
            pr(1, "a", "main", 0, PrState::Closed),
            pr(2, "a2", "main", 1, PrState::Open),
            pr(3, "b", "a2", 2, PrState::Open),
        ];
        let numbers: Vec<_> = order(&prs).into_iter().map(|o| o.0).collect();
        assert_eq!(numbers, vec![Some(2), Some(3), Some(1)]);
    }

    #[test]
    fn branches_stack_only_within_one_repository() {
        // acme/api#1's base `a` is a branch of acme/api, not acme/web#2's head `a`.
        let mut api = pr(1, "x", "a", 0, PrState::Open);
        api.repo = "acme/api".into();
        let prs = [api, pr(2, "a", "main", 1, PrState::Open)];
        assert_eq!(order(&prs), vec![(Some(1), 1, 2), (Some(2), 2, 2)]);
    }

    #[test]
    fn a_base_cycle_still_lists_every_pr_once() {
        let prs = [
            pr(1, "a", "b", 0, PrState::Open),
            pr(2, "b", "a", 1, PrState::Open),
        ];
        let numbers: Vec<_> = order(&prs).into_iter().map(|o| o.0).collect();
        assert_eq!(numbers, vec![Some(1), Some(2)]);
    }

    #[test]
    fn current_pr_is_last_open_then_last_merged_then_last() {
        let stack = stack_order(&[
            pr(1, "a", "main", 0, PrState::Merged),
            pr(2, "b", "a", 1, PrState::Open),
            pr(3, "c", "b", 2, PrState::Open),
        ]);
        assert_eq!(current_pr(&stack).and_then(|p| p.number), Some(3));
        let merged = stack_order(&[
            pr(1, "a", "main", 0, PrState::Merged),
            pr(2, "b", "a", 1, PrState::Merged),
            pr(3, "x", "main", 2, PrState::Closed),
        ]);
        assert_eq!(current_pr(&merged).and_then(|p| p.number), Some(2));
        let closed = stack_order(&[pr(1, "a", "main", 0, PrState::Closed)]);
        assert_eq!(current_pr(&closed).and_then(|p| p.number), Some(1));
        assert!(current_pr(&[]).is_none());
    }

    #[test]
    fn stacks_group_by_task_and_order_each() {
        let mut a1 = pr(1, "a", "main", 0, PrState::Open);
        let mut a2 = pr(2, "b", "a", 1, PrState::Open);
        let mut b1 = pr(3, "x", "main", 0, PrState::Open);
        let (ta, tb) = (TaskId::new(), TaskId::new());
        (a1.task_id, a2.task_id, b1.task_id) = (ta, ta, tb);
        let out: Vec<_> = stacks(vec![a2, b1, a1])
            .into_iter()
            .map(|p| (p.task_id, p.number, p.position, p.of))
            .collect();
        assert_eq!(
            out,
            vec![
                (ta, Some(1), 1, 2),
                (ta, Some(2), 2, 2),
                (tb, Some(3), 1, 1)
            ]
        );
    }

    #[test]
    fn current_by_task_picks_each_tasks_current_pr() {
        let mut a1 = pr(1, "a", "main", 0, PrState::Open);
        let mut a2 = pr(2, "b", "a", 1, PrState::Open);
        let mut b1 = pr(3, "x", "main", 0, PrState::Merged);
        let (ta, tb) = (TaskId::new(), TaskId::new());
        (a1.task_id, a2.task_id, b1.task_id) = (ta, ta, tb);
        let by = current_by_task(&stacks(vec![a2, b1, a1]));
        assert_eq!(by[&ta].number, Some(2));
        assert_eq!(by[&tb].number, Some(3));
    }
}
