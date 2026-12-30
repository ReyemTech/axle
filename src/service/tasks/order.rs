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
        let mut per_group: HashMap<Group, usize> = HashMap::new();
        let mut entries = Vec::with_capacity(items.len());
        // The Queue orders by priority before rank: its list goes highest priority first.
        let mut queue_floor: Option<Priority> = None;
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
                if queue_floor.is_some_and(|f| tier.rank() > f.rank()) {
                    return bad(format!(
                        "task {}: the Queue orders by priority first, so list open tasks \
                         highest priority first",
                        i.id
                    ));
                }
                queue_floor = Some(tier);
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

    /// The recovery for an approved order that was not applied (the server stopped or a store
    /// call failed right after the approval committed): before `task` completes, an approved
    /// plan with an order and no `order_applied` event is applied now. One indexed read for a
    /// task with an approved plan (its newest plan is the approved one: a claimed task's
    /// later proposals are spec changes), a second only when that plan has an order.
    pub(super) async fn apply_pending_order(&self, task: &Task) -> Result<(), TaskError> {
        if task.plan_state != PlanState::Approved {
            return Ok(());
        }
        let Some(submitted) = self
            .store
            .latest_task_events(&[task.id], TaskEventKind::PlanSubmitted)
            .await?
            .into_iter()
            .next()
        else {
            return Ok(());
        };
        let Some(order) = rank::order_of(&submitted) else {
            return Ok(());
        };
        let plan = submitted
            .payload
            .as_ref()
            .and_then(|p| serde_json::from_value::<MessageId>(p.get("plan")?.clone()).ok());
        if let Some(plan) = plan
            && self
                .store
                .latest_task_events(&[task.id], TaskEventKind::OrderApplied)
                .await?
                .is_empty()
        {
            self.apply_order(task, plan, &order).await?;
        }
        Ok(())
    }

    /// Applies the approved `order` of `carrier`'s plan `plan`. Tasks that left their group
    /// or were made urgent since are skipped. Each changed tier is set as the human (one
    /// `priority_changed` each); then each group is ranked afresh with `rank::spread` keys:
    /// the named tasks first, in the order's order, then the group's other tasks in their
    /// present order. A group whose ranks moved underneath is read again, up to
    /// `APPLY_TRIES` times, else its tasks are skipped. One `order_applied` event on the
    /// carrier records the before and after of each task and the skipped ids. Never touches
    /// ids, created_at or threads.
    pub(super) async fn apply_order(
        &self,
        carrier: &Task,
        plan: MessageId,
        order: &[OrderEntry],
    ) -> Result<(), TaskError> {
        let ids: Vec<TaskId> = order.iter().map(|e| e.id).collect();
        let before: HashMap<TaskId, Task> = self
            .store
            .get_tasks(&ids)
            .await?
            .into_iter()
            .map(|t| (t.id, t))
            .collect();
        let mut skipped: Vec<TaskId> = Vec::new();
        let mut live: Vec<&OrderEntry> = Vec::new();
        for e in order {
            match before.get(&e.id) {
                Some(t) if !rank::moved(e, t) => live.push(e),
                _ => skipped.push(e.id),
            }
        }
        for e in &live {
            if let Some(p) = e.priority
                && before[&e.id].priority != p
                && let Err(err) = self.set_priority(Caller::Human, e.id, p).await
            {
                eprintln!("axl: order: priority of task {} not applied: {err}", e.id);
            }
        }
        for group in [Group::Queue, Group::Backlog] {
            let named: Vec<TaskId> = live
                .iter()
                .filter(|e| e.group == group)
                .map(|e| e.id)
                .collect();
            if named.is_empty() {
                continue;
            }
            let mut done = false;
            for _ in 0..APPLY_TRIES {
                let current = rank::groups(&*self.store, carrier.project_id)
                    .await?
                    .into_iter()
                    .find(|(g, _)| *g == group)
                    .map(|(_, tasks)| tasks)
                    .unwrap_or_default();
                let mut list: Vec<&Task> = named
                    .iter()
                    .filter_map(|id| current.iter().find(|t| t.id == *id))
                    .collect();
                list.extend(current.iter().filter(|t| !named.contains(&t.id)));
                let keys = rank::spread(list.len());
                let writes: Vec<RankWrite> = list
                    .iter()
                    .zip(keys)
                    .map(|(t, k)| (t.id, Some(k)))
                    .collect();
                let expect: Vec<RankWrite> = list.iter().map(|t| (t.id, t.rank.clone())).collect();
                if self.store.set_task_ranks(&writes, &expect, None).await? {
                    skipped.extend(named.iter().filter(|id| !list.iter().any(|t| t.id == **id)));
                    done = true;
                    break;
                }
            }
            if !done {
                skipped.extend(&named);
            }
        }
        let after: HashMap<TaskId, Task> = self
            .store
            .get_tasks(&ids)
            .await?
            .into_iter()
            .map(|t| (t.id, t))
            .collect();
        let applied: Vec<serde_json::Value> = live
            .iter()
            .filter(|e| !skipped.contains(&e.id))
            .filter_map(|e| {
                let (b, a) = (before.get(&e.id)?, after.get(&e.id)?);
                Some(serde_json::json!({
                    "id": e.id,
                    "group": e.group,
                    "priority": {"from": b.priority, "to": a.priority},
                    "rank": {"from": b.rank, "to": a.rank},
                }))
            })
            .collect();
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
                "plan": plan,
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
        match self.store.transition_task(&req).await? {
            Some(done) => self.after_transition(&done, &req.event, None).await,
            None => eprintln!(
                "axl: the order of task {} was applied, but its event was not recorded",
                carrier.id
            ),
        }
        self.emit(Event::QueueRanked { ranked: carrier.id }).await;
        Ok(())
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
