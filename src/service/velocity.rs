//! Velocity and feature flow (docs/process-metrics.md): the `VelocityReport` built from the
//! `store::velocity` reads. Weeks and days are trailing: week `w` is
//! `[until - (w + 1) weeks, until - w weeks)`, day `d` likewise in 24-hour days. A bucket of
//! time (a feature's work, its waits on the owner) is the union of its intervals, so two
//! overlapping spans of two children count once. Percentiles are nearest rank.

use serde::Serialize;
use time::{Duration, OffsetDateTime};

use crate::domain::{ProjectId, TaskId};
use crate::store::{
    DeliveryMergeFilter, MergeQueueEvent, MergeQueueEventKind, ReleaseCadence, SpanLane, Store,
    StoreResult, TaskSpan, VelocityMerge,
};

/// The conventional-commit types a merge's title is counted under; anything else is
/// `other`.
pub const TYPES: [&str; 8] = [
    "feat", "fix", "perf", "refactor", "docs", "test", "chore", "revert",
];

/// The conventional type of `title` (`feat(ui)!: x` is `feat`; GitHub's `Revert "…"` is
/// `revert`), else `other`.
pub fn title_type(title: &str) -> &'static str {
    let t = title.trim_start();
    if t.starts_with("Revert \"") {
        return "revert";
    }
    let head = t.split(':').next().unwrap_or("");
    if head.len() == t.len() {
        return "other";
    }
    let word = head
        .split(['(', '!'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    TYPES.into_iter().find(|ty| *ty == word).unwrap_or("other")
}

/// The `pct`th percentile of `values` by nearest rank; `None` for no values.
pub fn percentile(values: impl IntoIterator<Item = i64>, pct: usize) -> Option<i64> {
    let mut v: Vec<i64> = values.into_iter().collect();
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let rank = (v.len() * pct).div_ceil(100);
    Some(v[rank.max(1) - 1])
}

/// The seconds `intervals` cover together, each clipped to `[from, to]`.
pub fn union_seconds(
    intervals: impl IntoIterator<Item = (OffsetDateTime, OffsetDateTime)>,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> i64 {
    let mut v: Vec<_> = intervals
        .into_iter()
        .map(|(a, b)| (a.max(from), b.min(to)))
        .filter(|(a, b)| a < b)
        .collect();
    v.sort();
    let mut total = Duration::ZERO;
    let mut cur: Option<(OffsetDateTime, OffsetDateTime)> = None;
    for (a, b) in v {
        match &mut cur {
            Some((_, e)) if a <= *e => *e = (*e).max(b),
            _ => {
                if let Some((s, e)) = cur {
                    total += e - s;
                }
                cur = Some((a, b));
            }
        }
    }
    if let Some((s, e)) = cur {
        total += e - s;
    }
    total.whole_seconds()
}

/// A percentile pair of one series in seconds (or lines).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Spread {
    pub samples: usize,
    pub p50: Option<i64>,
    pub p90: Option<i64>,
}

impl Spread {
    pub fn of(values: Vec<i64>) -> Self {
        Self {
            samples: values.len(),
            p50: percentile(values.iter().copied(), 50),
            p90: percentile(values, 90),
        }
    }
}

/// One trailing week of merges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VelocityWeek {
    /// Whole weeks before the snapshot (0 is the latest).
    pub weeks_before: i64,
    pub start: OffsetDateTime,
    /// Merges per type, in `TYPES` order then `other`; types with none are left out.
    pub by_type: Vec<(&'static str, i64)>,
    /// Opened to merged; merges whose opened time is not recorded are left out.
    pub lead_seconds: Spread,
    /// Lines added plus deleted in counted files; merges with no recorded size are left out.
    pub size_lines: Spread,
    /// Merges with no recorded lead time (older than Axle kept it).
    pub not_recorded: i64,
}

/// The weekly merge series of the `weeks` trailing weeks before `until`, oldest first.
pub fn velocity_weeks(
    merges: &[VelocityMerge],
    until: OffsetDateTime,
    weeks: i64,
) -> Vec<VelocityWeek> {
    (0..weeks)
        .rev()
        .map(|w| {
            let end = until - Duration::weeks(w);
            let start = end - Duration::weeks(1);
            let inside: Vec<_> = merges
                .iter()
                .filter(|m| m.merged_at >= start && m.merged_at < end)
                .collect();
            let by_type = TYPES
                .into_iter()
                .chain(["other"])
                .map(|ty| {
                    let n = inside.iter().filter(|m| title_type(&m.title) == ty).count();
                    (ty, n as i64)
                })
                .filter(|(_, n)| *n > 0)
                .collect();
            let lead = inside
                .iter()
                .filter_map(|m| {
                    m.opened_at
                        .map(|o| (m.merged_at - o).whole_seconds().max(0))
                })
                .collect();
            let size = inside
                .iter()
                .filter_map(|m| Some(m.additions? + m.deletions?))
                .collect();
            VelocityWeek {
                weeks_before: w,
                start,
                by_type,
                lead_seconds: Spread::of(lead),
                size_lines: Spread::of(size),
                not_recorded: inside.iter().filter(|m| m.opened_at.is_none()).count() as i64,
            }
        })
        .collect()
}

/// Where a feature's time went, each bucket the union of its spans, clipped to the
/// feature's start and done.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FeatureTime {
    /// An agent working on any task of the tree.
    pub work: i64,
    /// Blocked on another task or outside party (`agent`/`blocked`).
    pub blocked_on_others: i64,
    pub plan_approval: i64,
    pub blocked_on_you: i64,
    pub ready_to_merge: i64,
    /// In review or delivering (`agent`/`review`, `agent`/`delivering`).
    pub delivering: i64,
}

/// `spans`' buckets between `from` and `to`; an open span runs to `to`.
pub fn feature_time(spans: &[TaskSpan], from: OffsetDateTime, to: OffsetDateTime) -> FeatureTime {
    let bucket = |pick: &dyn Fn(&TaskSpan) -> bool| {
        union_seconds(
            spans
                .iter()
                .filter(|s| pick(s))
                .map(|s| (s.started_at, s.ended_at.unwrap_or(to))),
            from,
            to,
        )
    };
    let agent = |k: &'static str| move |s: &TaskSpan| s.lane == SpanLane::Agent && s.kind == k;
    let owner = |k: &'static str| move |s: &TaskSpan| s.lane == SpanLane::Owner && s.kind == k;
    FeatureTime {
        work: bucket(&agent("work")),
        blocked_on_others: bucket(&agent("blocked")),
        plan_approval: bucket(&owner("plan_approval")),
        blocked_on_you: bucket(&owner("blocked_on_you")),
        ready_to_merge: bucket(&owner("ready_to_merge")),
        delivering: bucket(&|s: &TaskSpan| {
            s.lane == SpanLane::Agent && (s.kind == "review" || s.kind == "delivering")
        }),
    }
}

/// One feature in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeatureReport {
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub title: String,
    pub done_at: OffsetDateTime,
    /// First claim in the tree to done; `None`: never claimed.
    pub cycle_seconds: Option<i64>,
    pub steps: i64,
    pub time: FeatureTime,
}

/// The WIP of one trailing day: tasks with any time in each status that day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct WipDay {
    pub days_before: i64,
    pub claimed: i64,
    pub blocked: i64,
    pub review: i64,
    pub delivering: i64,
}

/// The `days` trailing days before `until`, oldest first: each status counts a task once a
/// day when one of its spans of that status overlaps the day. Blocked is the agent's
/// blocks and the owner's `blocked_on_you` waits.
pub fn wip_days(spans: &[TaskSpan], until: OffsetDateTime, days: i64) -> Vec<WipDay> {
    (0..days)
        .rev()
        .map(|d| {
            let end = until - Duration::days(d);
            let start = end - Duration::days(1);
            let count = |pick: &dyn Fn(&TaskSpan) -> bool| {
                let mut tasks: Vec<TaskId> = spans
                    .iter()
                    .filter(|s| pick(s))
                    .filter(|s| s.started_at < end && s.ended_at.is_none_or(|e| e > start))
                    .map(|s| s.task_id)
                    .collect();
                tasks.sort();
                tasks.dedup();
                tasks.len() as i64
            };
            let agent =
                |k: &'static str| move |s: &TaskSpan| s.lane == SpanLane::Agent && s.kind == k;
            WipDay {
                days_before: d,
                claimed: count(&agent("work")),
                blocked: count(&|s: &TaskSpan| {
                    (s.lane == SpanLane::Agent && s.kind == "blocked")
                        || (s.lane == SpanLane::Owner && s.kind == "blocked_on_you")
                }),
                review: count(&agent("review")),
                delivering: count(&agent("delivering")),
            }
        })
        .collect()
}

/// Releases in the window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReleaseReport {
    pub releases: i64,
    /// The time between consecutive releases of a project.
    pub gap_seconds: Spread,
    /// Each released task, merged to released.
    pub lag_seconds: Spread,
}

pub fn release_report(c: &ReleaseCadence) -> ReleaseReport {
    let mut gaps = Vec::new();
    for (i, v) in c.versions.iter().enumerate() {
        if let Some(prev) = c.versions[..i]
            .iter()
            .rev()
            .find(|p| p.project_id == v.project_id)
        {
            gaps.push((v.released_at - prev.released_at).whole_seconds());
        }
    }
    ReleaseReport {
        releases: c.versions.len() as i64,
        gap_seconds: Spread::of(gaps),
        lag_seconds: Spread::of(c.lags.iter().map(|l| l.seconds()).collect()),
    }
}

/// Merge-queue health in the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct MergeQueueHealth {
    pub formed: i64,
    pub merged: i64,
    pub dequeued: i64,
    pub invalidated: i64,
    /// Dequeues the forge gave failed checks as the reason for.
    pub failed_checks: i64,
    /// `failed_checks / (merged + dequeued)`; `None` with neither.
    pub failure_rate: Option<f64>,
}

/// Whether a removal reason says the checks failed.
pub fn failed_checks(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| {
        matches!(
            r.trim().to_ascii_uppercase().as_str(),
            "FAILED_CHECKS" | "CI_FAILURE"
        )
    })
}

pub fn merge_queue_health(events: &[MergeQueueEvent]) -> MergeQueueHealth {
    let n = |k| events.iter().filter(|e| e.kind == k).count() as i64;
    let failed = events
        .iter()
        .filter(|e| e.kind == MergeQueueEventKind::Dequeued && failed_checks(e.reason.as_deref()))
        .count() as i64;
    let (merged, dequeued) = (
        n(MergeQueueEventKind::Merged),
        n(MergeQueueEventKind::Dequeued),
    );
    MergeQueueHealth {
        formed: n(MergeQueueEventKind::Formed),
        merged,
        dequeued,
        invalidated: n(MergeQueueEventKind::Invalidated),
        failed_checks: failed,
        failure_rate: (merged + dequeued > 0).then(|| failed as f64 / (merged + dequeued) as f64),
    }
}

/// Velocity and feature flow over one window.
#[derive(Debug, Clone, Serialize)]
pub struct VelocityReport {
    pub weeks: Vec<VelocityWeek>,
    pub features: Vec<FeatureReport>,
    /// Features' cycle times.
    pub cycle_seconds: Spread,
    /// Features' steps.
    pub steps: Spread,
    pub wip: Vec<WipDay>,
    pub releases: ReleaseReport,
    pub merge_queue: MergeQueueHealth,
}

/// The report for `filter`'s window: whole trailing weeks and days ending at `filter.until`.
pub async fn velocity_report(
    store: &dyn Store,
    filter: &DeliveryMergeFilter,
) -> StoreResult<VelocityReport> {
    let span = filter.until - filter.since;
    let weeks = span.whole_weeks().max(1);
    let days = span.whole_days().max(1);
    let merges = store.velocity_merges(filter).await?;
    let features: Vec<FeatureReport> = store
        .feature_flow(filter)
        .await?
        .into_iter()
        .map(|f| {
            let from = f.started_at.unwrap_or(f.done_at);
            FeatureReport {
                cycle_seconds: f.started_at.map(|s| (f.done_at - s).whole_seconds().max(0)),
                steps: f.steps,
                time: feature_time(&f.spans, from, f.done_at),
                task_id: f.task_id,
                project_id: f.project_id,
                title: f.title,
                done_at: f.done_at,
            }
        })
        .collect();
    let wip = wip_days(&store.wip_spans(filter).await?, filter.until, days);
    let releases = release_report(&store.release_cadence(filter).await?);
    let merge_queue = merge_queue_health(&store.merge_queue_events(filter).await?);
    Ok(VelocityReport {
        weeks: velocity_weeks(&merges, filter.until, weeks),
        cycle_seconds: Spread::of(features.iter().filter_map(|f| f.cycle_seconds).collect()),
        steps: Spread::of(features.iter().map(|f| f.steps).collect()),
        features,
        wip,
        releases,
        merge_queue,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_read_their_type() {
        assert_eq!(title_type("feat(ui)!: x"), "feat");
        assert_eq!(title_type("fix: y"), "fix");
        assert_eq!(title_type("Revert \"feat: z\""), "revert");
        assert_eq!(title_type("Update readme"), "other");
        assert_eq!(title_type("wip: thing"), "other");
    }

    #[test]
    fn percentiles_are_nearest_rank() {
        assert_eq!(percentile([10, 1, 2], 50), Some(2));
        assert_eq!(percentile([10, 1, 2], 90), Some(10));
        assert_eq!(percentile(Vec::<i64>::new(), 50), None);
    }
}
