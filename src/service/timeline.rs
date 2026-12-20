//! The task timeline's read (docs/superpowers/specs/2026-12-18-task-timeline.md, "Read API"):
//! a task's spans, or a parent's and every descendant's (the rollup), one capped page at a
//! time, oldest first, with "where time went" totals by lane and kind. `/v1/tasks/{id}/timeline`
//! and the task page's Timeline panel both read through here. Reading changes nothing.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{ProjectId, Task, TaskId, short_id};
use crate::store::{SpanLane, SpanPage, Store, StoreResult, TaskSpan};

/// Spans on a page when the caller does not ask for a number, and the most it may ask.
pub const PAGE_DEFAULT: u32 = 200;
pub const PAGE_MAX: u32 = 500;
/// The most tasks a rollup reads (the parent first, then its descendants level by level).
pub const TREE_MAX: usize = 200;

/// What to read.
#[derive(Debug, Clone, Default)]
pub struct TimelineRequest {
    /// Also the descendants' spans (at any depth).
    pub rollup: bool,
    /// Only descendants homed in this project (and nothing below one that is not): an agent
    /// session reads its own project's work. `None` (the owner) reads every descendant.
    pub project: Option<ProjectId>,
    /// Only these lanes; empty is every lane.
    pub lanes: Vec<SpanLane>,
    pub since: Option<OffsetDateTime>,
    pub until: Option<OffsetDateTime>,
    /// The `older` cursor of the page after this one.
    pub before: Option<Cursor>,
    /// Spans on the page; clamped to `1..=PAGE_MAX`, `PAGE_DEFAULT` when unset.
    pub limit: Option<u32>,
}

/// A position in `(started_at, id)` order: `<unix microseconds>.<span id>` as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor(pub OffsetDateTime, pub Uuid);

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.0.unix_timestamp_nanos() / 1000, self.1)
    }
}

impl std::str::FromStr for Cursor {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        let (micros, id) = s.split_once('.').ok_or(())?;
        let micros: i128 = micros.parse().map_err(|_| ())?;
        let at = OffsetDateTime::from_unix_timestamp_nanos(micros.checked_mul(1000).ok_or(())?)
            .map_err(|_| ())?;
        Ok(Cursor(at, id.parse().map_err(|_| ())?))
    }
}

/// A task in the timeline: the root (depth 0) or a descendant.
#[derive(Debug, Clone, Serialize)]
pub struct TimelineTask {
    pub id: TaskId,
    pub short_id: String,
    pub title: String,
    pub status: &'static str,
    pub depth: u32,
    /// The task ids from the root down to this task's parent (empty for the root).
    pub path: Vec<TaskId>,
}

/// One span, with its task's depth below the root.
#[derive(Debug, Clone, Serialize)]
pub struct TimelineSpan {
    pub id: Uuid,
    pub task_id: TaskId,
    pub depth: u32,
    pub lane: SpanLane,
    pub kind: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub ended_at: Option<OffsetDateTime>,
    #[serde(rename = "ref")]
    pub source_ref: Option<String>,
    pub label: String,
    /// A point event (it ends when it starts).
    pub point: bool,
    /// A live interval (no end yet).
    pub open: bool,
    /// How long it ran, to now while open; 0 for a point.
    pub seconds: i64,
}

/// "Where time went": the summed length of one lane's intervals of one kind on the page.
/// Overlapping intervals (two children working at once) each count.
#[derive(Debug, Clone, Serialize)]
pub struct LaneTotal {
    pub lane: SpanLane,
    pub kind: String,
    pub seconds: i64,
    pub spans: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Timeline {
    pub task: TaskId,
    pub rollup: bool,
    /// The root first, then descendants level by level (each level oldest first).
    pub tasks: Vec<TimelineTask>,
    /// The rollup stopped at `TREE_MAX` tasks.
    pub tree_truncated: bool,
    /// This page, oldest start first (ties by id).
    pub spans: Vec<TimelineSpan>,
    /// A span on this page is still live.
    pub open: bool,
    /// By lane, then kind; only kinds with an interval on this page.
    pub totals: Vec<LaneTotal>,
    /// The cursor (`before`) of the next older page, when there is one.
    pub older: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub now: OffsetDateTime,
}

/// The timeline of `root` (a task the caller may read) at `now`.
pub async fn read(
    store: &dyn Store,
    root: &Task,
    req: &TimelineRequest,
    now: OffsetDateTime,
) -> StoreResult<Timeline> {
    let mut tasks = vec![node(root, Vec::new())];
    let mut tree_truncated = false;
    if req.rollup {
        // Level by level: one read per level, never more than TREE_MAX tasks.
        let mut seen: HashSet<TaskId> = HashSet::from([root.id]);
        let mut level = vec![root.id];
        while !level.is_empty() && !tree_truncated {
            let paths: HashMap<TaskId, Vec<TaskId>> = tasks
                .iter()
                .filter(|t| level.contains(&t.id))
                .map(|t| (t.id, t.path.iter().copied().chain([t.id]).collect()))
                .collect();
            let mut next = Vec::new();
            for child in store.children_of(&level).await? {
                if req.project.is_some_and(|p| p != child.project_id) || !seen.insert(child.id) {
                    continue;
                }
                if tasks.len() == TREE_MAX {
                    tree_truncated = true;
                    break;
                }
                let path = child
                    .parent_id
                    .and_then(|p| paths.get(&p).cloned())
                    .unwrap_or_default();
                next.push(child.id);
                tasks.push(node(&child, path));
            }
            level = next;
        }
    }
    let depth: HashMap<TaskId, u32> = tasks.iter().map(|t| (t.id, t.depth)).collect();
    let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
    let limit = req.limit.unwrap_or(PAGE_DEFAULT).clamp(1, PAGE_MAX);
    let mut page = store
        .task_spans_page(&SpanPage {
            tasks: &ids,
            lanes: &req.lanes,
            since: req.since,
            until: req.until,
            before: req.before.map(|c| (c.0, c.1)),
            limit: limit + 1,
        })
        .await?;
    let older = if page.len() > limit as usize {
        page.truncate(limit as usize);
        page.last().map(|s| Cursor(s.started_at, s.id).to_string())
    } else {
        None
    };
    page.reverse();
    let spans: Vec<TimelineSpan> = page.into_iter().map(|s| span(s, &depth, now)).collect();
    Ok(Timeline {
        task: root.id,
        rollup: req.rollup,
        open: spans.iter().any(|s| s.open),
        totals: totals(&spans),
        tasks,
        tree_truncated,
        spans,
        older,
        now,
    })
}

fn node(t: &Task, path: Vec<TaskId>) -> TimelineTask {
    TimelineTask {
        id: t.id,
        short_id: short_id(t.id),
        title: t.title.clone(),
        status: t.status.as_str(),
        depth: path.len() as u32,
        path,
    }
}

fn span(s: TaskSpan, depth: &HashMap<TaskId, u32>, now: OffsetDateTime) -> TimelineSpan {
    let point = s.ended_at == Some(s.started_at);
    let end = s.ended_at.unwrap_or(now).max(s.started_at);
    TimelineSpan {
        id: s.id,
        task_id: s.task_id,
        depth: depth.get(&s.task_id).copied().unwrap_or(0),
        lane: s.lane,
        kind: s.kind,
        started_at: s.started_at,
        open: s.ended_at.is_none(),
        ended_at: s.ended_at,
        source_ref: s.source_ref,
        label: s.label,
        point,
        seconds: (end - s.started_at).whole_seconds(),
    }
}

fn totals(spans: &[TimelineSpan]) -> Vec<LaneTotal> {
    let mut by: BTreeMap<(SpanLane, &str), (i64, usize)> = BTreeMap::new();
    for s in spans.iter().filter(|s| !s.point) {
        let e = by.entry((s.lane, s.kind.as_str())).or_default();
        e.0 += s.seconds;
        e.1 += 1;
    }
    by.into_iter()
        .map(|((lane, kind), (seconds, spans))| LaneTotal {
            lane,
            kind: kind.to_string(),
            seconds,
            spans,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn cursor_round_trips() {
        let c = Cursor(datetime!(2026-12-19 10:00:00.123456 UTC), Uuid::now_v7());
        assert_eq!(c.to_string().parse::<Cursor>(), Ok(c));
        assert!("nope".parse::<Cursor>().is_err());
        assert!("12.not-a-uuid".parse::<Cursor>().is_err());
        let huge = format!("{}.{}", i128::MAX, Uuid::nil());
        assert!(huge.parse::<Cursor>().is_err());
    }

    #[test]
    fn totals_sum_intervals_by_lane_and_kind() {
        let at = datetime!(2026-12-19 10:00 UTC);
        let mk = |lane, kind: &str, secs: i64, point| TimelineSpan {
            id: Uuid::now_v7(),
            task_id: TaskId::from(Uuid::nil()),
            depth: 0,
            lane,
            kind: kind.into(),
            started_at: at,
            ended_at: Some(at + time::Duration::seconds(secs)),
            source_ref: None,
            label: String::new(),
            point,
            open: false,
            seconds: secs,
        };
        let t = totals(&[
            mk(SpanLane::Agent, "work", 60, false),
            mk(SpanLane::Agent, "work", 30, false),
            mk(SpanLane::Owner, "block", 0, true),
            mk(SpanLane::Owner, "plan_approval", 600, false),
        ]);
        let got: Vec<_> = t
            .iter()
            .map(|t| (t.lane, t.kind.as_str(), t.seconds, t.spans))
            .collect();
        assert_eq!(
            got,
            vec![
                (SpanLane::Owner, "plan_approval", 600, 1),
                (SpanLane::Agent, "work", 90, 2),
            ]
        );
    }
}
