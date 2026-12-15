//! The task-flow rollup behind the process metrics' stage durations (`RollupDomain::TaskFlow`).
//!
//! - **`task_flow`**: one fact row per task, the marks the stage durations are measured
//!   between: `created_at`, the first `claimed` event, the task's own (not implied) `in_pr`,
//!   `merged` and `released` stages, `done_at`, the task's project, its first push (the
//!   earlier of its earliest PR's `createdAt` and its earliest PR link) and when it was
//!   deployed (its `deployed` stage, or its `released` stage when reaching it finished the
//!   task: `released` was the last stage enabled then).
//! - **`task_flow_rollup`**: per (UTC hour, project, stage) cell, the completed spans that
//!   end in that hour: their count and the sum of their durations in microseconds. A span
//!   counts in the hour its end mark falls in, once both marks are set and the end is not
//!   before the start (the raw query's rule).
//!
//! A writer that changes a task's marks (an event, a stage) recomputes that task's facts in
//! its transaction and adds the difference to the cells: the old spans subtracted, the new
//! ones added. A reopen that clears `done_at` therefore removes the cycle-time span.

use time::OffsetDateTime;

use crate::domain::ProjectId;
use crate::store::rollup::bucket_of;

/// The marks of one task (`task_flow`), as the raw stage query reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFlowFacts {
    pub project: ProjectId,
    pub created: OffsetDateTime,
    /// The first `claimed` event.
    pub claimed: Option<OffsetDateTime>,
    pub in_pr: Option<OffsetDateTime>,
    pub merged: Option<OffsetDateTime>,
    pub released: Option<OffsetDateTime>,
    pub done: Option<OffsetDateTime>,
    /// The first push: the earliest of its PRs' `createdAt` and their `linked_at`.
    pub first_push: Option<OffsetDateTime>,
    /// Its own `deployed` stage, or its `released` stage when reaching it finished the task.
    pub deployed: Option<OffsetDateTime>,
}

/// One completed span: its stage, its end mark and its duration in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowSpan {
    pub stage: &'static str,
    pub end: OffsetDateTime,
    pub micros: i64,
}

impl TaskFlowFacts {
    /// The completed spans, in `STAGES` order: both marks set and the end not before the
    /// start.
    pub fn spans(&self) -> Vec<FlowSpan> {
        let span = |stage, start: Option<OffsetDateTime>, end: Option<OffsetDateTime>| match (
            start, end,
        ) {
            (Some(start), Some(end)) if end >= start => Some(FlowSpan {
                stage,
                end,
                micros: i64::try_from((end - start).whole_microseconds()).unwrap_or(i64::MAX),
            }),
            _ => None,
        };
        [
            span("cycle_time", Some(self.created), self.done),
            span("open_to_claimed", Some(self.created), self.claimed),
            span("claimed_to_in_pr", self.claimed, self.in_pr),
            span("in_pr_to_merged", self.in_pr, self.merged),
            span("merged_to_released", self.merged, self.released),
            span("push_to_deployed", self.first_push, self.deployed),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// The cells these spans add to (`sign` 1), or take from (`sign` -1).
    fn cells(&self, sign: i64) -> Vec<FlowDelta> {
        self.spans()
            .into_iter()
            .map(|s| {
                let bucket = bucket_of(s.end);
                FlowDelta {
                    key: flow_cell_key(&bucket, self.project, s.stage),
                    bucket,
                    project: self.project,
                    stage: s.stage,
                    n: sign,
                    micros: sign * s.micros,
                }
            })
            .collect()
    }
}

/// `bucket|project|stage`: every part has a fixed shape, so no two cells share a key. The
/// SQL rebuild and backfill build the same text.
pub fn flow_cell_key(bucket: &str, project: ProjectId, stage: &str) -> String {
    format!("{bucket}|{project}|{stage}")
}

/// A change to one `task_flow_rollup` cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowDelta {
    pub key: String,
    pub bucket: String,
    pub project: ProjectId,
    pub stage: &'static str,
    pub n: i64,
    pub micros: i64,
}

/// The deltas that turn a task's `old` facts into its `new` ones (either missing), merged
/// per cell, without the zero changes, sorted by `cell_key` (the order every writer applies
/// them in).
pub fn flow_change(old: Option<&TaskFlowFacts>, new: Option<&TaskFlowFacts>) -> Vec<FlowDelta> {
    let mut by_key: std::collections::BTreeMap<String, FlowDelta> = Default::default();
    let cells = old
        .map(|o| o.cells(-1))
        .unwrap_or_default()
        .into_iter()
        .chain(new.map(|n| n.cells(1)).unwrap_or_default());
    for d in cells {
        match by_key.get_mut(&d.key) {
            Some(e) => {
                e.n += d.n;
                e.micros += d.micros;
            }
            None => {
                by_key.insert(d.key.clone(), d);
            }
        }
    }
    by_key
        .into_values()
        .filter(|d| d.n != 0 || d.micros != 0)
        .collect()
}

/// The buckets a task's `old` and `new` facts have spans in (a partial rebuild recomputes
/// them).
pub fn flow_buckets(old: Option<&TaskFlowFacts>, new: Option<&TaskFlowFacts>) -> Vec<String> {
    let mut out: Vec<String> = old
        .into_iter()
        .chain(new)
        .flat_map(|f| f.spans())
        .map(|s| bucket_of(s.end))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// One completed first-push-to-deployed span of a task (`task_flow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowSample {
    pub started_at: OffsetDateTime,
    pub ended_at: OffsetDateTime,
}

impl FlowSample {
    pub fn seconds(&self) -> i64 {
        (self.ended_at - self.started_at).whole_seconds().max(0)
    }
}

/// A partial rebuild touching more tasks than this rebuilds everything instead.
pub const FLOW_PARTIAL_LIMIT: usize = 2_000;

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn facts() -> TaskFlowFacts {
        TaskFlowFacts {
            project: uuid::Uuid::nil().into(),
            created: datetime!(2026-12-01 10:00 UTC),
            claimed: Some(datetime!(2026-12-01 10:30 UTC)),
            in_pr: Some(datetime!(2026-12-01 12:00:00.5 UTC)),
            merged: None,
            released: None,
            done: Some(datetime!(2026-12-01 10:45 UTC)),
            first_push: Some(datetime!(2026-12-01 11:00 UTC)),
            deployed: None,
        }
    }

    #[test]
    fn spans_need_both_marks_in_order() {
        let f = facts();
        let spans = f.spans();
        let stages: Vec<_> = spans.iter().map(|s| s.stage).collect();
        assert_eq!(
            stages,
            ["cycle_time", "open_to_claimed", "claimed_to_in_pr"]
        );
        assert_eq!(spans[2].micros, 5_400_500_000);
        let mut back = f.clone();
        back.claimed = Some(datetime!(2026-12-01 09:00 UTC));
        assert!(back.spans().iter().all(|s| s.stage != "open_to_claimed"));
        let mut deployed = f.clone();
        deployed.deployed = Some(datetime!(2026-12-02 11:00 UTC));
        let last = *deployed.spans().last().unwrap();
        assert_eq!(last.stage, "push_to_deployed");
        assert_eq!(last.micros, 86_400_000_000);
    }

    #[test]
    fn a_reopen_subtracts_the_old_span() {
        let old = facts();
        let mut new = old.clone();
        new.done = None;
        let d = flow_change(Some(&old), Some(&new));
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].stage, "cycle_time");
        assert_eq!((d[0].n, d[0].micros), (-1, -2_700_000_000));
        assert_eq!(
            d[0].key,
            format!("2026-12-01T10|{}|cycle_time", uuid::Uuid::nil())
        );
        assert!(flow_change(Some(&old), Some(&old)).is_empty());
        assert_eq!(flow_buckets(Some(&old), Some(&new)).len(), 2);
    }
}
