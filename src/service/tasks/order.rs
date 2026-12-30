//! `TaskService`'s reprioritize plans: the project button's brief task, the check of a
//! plan's proposed `order`, and applying it when the human approves the plan. The order's
//! types, keys and preview are in `service::rank`.

use std::collections::{HashMap, HashSet};

use super::{Caller, NewTask, TaskError, TaskService};
use crate::domain::{
    Actor, MessageId, PlanState, Priority, ProjectId, Task, TaskEventKind, TaskId, TaskStatus,
};
use crate::events::Event;
use crate::service::rank::{self, Group, ORDER_MAX, OrderEntry, OrderItem, REASON_MAX};
use crate::store::{LeaseUpdate, RankWrite, TaskFilter, TransitionRequest};

/// The fixed title of the task the project page's Reprioritize backlog button files: a live
/// task with this title is the one the button returns to.
pub const REPRIORITIZE_TITLE: &str = "Reprioritize the backlog";

/// The fewest open and backlog tasks a project needs before an order means anything.
pub const REPRIORITIZE_MIN: usize = 2;

/// How often applying an order's ranks is tried again when a concurrent move beat it.
const APPLY_TRIES: usize = 3;

/// The longest title the brief lists, in characters: 400 lines stay under the body limit.
const BRIEF_TITLE_MAX: usize = 80;

/// What the Reprioritize backlog button did.
#[derive(Debug, Clone)]
pub enum Reprioritized {
    /// Filed a new plan-first task.
    Filed(Task),
    /// A live one was already there.
    Existing(Task),
    /// Fewer than `REPRIORITIZE_MIN` open and backlog tasks: nothing to order.
    TooFew,
}

impl Reprioritized {
    pub fn task(&self) -> Option<&Task> {
        match self {
            Self::Filed(t) | Self::Existing(t) => Some(t),
            Self::TooFew => None,
        }
    }
}

fn clip(title: &str) -> String {
    if title.chars().count() <= BRIEF_TITLE_MAX {
        return title.to_string();
    }
    let mut s: String = title.chars().take(BRIEF_TITLE_MAX - 1).collect();
    s.push('…');
    s
}

impl TaskService {
    /// The live reprioritize task of `project`, if there is one.
    pub async fn reprioritize_task(&self, project: ProjectId) -> Result<Option<Task>, TaskError> {
        Ok(self
            .store
            .list_tasks(&TaskFilter {
                project: Some(project),
                title: Some(REPRIORITIZE_TITLE.into()),
                ..TaskFilter::default()
            })
            .await?
            .into_iter()
            .find(|t| {
                t.title == REPRIORITIZE_TITLE
                    && !matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled)
            }))
    }

    /// Files (or returns the live) reprioritize task of `project`: an ordinary plan-first,
    /// high-priority task created by the human, whose body is the brief: the Queue and the
    /// Backlog as they are now and the rules of an order.
    pub async fn reprioritize(&self, project: ProjectId) -> Result<Reprioritized, TaskError> {
        if let Some(t) = self.reprioritize_task(project).await? {
            return Ok(Reprioritized::Existing(t));
        }
        let queue = rank::queue(&*self.store, Some(project)).await?;
        let mut backlog = self
            .store
            .list_tasks(&TaskFilter {
                project: Some(project),
                status: Some(TaskStatus::Backlog),
                ..TaskFilter::default()
            })
            .await?;
        rank::backlog_order(&mut backlog);
        let open: Vec<_> = queue.into_iter().flat_map(|g| g.picks).collect();
        if open.len() + backlog.len() < REPRIORITIZE_MIN {
            return Ok(Reprioritized::TooFew);
        }
        let body = brief(
            open.iter().map(|p| (&p.task, Some(p.unblocks))),
            open.len(),
            backlog.iter().map(|t| (t, None)),
            backlog.len(),
        );
        let task = self
            .create(
                Caller::Human,
                NewTask {
                    project_id: project,
                    title: REPRIORITIZE_TITLE.into(),
                    body,
                    requires_plan: Some(true),
                    priority: Some(Priority::High),
                    ..NewTask::default()
                },
            )
            .await?;
        Ok(Reprioritized::Filed(task))
    }

    /// `items` checked against the planning task `task`: 1 to `ORDER_MAX` tasks per group,
    /// none twice, each of `task`'s project and open (the Queue) or in the backlog, each with
    /// a one-line reason of at most `REASON_MAX` characters, no `urgent` and no priority for
    /// an urgent task. Returns the entries to store, in the order sent.
    pub(super) async fn check_order(
        &self,
        task: &Task,
        items: Vec<OrderItem>,
    ) -> Result<Vec<OrderEntry>, TaskError> {
        let bad = |m: String| Err(TaskError::InvalidOrder(m));
        let mut seen = HashSet::new();
        for i in &items {
            if !seen.insert(i.id) {
                return bad(format!("task {} is listed twice", i.id));
            }
            let reason = i.reason.trim();
            if reason.is_empty() || reason.contains(['\n', '\r']) {
                return bad(format!("task {}: give a one-line reason", i.id));
            }
            if reason.chars().count() > REASON_MAX {
                return bad(format!(
                    "task {}: a reason is at most {REASON_MAX} characters",
                    i.id
                ));
            }
            if i.priority == Some(Priority::Urgent) {
                return bad(format!(
                    "task {}: only the human sets urgent; use low, normal or high",
                    i.id
                ));
            }
        }
        let ids: Vec<TaskId> = items.iter().map(|i| i.id).collect();
        let found: HashMap<TaskId, Task> = self
            .store
            .get_tasks(&ids)
            .await?
            .into_iter()
            .map(|t| (t.id, t))
            .collect();
        // How many tasks wait on each open one: the Queue puts those others wait on first in
        // their priority, so the order must too.
        let open: Vec<TaskId> = found
            .values()
            .filter(|t| t.status == TaskStatus::Open)
            .map(|t| t.id)
            .collect();
        let waits: HashMap<TaskId, u32> = if open.is_empty() {
            HashMap::new()
        } else {
            self.store
                .autonomy_unblocks(&open)
                .await?
                .into_iter()
                .collect()
        };
        let mut per_group: HashMap<Group, usize> = HashMap::new();
        let mut entries = Vec::with_capacity(items.len());
        // The Queue orders by priority before rank: its list goes highest priority first.
        let mut queue_floor: Option<(Priority, u32)> = None;
        for i in items {
            let Some(t) = found.get(&i.id).filter(|t| t.project_id == task.project_id) else {
                return bad(format!("task {} is not a task of this project", i.id));
            };
            let Some(group) = Group::of(t.status) else {
                return bad(format!(
                    "task {} is {}: only open and backlog tasks are ordered",
                    i.id, t.status
                ));
            };
            if t.priority == Priority::Urgent && i.priority.is_some() {
                return bad(format!(
                    "task {} is urgent: only the human changes its priority",
                    i.id
                ));
            }
            let n = per_group.entry(group).or_default();
            *n += 1;
            if *n > ORDER_MAX {
                return bad(format!(
                    "at most {ORDER_MAX} tasks per group ({})",
                    group.label()
                ));
            }
            if group == Group::Queue {
                let tier = i.priority.unwrap_or(t.priority);
                let unblocks = waits.get(&i.id).copied().unwrap_or(0);
                if queue_floor.is_some_and(|(f, _)| tier.rank() > f.rank()) {
                    return bad(format!(
                        "task {}: the Queue orders by priority first, so list open tasks \
                         highest priority first",
                        i.id
                    ));
                }
                if queue_floor.is_some_and(|(f, n)| tier == f && unblocks > n) {
                    return bad(format!(
                        "task {}: {unblocks} tasks wait on it, and the Queue puts the tasks \
                         others wait on first in their priority, so list it above those fewer \
                         tasks wait on",
                        i.id
                    ));
                }
                queue_floor = Some((tier, unblocks));
            }
            entries.push(OrderEntry {
                id: i.id,
                group,
                was: t.priority,
                priority: i.priority.filter(|p| *p != t.priority),
                reason: i.reason.trim().to_string(),
            });
        }
        if entries.is_empty() {
            return bad("an order lists at least one task".into());
        }
        Ok(entries)
    }

    /// The order submitted with plan message `plan` of task `id`, if it carries one.
    pub(super) async fn plan_order(
        &self,
        id: TaskId,
        plan: MessageId,
    ) -> Result<Option<Vec<OrderEntry>>, TaskError> {
        let plan = serde_json::json!(plan);
        Ok(self
            .store
            .latest_task_events(&[id], TaskEventKind::PlanSubmitted)
            .await?
            .into_iter()
            .find(|e| e.payload.as_ref().and_then(|p| p.get("plan")) == Some(&plan))
            .and_then(|e| rank::order_of(&e)))
    }

    /// The target state of approving `order`, computed once from the groups as they are now
    /// (`order_target`). Recorded in the `plan_approved` payload, so applying it, and
    /// applying it again, writes the same absolute values.
    pub(super) async fn order_target(
        &self,
        project: ProjectId,
        plan: MessageId,
        order: &[OrderEntry],
    ) -> Result<OrderTarget, TaskError> {
        let groups = rank::groups(&*self.store, project).await?;
        Ok(order_target(plan, order, &groups))
    }

    /// The recovery for an approved order that was not fully applied (the server stopped or
    /// a store call failed after the approval committed): before `task` completes, an
    /// approved plan whose target has no `order_applied` event is applied now. Applying is
    /// idempotent, so a partial first attempt converges. One indexed read for a task with an
    /// approved plan, a second only when that approval carries an order.
    pub(super) async fn apply_pending_order(&self, task: &Task) -> Result<(), TaskError> {
        if task.plan_state != PlanState::Approved {
            return Ok(());
        }
        let Some(target) = self
            .store
            .latest_task_events(&[task.id], TaskEventKind::PlanApproved)
            .await?
            .into_iter()
            .next()
            .and_then(|e| serde_json::from_value::<OrderTarget>(e.payload?).ok())
        else {
            return Ok(());
        };
        if self
            .store
            .latest_task_events(&[task.id], TaskEventKind::OrderApplied)
            .await?
            .is_empty()
        {
            self.apply_target(task, &target).await?;
        }
        Ok(())
    }

    /// Applies an approved order's `target`. Each task still in its group (and not made
    /// urgent since) gets its target priority, set as the human in a write guarded on its
    /// group's status and on it not being urgent (one `priority_changed` each, none when it
    /// already has it), then its target rank. Every value is absolute, so applying the same
    /// target again changes nothing more. Ranks are written per group in one guarded write,
    /// read again up to `APPLY_TRIES` times when they moved underneath. Only once every write
    /// succeeded does one `order_applied` event on `carrier` record each named task's before
    /// and after and the skipped ids; an error before it leaves the order to be applied again
    /// (`apply_pending_order`). Never touches ids, created_at or threads.
    pub(super) async fn apply_target(
        &self,
        carrier: &Task,
        target: &OrderTarget,
    ) -> Result<(), TaskError> {
        let ids: Vec<TaskId> = target.tasks.iter().map(|t| t.id).collect();
        let by_id = |list: Vec<Task>| -> HashMap<TaskId, Task> {
            list.into_iter().map(|t| (t.id, t)).collect()
        };
        let live = |now: &HashMap<TaskId, Task>, t: &TargetTask| {
            now.get(&t.id).is_some_and(|n| !t.moved(n))
        };
        let before = by_id(self.store.get_tasks(&ids).await?);
        // Tasks whose guarded priority write found them moved: skipped, not ranked.
        let mut refused: HashSet<TaskId> = HashSet::new();
        for t in &target.tasks {
            if let Some(p) = t.priority
                && live(&before, t)
                && before[&t.id].priority != p
                && !self.set_priority_in(t.id, p, t.group.status()).await?
            {
                refused.insert(t.id);
            }
        }
        for group in [Group::Queue, Group::Backlog] {
            let mut done = false;
            for _ in 0..APPLY_TRIES {
                let now = by_id(self.store.get_tasks(&ids).await?);
                let mine: Vec<&TargetTask> = target
                    .tasks
                    .iter()
                    .filter(|t| t.group == group && !refused.contains(&t.id) && live(&now, t))
                    .collect();
                if mine.is_empty() {
                    done = true;
                    break;
                }
                let writes: Vec<RankWrite> =
                    mine.iter().map(|t| (t.id, Some(t.rank.clone()))).collect();
                let expect: Vec<RankWrite> = mine
                    .iter()
                    .map(|t| (t.id, now[&t.id].rank.clone()))
                    .collect();
                if self.store.set_task_ranks(&writes, &expect, None).await? {
                    done = true;
                    break;
                }
            }
            if !done {
                return Err(TaskError::InvalidOrder(
                    "its tasks kept moving while it was applied; completing the task applies it \
                     again"
                        .into(),
                ));
            }
        }
        let after = by_id(self.store.get_tasks(&ids).await?);
        let mut skipped = target.skipped.clone();
        let mut applied = Vec::new();
        for t in target.tasks.iter().filter(|t| t.named) {
            match (before.get(&t.id), after.get(&t.id)) {
                (Some(b), Some(a)) if !refused.contains(&t.id) && live(&after, t) => {
                    applied.push(serde_json::json!({
                        "id": t.id,
                        "group": t.group,
                        "priority": {"from": b.priority, "to": a.priority},
                        "rank": {"from": b.rank, "to": a.rank},
                    }))
                }
                _ => skipped.push(t.id),
            }
        }
        let note = format!(
            "order applied: {} tasks reordered, {} skipped",
            applied.len(),
            skipped.len()
        );
        let event = self.event(
            carrier.id,
            Actor::Human,
            TaskEventKind::OrderApplied,
            Some(note),
            Some(serde_json::json!({
                "plan": target.plan,
                "applied": applied,
                "skipped": skipped,
            })),
        );
        let req = TransitionRequest {
            end_live_run: false,
            task: carrier.id,
            from: vec![
                TaskStatus::Claimed,
                TaskStatus::Backlog,
                TaskStatus::Open,
                TaskStatus::Blocked,
                TaskStatus::Review,
                TaskStatus::Planning,
            ],
            to: None,
            owner: None,
            lease: LeaseUpdate::Keep,
            clear_owner: false,
            now: self.clock.now(),
            token: None,
            event,
            plan_from: None,
            plan_to: None,
            message: None,
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            lease_epoch: None,
            version: None,
            sanctioned: None,
            plan_only: None,
        };
        // Recorded only now, after every write: an error before this leaves the order to be
        // applied again, and applying it again converges.
        if let Some(done) = self.store.transition_task(&req).await? {
            self.after_transition(&done, &req.event, None).await;
        }
        self.emit(Event::QueueRanked { ranked: carrier.id }).await;
        Ok(())
    }
}

/// One task's place in an approved order's target state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TargetTask {
    pub id: TaskId,
    pub group: Group,
    /// Its rank once applied (a `rank::spread` key).
    pub rank: String,
    /// Its priority once applied; `None` keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// Its priority when the plan was approved (`OrderEntry::was` for a named task).
    pub was: Priority,
    /// Named by the order (else a task of the group it left out, ranked below).
    pub named: bool,
}

impl TargetTask {
    /// Whether `t`, as it is now, no longer takes this place: it left its group, or it was
    /// made urgent since (only the human sets urgent, and that stands).
    fn moved(&self, t: &Task) -> bool {
        Group::of(t.status) != Some(self.group)
            || (t.priority == Priority::Urgent && self.was != Priority::Urgent)
    }
}

/// The target state of an approved order, as the `plan_approved` payload records it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OrderTarget {
    /// The approved plan's message id.
    pub plan: MessageId,
    #[serde(rename = "order_target")]
    pub tasks: Vec<TargetTask>,
    /// Named tasks that had already left their group (or been made urgent) at approval.
    #[serde(rename = "order_skipped")]
    pub skipped: Vec<TaskId>,
}

/// The target of `order` (of plan `plan`) against `groups`, each group's tasks in their
/// present order: in each group the order names, its named tasks first in the order's
/// order, then the others in their order, ranked with `rank::spread` keys. A group the order
/// does not name is left out. Pure: the same inputs give the same target.
pub fn order_target(
    plan: MessageId,
    order: &[OrderEntry],
    groups: &[(Group, Vec<Task>)],
) -> OrderTarget {
    let mut tasks = Vec::new();
    let mut skipped = Vec::new();
    for (group, current) in groups {
        let mut named: Vec<&OrderEntry> = Vec::new();
        for e in order.iter().filter(|e| e.group == *group) {
            match current.iter().find(|t| t.id == e.id) {
                Some(t) if !rank::moved(e, t) => named.push(e),
                _ => skipped.push(e.id),
            }
        }
        if named.is_empty() {
            continue;
        }
        let rest: Vec<&Task> = current
            .iter()
            .filter(|t| !order.iter().any(|e| e.id == t.id))
            .collect();
        let mut keys = rank::spread(named.len() + rest.len()).into_iter();
        for e in named {
            tasks.push(TargetTask {
                id: e.id,
                group: *group,
                rank: keys.next().expect("a key per task"),
                priority: e.priority,
                was: e.was,
                named: true,
            });
        }
        for t in rest {
            tasks.push(TargetTask {
                id: t.id,
                group: *group,
                rank: keys.next().expect("a key per task"),
                priority: None,
                was: t.priority,
                named: false,
            });
        }
    }
    OrderTarget {
        plan,
        tasks,
        skipped,
    }
}

/// The reprioritize task's body: what to do, the rules, then the Queue in pick order and
/// the Backlog in rank order, each at most `ORDER_MAX` lines of `id · priority · unblocks N
/// · title`.
fn brief<'a>(
    queue: impl Iterator<Item = (&'a Task, Option<u32>)>,
    queue_len: usize,
    backlog: impl Iterator<Item = (&'a Task, Option<u32>)>,
    backlog_len: usize,
) -> String {
    let mut s = String::from(
        "Reorder this project's Queue (its open tasks) and Backlog (its parked tasks) so the \
         most valuable work comes first, and propose it as this task's plan.\n\n\
         Rules:\n\
         - Submit with task_propose_plan: the plan text explains the order; pass `order` (each \
         `{id, priority, reason}`, top first) and `model` (the one task_claim's next_step \
         named).\n\
         - An open task in `order` orders the Queue, a backlog task the Backlog: list each \
         group top first. Tasks you leave out keep their order, below the ones you name.\n\
         - The Queue orders by priority before rank (and tasks others wait on come first in \
         their priority): list open tasks highest priority first, counting the priority you \
         give.\n\
         - `priority` is optional: low, normal or high. Never urgent, and none for a task \
         that is urgent now: only the owner sets urgent.\n\
         - Give each task a reason: one line, at most 240 characters.\n\
         - Do not send auto_ok: the owner approves every reorder. When they approve, Axle \
         applies the order; then call task_complete, there is nothing to build.\n",
    );
    for (name, len, rows) in [
        (
            "Queue (open tasks, in pick order)",
            queue_len,
            queue.collect::<Vec<_>>(),
        ),
        (
            "Backlog (parked tasks, in rank order)",
            backlog_len,
            backlog.collect(),
        ),
    ] {
        s.push_str(&format!("\n{name}:\n"));
        if rows.is_empty() {
            s.push_str("(none)\n");
        }
        for (t, unblocks) in rows.iter().take(ORDER_MAX) {
            let waits = unblocks.map_or(String::new(), |n| format!(" · unblocks {n}"));
            s.push_str(&format!(
                "{} · {}{waits} · {}\n",
                t.id,
                t.priority,
                clip(&t.title)
            ));
        }
        if len > ORDER_MAX {
            s.push_str(&format!("({} more not listed)\n", len - ORDER_MAX));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_titles_are_clipped_in_the_brief() {
        assert_eq!(clip("short"), "short");
        let long = "x".repeat(200);
        assert_eq!(clip(&long).chars().count(), BRIEF_TITLE_MAX);
    }

    #[test]
    fn group_follows_status() {
        assert_eq!(Group::of(TaskStatus::Open), Some(Group::Queue));
        assert_eq!(Group::of(TaskStatus::Backlog), Some(Group::Backlog));
        assert_eq!(Group::of(TaskStatus::Claimed), None);
    }
}
