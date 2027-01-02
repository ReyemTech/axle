//! The owner's manual rank within a priority (`Task::rank`) and the board's Queue view.
//!
//! A rank is a fractional index: base-62 digits in ASCII order (`0-9A-Za-z`), compared byte
//! by byte (SQLite's and Rust's order; Postgres stores the column with the "C" collation),
//! read as the digits after a point. A key strictly between any two keys always exists, so
//! moving a task between two ranked neighbours rewrites only its own row. A key never ends
//! in `0`, which keeps that true.

use std::collections::HashMap;

use crate::domain::{Priority, ProjectId, Task, TaskId, TaskStatus};
use crate::service::autonomy::pick::{self, Pick};
use crate::store::{RankWrite, Store, StoreError, TaskFilter};

const DIGITS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// One past the largest digit: the open upper bound.
const TOP: usize = 62;

/// How often a move is tried again when a concurrent change beat it to its neighbours.
const MOVE_TRIES: usize = 3;

fn digit(c: u8) -> usize {
    DIGITS.iter().position(|d| *d == c).unwrap_or(0)
}

/// A rank strictly between `lo` and `hi` (`None`: the start, the end). A `hi` that is not
/// above `lo` (ranks that collided) is ignored, so the result is at least after `lo`.
pub fn between(lo: Option<&str>, hi: Option<&str>) -> String {
    let lo = lo.unwrap_or("").as_bytes();
    let hi = hi.filter(|h| h.as_bytes() > lo).map(str::as_bytes);
    let mut out = Vec::new();
    let mut i = 0;
    // While `out` is a prefix of `hi`, `hi` bounds the next digit.
    let mut bounded = hi.is_some();
    loop {
        let a = lo.get(i).map_or(0, |c| digit(*c));
        let b = match hi {
            Some(h) if bounded => h.get(i).map_or(TOP, |c| digit(*c)),
            _ => TOP,
        };
        if a == b {
            out.push(DIGITS[a]);
            i += 1;
            continue;
        }
        let mid = (a + b) / 2;
        if mid > a {
            out.push(DIGITS[mid]);
            return String::from_utf8(out).expect("ASCII digits");
        }
        // `b` is `a + 1`: keep `a`, and anything above the rest of `lo` is below `hi`.
        out.push(DIGITS[a]);
        i += 1;
        bounded = false;
    }
}

/// The rank writes that put `moved` at index `pos` of `group`: one priority's other open
/// tasks in rank order (ranked by rank, then unranked oldest first). Between two ranked
/// neighbours, or at the top, that is one write. Placed below unranked tasks, those above the
/// new place are ranked first, in their order, so the move holds; the moved task comes last.
/// Ranks that tie (two tasks ranked apart, in different bands, that later meet) leave no room
/// between them: then every ranked task, and the moved one, is ranked afresh in the new order.
pub fn placement(
    group: &[(TaskId, Option<String>)],
    pos: usize,
    moved: TaskId,
) -> Vec<(TaskId, String)> {
    let pos = pos.min(group.len());
    let ranked = group.iter().take_while(|(_, r)| r.is_some()).count();
    let mut last = ranked.checked_sub(1).and_then(|i| group[i].1.clone());
    if group[..ranked].windows(2).any(|w| w[0].1 >= w[1].1) {
        let mut writes = Vec::new();
        let mut last: Option<String> = None;
        let upto = ranked.max(pos);
        for (i, (id, _)) in group[..upto].iter().enumerate() {
            if i == pos {
                let r = between(last.as_deref(), None);
                writes.push((moved, r.clone()));
                last = Some(r);
            }
            let r = between(last.as_deref(), None);
            writes.push((*id, r.clone()));
            last = Some(r);
        }
        if pos == upto {
            writes.push((moved, between(last.as_deref(), None)));
        }
        return writes;
    }
    if pos <= ranked {
        let lo = pos.checked_sub(1).and_then(|i| group[i].1.as_deref());
        let hi = group.get(pos).and_then(|(_, r)| r.as_deref());
        return vec![(moved, between(lo, hi))];
    }
    let mut writes = Vec::new();
    for (id, _) in &group[ranked..pos] {
        let r = between(last.as_deref(), None);
        writes.push((*id, r.clone()));
        last = Some(r);
    }
    writes.push((moved, between(last.as_deref(), None)));
    writes
}

/// Rank order within a priority: ranked first by rank, then unranked; oldest, then id.
fn rank_key(t: &Task) -> (bool, Option<&str>, time::OffsetDateTime, TaskId) {
    (t.rank.is_none(), t.rank.as_deref(), t.created_at, t.id)
}

/// One priority's open tasks in the Queue, in pick order.
#[derive(Debug, Clone)]
pub struct QueueGroup {
    pub priority: Priority,
    pub picks: Vec<Pick>,
}

/// The open tasks of `project` (every project: `None`), grouped by priority (urgent first;
/// empty priorities left out), each group in the pick order (`pick::order`) with how many
/// tasks wait on each.
pub async fn queue(
    store: &dyn Store,
    project: Option<ProjectId>,
) -> Result<Vec<QueueGroup>, StoreError> {
    let tasks = store
        .list_tasks(&TaskFilter {
            project,
            status: Some(TaskStatus::Open),
            ..TaskFilter::default()
        })
        .await?;
    let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
    let unblocks: HashMap<TaskId, u32> = if ids.is_empty() {
        HashMap::new()
    } else {
        store.autonomy_unblocks(&ids).await?.into_iter().collect()
    };
    let mut picks: Vec<Pick> = tasks
        .into_iter()
        .map(|t| {
            let n = unblocks.get(&t.id).copied().unwrap_or(0);
            Pick::open(t, n)
        })
        .collect();
    Ok(Priority::ALL
        .iter()
        .rev()
        .filter_map(|p| {
            let mut group: Vec<Pick> = picks
                .iter()
                .filter(|k| k.task.priority == *p)
                .cloned()
                .collect();
            picks.retain(|k| k.task.priority != *p);
            pick::order(&mut group);
            (!group.is_empty()).then_some(QueueGroup {
                priority: *p,
                picks: group,
            })
        })
        .collect())
}

/// A keyboard or touch move within a Queue group ("Move to…"), instead of a drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Position {
    Top,
    Up,
    Down,
    Bottom,
}

/// The `(after, before)` neighbours that move `id` to `to` within `group` (its priority's
/// task ids as the Queue shows them), for [`move_task`]; `None` when `id` is not in `group`,
/// `Some(None)` when it is already there (nothing to do).
pub fn neighbours(
    group: &[TaskId],
    id: TaskId,
    to: Position,
) -> Option<Option<(Option<TaskId>, Option<TaskId>)>> {
    let i = group.iter().position(|t| *t == id)?;
    let at = |j: Option<usize>| j.and_then(|j| group.get(j)).copied();
    let last = group.len() - 1;
    Some(match to {
        Position::Top | Position::Up if i == 0 => None,
        Position::Down | Position::Bottom if i == last => None,
        Position::Top => Some((None, at(Some(0)))),
        Position::Up => Some((at(i.checked_sub(2)), at(Some(i - 1)))),
        Position::Down => Some((at(Some(i + 1)), at(Some(i + 2)))),
        Position::Bottom => Some((at(Some(last)), None)),
    })
}

/// Why a rank change was refused.
#[derive(Debug, thiserror::Error)]
pub enum RankError {
    #[error("no such task")]
    NotFound,
    #[error("only open and backlog tasks are ranked")]
    NotOpen,
    #[error("the queue changed; reload it")]
    Stale,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Ranks open task `id` within its priority, between `after` and `before` (its new
/// neighbours as the Queue showed them, open tasks of the same priority; `None`: an end).
///
/// The Queue shows a priority in pick order: tasks others wait on first, then by rank. A
/// rank only orders a task among its band, the tasks that as many others wait on, so the
/// move is resolved there: just above `before` when it is in the band, else just below
/// `after`; a neighbour outside the band means an end of it. The whole band is the guard of
/// the write, so a concurrent move is read again and tried once more. Returns the task as it
/// is now.
pub async fn move_task(
    store: &dyn Store,
    id: TaskId,
    after: Option<TaskId>,
    before: Option<TaskId>,
) -> Result<Task, RankError> {
    for _ in 0..MOVE_TRIES {
        let task = store.get_task(id).await?.ok_or(RankError::NotFound)?;
        if task.status != TaskStatus::Open {
            return Err(RankError::NotOpen);
        }
        let group = store
            .list_tasks(&TaskFilter {
                status: Some(TaskStatus::Open),
                priority: Some(task.priority),
                ..TaskFilter::default()
            })
            .await?;
        let ids: Vec<TaskId> = group.iter().map(|t| t.id).collect();
        let waits: HashMap<TaskId, u32> =
            store.autonomy_unblocks(&ids).await?.into_iter().collect();
        let waits_on = |t: TaskId| waits.get(&t).copied().unwrap_or(0);
        let mine = waits_on(id);
        let known = |n: Option<TaskId>| n.is_none_or(|n| ids.contains(&n));
        if !known(after) || !known(before) || after == Some(id) || before == Some(id) {
            return Err(RankError::Stale);
        }
        let mut band: Vec<&Task> = group
            .iter()
            .filter(|t| t.id != id && waits_on(t.id) == mine)
            .collect();
        band.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
        let at = |n: Option<TaskId>| n.and_then(|n| band.iter().position(|t| t.id == n));
        let pos = match (at(after), at(before)) {
            (_, Some(b)) => b,
            (Some(a), None) => a + 1,
            // Both outside the band (or none): above it means its top, below it its end.
            (None, None) => match (after, before) {
                (Some(a), _) if waits_on(a) > mine => 0,
                (_, Some(b)) if waits_on(b) < mine => band.len(),
                (Some(_), None) => band.len(),
                _ => 0,
            },
        };
        let order: Vec<RankWrite> = band.iter().map(|t| (t.id, t.rank.clone())).collect();
        let writes: Vec<RankWrite> = placement(&order, pos, id)
            .into_iter()
            .map(|(t, r)| (t, Some(r)))
            .collect();
        let mut expect = order;
        expect.push((id, task.rank.clone()));
        if store
            .set_task_ranks(&writes, &expect, Some(task.priority))
            .await?
        {
            return store.get_task(id).await?.ok_or(RankError::NotFound);
        }
    }
    Err(RankError::Stale)
}

/// The backlog order of `tasks` (siblings: one project's top-level backlog items, or one
/// epic's children): ranked first by rank, then unranked oldest first. Priority does not
/// order the backlog.
pub fn backlog_order(tasks: &mut [Task]) {
    tasks.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
}

/// Moves backlog task `id` among its siblings (same parent, in the backlog) to sit between
/// `after` and `before` (its new neighbours as the Backlog page showed them; `None`: an end).
/// An epic's subtasks are ranked among all its parked subtasks; top-level siblings are those
/// of the page's section: `scope`'s backlog (the tasks taking part in it too) when the page
/// is scoped to a project, else the task's home project's own.
/// The siblings are the write's guard: a concurrent move is read again and tried once more.
/// Returns the task as it is now.
pub async fn move_in_backlog(
    store: &dyn Store,
    id: TaskId,
    after: Option<TaskId>,
    before: Option<TaskId>,
    scope: Option<ProjectId>,
) -> Result<Task, RankError> {
    for _ in 0..MOVE_TRIES {
        let task = store.get_task(id).await?.ok_or(RankError::NotFound)?;
        if task.status != TaskStatus::Backlog {
            return Err(RankError::NotOpen);
        }
        let mut siblings: Vec<Task> = store
            .list_tasks(&TaskFilter {
                // An epic's subtasks are its own, whatever their project.
                project: match task.parent_id {
                    Some(_) => None,
                    None => Some(scope.unwrap_or(task.project_id)),
                },
                status: Some(TaskStatus::Backlog),
                parent: task.parent_id,
                top_level: task.parent_id.is_none(),
                ..TaskFilter::default()
            })
            .await?
            .into_iter()
            .filter(|t| {
                t.id != id
                    && (task.parent_id.is_some()
                        || scope.is_some()
                        || t.project_id == task.project_id)
            })
            .collect();
        let known = |n: Option<TaskId>| n.is_none_or(|n| siblings.iter().any(|t| t.id == n));
        if !known(after) || !known(before) || after == Some(id) || before == Some(id) {
            return Err(RankError::Stale);
        }
        backlog_order(&mut siblings);
        let at = |n: Option<TaskId>| n.and_then(|n| siblings.iter().position(|t| t.id == n));
        let pos = match (at(after), at(before)) {
            (_, Some(b)) => b,
            (Some(a), None) => a + 1,
            (None, None) => 0,
        };
        let order: Vec<RankWrite> = siblings.iter().map(|t| (t.id, t.rank.clone())).collect();
        let writes: Vec<RankWrite> = placement(&order, pos, id)
            .into_iter()
            .map(|(t, r)| (t, Some(r)))
            .collect();
        let mut expect = order;
        expect.push((id, task.rank.clone()));
        if store.set_task_ranks(&writes, &expect, None).await? {
            return store.get_task(id).await?.ok_or(RankError::NotFound);
        }
    }
    Err(RankError::Stale)
}

/// Clears the rank of task `id`: it goes back among the unranked, oldest first.
pub async fn clear(store: &dyn Store, id: TaskId) -> Result<Task, RankError> {
    if !store.set_task_ranks(&[(id, None)], &[], None).await? {
        return Err(match store.get_task(id).await? {
            None => RankError::NotFound,
            Some(_) => RankError::NotOpen,
        });
    }
    store.get_task(id).await?.ok_or(RankError::NotFound)
}

/// Clears the rank of open task `id` only (the Queue's clear): a task that is not open, or
/// that left the queue for the backlog while the clear ran, is `NotOpen` with its rank
/// kept. The store's rank guard admits open and backlog tasks alike, so the clear expects
/// the rank it read, and a park that won the race gets its rank back (unless something set
/// another since).
pub async fn clear_open(store: &dyn Store, id: TaskId) -> Result<Task, RankError> {
    let task = store.get_task(id).await?.ok_or(RankError::NotFound)?;
    if task.status != TaskStatus::Open {
        return Err(RankError::NotOpen);
    }
    let had = task.rank.clone();
    if !store
        .set_task_ranks(&[(id, None)], &[(id, had.clone())], Some(task.priority))
        .await?
    {
        return Err(RankError::Stale);
    }
    let now = store.get_task(id).await?.ok_or(RankError::NotFound)?;
    if now.status != TaskStatus::Open {
        if had.is_some() {
            store
                .set_task_ranks(&[(id, had)], &[(id, None)], None)
                .await?;
        }
        return Err(RankError::NotOpen);
    }
    Ok(now)
}

/// `n` ascending rank keys of one width, spread evenly with room between them and none
/// ending in `0`: the keys an approved order (`task_propose_plan`'s `order`) writes, top first.
pub fn spread(n: usize) -> Vec<String> {
    let mut width = 1u32;
    while 62usize.pow(width) < 4 * (n + 1) {
        width += 1;
    }
    let total = 62usize.pow(width);
    (1..=n)
        .map(|i| {
            let mut v = i * total / (n + 1);
            // The step is at least 4, so the next key stays above.
            if v % 62 == 0 {
                v += 1;
            }
            (0..width)
                .rev()
                .map(|d| DIGITS[(v / 62usize.pow(d)) % 62] as char)
                .collect()
        })
        .collect()
}

/// Which list an order entry reorders: the Queue (open tasks) or the Backlog (parked ones).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    Queue,
    Backlog,
}

impl Group {
    /// The group of a task in `status`, if it is ordered at all.
    pub fn of(status: TaskStatus) -> Option<Self> {
        match status {
            TaskStatus::Open => Some(Self::Queue),
            TaskStatus::Backlog => Some(Self::Backlog),
            _ => None,
        }
    }

    pub fn status(self) -> TaskStatus {
        match self {
            Self::Queue => TaskStatus::Open,
            Self::Backlog => TaskStatus::Backlog,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queue => "Queue",
            Self::Backlog => "Backlog",
        }
    }
}

/// One task of a proposed order as the planner sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderItem {
    pub id: TaskId,
    /// The new priority tier; `None` keeps it.
    pub priority: Option<Priority>,
    /// Why it sits here: one line.
    pub reason: String,
}

/// One task of a validated order, as the `plan_submitted` payload stores it (`order`): its
/// group and priority when it was proposed, so approval can tell what moved since.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OrderEntry {
    pub id: TaskId,
    pub group: Group,
    pub was: Priority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    pub reason: String,
}

/// At most this many tasks per group in one order, and in the reprioritize brief.
pub const ORDER_MAX: usize = 200;
/// The longest reason, in characters.
pub const REASON_MAX: usize = 240;

/// The order stored with a `plan_submitted` event (`None`: a plan without one).
pub fn order_of(e: &crate::domain::TaskEvent) -> Option<Vec<OrderEntry>> {
    let order = e.payload.as_ref()?.get("order")?;
    serde_json::from_value(order.clone()).ok()
}

/// Whether an order entry no longer applies to `t` as it is now: it left its group, or it
/// was made urgent since (only the human sets urgent, and that stands).
pub fn moved(e: &OrderEntry, t: &Task) -> bool {
    Group::of(t.status) != Some(e.group)
        || (t.priority == Priority::Urgent && e.was != Priority::Urgent)
}

/// One task's line in an order's preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRow {
    /// Its new place, from 1.
    pub pos: usize,
    pub id: TaskId,
    /// `short_id` of `id`.
    pub short: String,
    pub title: String,
    /// Its place before, from 1 (`None`: it was not in the list).
    pub was: Option<usize>,
    /// The priority change in words: "Raised from normal to high", "Stays normal".
    pub priority: String,
    /// Agent-written.
    pub reason: String,
}

/// One group of an order's preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewGroup {
    pub group: Group,
    pub rows: Vec<PreviewRow>,
    /// Tasks the order names that left the group or were made urgent: left as they are.
    pub skipped: Vec<PreviewSkip>,
}

/// A task an order names that approving it would leave as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewSkip {
    pub id: TaskId,
    pub short: String,
    /// Agent-written.
    pub reason: String,
}

/// What approving an order would do, per group (groups it does not touch left out).
pub type Preview = Vec<PreviewGroup>;

/// The priority change in words.
pub fn priority_words(from: Priority, to: Option<Priority>) -> String {
    match to {
        Some(to) if to.rank() > from.rank() => format!("Raised from {from} to {to}"),
        Some(to) if to.rank() < from.rank() => format!("Lowered from {from} to {to}"),
        _ => format!("Stays {from}"),
    }
}

/// The preview of `order` against the groups as they are now: `current` holds each
/// group's tasks in their present order. Pure.
pub fn preview(order: &[OrderEntry], current: &[(Group, Vec<Task>)]) -> Preview {
    current
        .iter()
        .filter_map(|(group, tasks)| {
            let entries: Vec<&OrderEntry> = order.iter().filter(|e| e.group == *group).collect();
            if entries.is_empty() {
                return None;
            }
            let mut rows = Vec::new();
            let mut skipped = Vec::new();
            for e in entries {
                match tasks.iter().position(|t| t.id == e.id) {
                    Some(i) if !moved(e, &tasks[i]) => rows.push(PreviewRow {
                        pos: rows.len() + 1,
                        id: e.id,
                        short: crate::domain::short_id(e.id),
                        title: tasks[i].title.clone(),
                        was: Some(i + 1),
                        priority: priority_words(tasks[i].priority, e.priority),
                        reason: e.reason.clone(),
                    }),
                    _ => skipped.push(PreviewSkip {
                        id: e.id,
                        short: crate::domain::short_id(e.id),
                        reason: e.reason.clone(),
                    }),
                }
            }
            Some(PreviewGroup {
                group: *group,
                rows,
                skipped,
            })
        })
        .collect()
}

/// The live preview of the order submitted with plan message `plan` (`event`: the task's
/// latest `plan_submitted`); `None` when that plan carries no order.
pub async fn preview_of(
    store: &dyn Store,
    project: ProjectId,
    event: Option<&crate::domain::TaskEvent>,
    plan: crate::domain::MessageId,
) -> Result<Option<Preview>, StoreError> {
    let Some(order) = event
        .filter(|e| {
            e.payload.as_ref().and_then(|p| p.get("plan")) == Some(&serde_json::json!(plan))
        })
        .and_then(order_of)
    else {
        return Ok(None);
    };
    Ok(Some(preview(&order, &groups(store, project).await?)))
}

/// The open tasks of `project` in Queue order (priority, then pick order) and its backlog
/// in rank order: what an order reorders.
pub async fn groups(
    store: &dyn Store,
    project: ProjectId,
) -> Result<Vec<(Group, Vec<Task>)>, StoreError> {
    let queue: Vec<Task> = queue(store, Some(project))
        .await?
        .into_iter()
        .flat_map(|g| g.picks.into_iter().map(|p| p.task))
        .collect();
    let mut backlog = store
        .list_tasks(&TaskFilter {
            project: Some(project),
            status: Some(TaskStatus::Backlog),
            ..TaskFilter::default()
        })
        .await?;
    backlog_order(&mut backlog);
    Ok(vec![(Group::Queue, queue), (Group::Backlog, backlog)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbours_of_each_position() {
        let [a, b, c, d] = [(); 4].map(|_| TaskId::new());
        let g = [a, b, c, d];
        assert_eq!(
            neighbours(&g, c, Position::Top),
            Some(Some((None, Some(a))))
        );
        assert_eq!(
            neighbours(&g, c, Position::Up),
            Some(Some((Some(a), Some(b))))
        );
        assert_eq!(neighbours(&g, b, Position::Up), Some(Some((None, Some(a)))));
        assert_eq!(
            neighbours(&g, b, Position::Down),
            Some(Some((Some(c), Some(d))))
        );
        assert_eq!(
            neighbours(&g, c, Position::Down),
            Some(Some((Some(d), None)))
        );
        assert_eq!(
            neighbours(&g, a, Position::Bottom),
            Some(Some((Some(d), None)))
        );
        assert_eq!(neighbours(&g, a, Position::Up), Some(None));
        assert_eq!(neighbours(&g, d, Position::Bottom), Some(None));
        assert_eq!(neighbours(&g, TaskId::new(), Position::Top), None);
    }

    fn ok(k: &str) {
        assert!(!k.is_empty() && !k.ends_with('0'), "{k}");
        assert!(k.bytes().all(|c| DIGITS.contains(&c)), "{k}");
    }

    #[test]
    fn between_two_ranks() {
        for (lo, hi) in [
            ("V", "k"),
            ("1", "2"),
            ("0V", "1"),
            ("a", "a1"),
            ("Az", "B"),
        ] {
            let k = between(Some(lo), Some(hi));
            ok(&k);
            assert!(lo < k.as_str() && k.as_str() < hi, "{lo} < {k} < {hi}");
        }
    }

    #[test]
    fn before_the_first_and_after_the_last() {
        let first = between(None, None);
        ok(&first);
        let before = between(None, Some(&first));
        ok(&before);
        assert!(before < first);
        let after = between(Some(&first), None);
        ok(&after);
        assert!(after > first);
        // The extremes keep going.
        let low = between(None, Some("1"));
        assert!(low.as_str() < "1" && !low.is_empty());
        ok(&low);
        let high = between(Some("zzz"), None);
        assert!(high.as_str() > "zzz");
        ok(&high);
    }

    #[test]
    fn many_inserts_between_the_same_pair_stay_ordered() {
        // Always just after `lo`, and always just before `hi`.
        let (lo, hi) = ("V".to_string(), "W".to_string());
        let mut above = hi.clone();
        let mut below = lo.clone();
        let mut ups = vec![lo.clone()];
        for _ in 0..500 {
            above = between(Some(&lo), Some(&above));
            ok(&above);
            assert!(lo < above && above < hi);
            ups.push(above.clone());
            below = between(Some(&below), Some(&hi));
            ok(&below);
            assert!(lo < below && below < hi);
        }
        // Each new key sat below the one before it.
        assert!(ups[1..].windows(2).all(|w| w[0] > w[1]));
        assert!(above.len() < 120, "{}", above.len());
    }

    #[test]
    fn collided_ranks_still_give_a_key_after_lo() {
        let k = between(Some("V"), Some("V"));
        assert!(k.as_str() > "V");
        ok(&k);
    }

    fn id() -> TaskId {
        TaskId::new()
    }

    #[test]
    fn placement_between_ranked_writes_one_row() {
        let (a, b, c, m) = (id(), id(), id(), id());
        let group = vec![(a, Some("V".into())), (b, Some("k".into())), (c, None)];
        let w = placement(&group, 1, m);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].0, m);
        assert!("V" < w[0].1.as_str() && w[0].1.as_str() < "k");
        // At the top, and just after the last ranked one (still above the unranked).
        assert!(placement(&group, 0, m)[0].1.as_str() < "V");
        let w = placement(&group, 2, m);
        assert_eq!(w.len(), 1);
        assert!(w[0].1.as_str() > "k");
    }

    #[test]
    fn placement_with_tied_ranks_ranks_afresh() {
        let (a, b, c, m) = (id(), id(), id(), id());
        let group = vec![(a, Some("V".into())), (b, Some("V".into())), (c, None)];
        let w = placement(&group, 1, m);
        assert_eq!(w.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [a, m, b]);
        assert!(w.windows(2).all(|p| p[0].1 < p[1].1), "{w:?}");
        let w = placement(&group, 3, m);
        assert_eq!(w.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [a, b, c, m]);
        assert!(w.windows(2).all(|p| p[0].1 < p[1].1), "{w:?}");
    }

    #[test]
    fn placement_below_unranked_ranks_those_above() {
        let (a, b, c, m) = (id(), id(), id(), id());
        let group = vec![(a, Some("V".into())), (b, None), (c, None)];
        let w = placement(&group, 3, m);
        assert_eq!(w.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [b, c, m]);
        let ranks: Vec<&str> = std::iter::once("V")
            .chain(w.iter().map(|(_, r)| r.as_str()))
            .collect();
        assert!(ranks.windows(2).all(|p| p[0] < p[1]), "{ranks:?}");
        // Nothing ranked yet: the first move to the top is one write.
        let group = vec![(a, None), (b, None)];
        assert_eq!(placement(&group, 0, m), vec![(m, between(None, None))]);
    }
    #[test]
    fn spread_is_ascending_fixed_width_and_never_ends_in_zero() {
        for n in [0, 1, 2, 3, 15, 61, 200, 1000] {
            let keys = spread(n);
            assert_eq!(keys.len(), n);
            keys.iter().for_each(|k| ok(k));
            assert!(keys.windows(2).all(|w| w[0] < w[1]), "{n}: {keys:?}");
            assert!(keys.iter().all(|k| k.len() == keys[0].len()));
            // Room stays between neighbours for a later manual move.
            if let [a, b, ..] = &keys[..] {
                let m = between(Some(a), Some(b));
                assert!(a < &m && &m < b);
            }
        }
    }
}
