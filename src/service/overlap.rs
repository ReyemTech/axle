//! Ending a closed task's PR overlaps. A task that becomes `done` or `cancelled` while a PR
//! of it stays open loses its `pr` reservations (they are live only for open tasks), so the
//! delivery engine never sees the overlap end. `close_overlaps` records the stop instead.

use std::collections::{BTreeSet, HashMap};

use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{Actor, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus, short_id};
use crate::store::{ReservationSource, Store, StoreResult};

/// One pair: (the other task, this task's PR number, the other task's PR number).
type Pair = (TaskId, Option<i64>, Option<i64>);

/// When `task` is `done` or `cancelled`, appends a `pr_overlap` stop to it for each pair of
/// PRs (one of its own, one of another task's) whose latest `pr_overlap` event, in either
/// task's history, is still a start. Idempotent: a pair already stopped gets nothing.
/// Returns how many stops it recorded.
pub(crate) async fn close_overlaps(
    store: &dyn Store,
    now: OffsetDateTime,
    task: &Task,
) -> StoreResult<usize> {
    if !matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
        return Ok(0);
    }
    // The latest flip of each pair, by `(at, id)`: `true` for a start.
    let mut latest: HashMap<Pair, (OffsetDateTime, Uuid, bool)> = HashMap::new();
    let mut flip = |pair: Pair, e: &TaskEvent, overlapping: bool| {
        let entry = latest.entry(pair).or_insert((e.at, e.id, overlapping));
        if (e.at, e.id) >= (entry.0, entry.1) {
            *entry = (e.at, e.id, overlapping);
        }
    };
    let field = |e: &TaskEvent, k: &str| e.payload.as_ref().and_then(|p| p[k].as_i64());
    let overlapping = |e: &TaskEvent| e.payload.as_ref().is_some_and(|p| p["overlapping"] == true);
    let other_of = |e: &TaskEvent| {
        e.payload
            .as_ref()
            .and_then(|p| p["other_task"].as_str())
            .and_then(|s| s.parse::<Uuid>().ok())
            .map(TaskId::from)
    };

    // Other tasks a pair may involve: those this task's history names, and those with an open
    // PR in its project now (a start may be on their side only).
    let mut others = BTreeSet::new();
    for e in store.task_events(task.id).await? {
        if e.kind != TaskEventKind::PrOverlap {
            continue;
        }
        let Some(other) = other_of(&e) else { continue };
        others.insert(other);
        flip(
            (other, field(&e, "number"), field(&e, "other_number")),
            &e,
            overlapping(&e),
        );
    }
    for r in store.live_reservations(Some(task.project_id), now).await? {
        if r.source == ReservationSource::Pr && r.task.id != task.id {
            others.insert(r.task.id);
        }
    }
    for other in others {
        for e in store.task_events(other).await? {
            if e.kind == TaskEventKind::PrOverlap && other_of(&e) == Some(task.id) {
                flip(
                    (other, field(&e, "other_number"), field(&e, "number")),
                    &e,
                    overlapping(&e),
                );
            }
        }
    }

    let mut open: Vec<Pair> = latest
        .into_iter()
        .filter(|(_, (_, _, start))| *start)
        .map(|(pair, _)| pair)
        .collect();
    open.sort();
    let pr =
        |n: Option<i64>, none: &str| n.map_or_else(|| none.to_string(), |n| format!("PR #{n}"));
    for (other, number, other_number) in &open {
        let note = format!(
            "{} and {} (task {}) no longer change the same files: this task is {}",
            pr(*number, "Its PR"),
            pr(*other_number, "its open PR"),
            short_id(*other),
            task.status
        );
        store
            .append_task_event(&TaskEvent {
                id: Uuid::now_v7(),
                task_id: task.id,
                at: now,
                actor: Actor::Human,
                kind: TaskEventKind::PrOverlap,
                note: Some(note),
                payload: Some(serde_json::json!({
                    "overlapping": false,
                    "other_task": other.to_string(),
                    "number": number,
                    "other_number": other_number,
                })),
            })
            .await?;
    }
    Ok(open.len())
}
