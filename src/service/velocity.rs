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
    /// Lines added and deleted in counted files, merges with a recorded size.
    pub additions: i64,
    pub deletions: i64,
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
                additions: inside.iter().filter_map(|m| m.additions).sum(),
                deletions: inside.iter().filter_map(|m| m.deletions).sum(),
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
    /// In review or delivering (`agent`/`review`, `agent`/`delivering`), less
    /// `merged_to_released`.
    pub delivering: i64,
    /// The tree's last merge until that task's release (`delivery`/`merged` to
    /// `delivery`/`released`); 0 without a release.
    pub merged_to_released: i64,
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
    let point = |kind: &'static str| {
        spans
            .iter()
            .filter(move |s| s.lane == SpanLane::Delivery && s.kind == kind)
    };
    // The last merge in the tree, and that task's release.
    let wait = point("merged").max_by_key(|m| m.started_at).and_then(|m| {
        point("released")
            .find(|r| r.task_id == m.task_id)
            .map(|r| (m.started_at, r.started_at))
    });
    let delivering = spans
        .iter()
        .filter(|s| s.lane == SpanLane::Agent && (s.kind == "review" || s.kind == "delivering"))
        .map(|s| (s.started_at, s.ended_at.unwrap_or(to)));
    let (delivering, merged_to_released) = match wait {
        Some((merged, released)) => (
            union_seconds(delivering.clone(), from, merged.min(to))
                + union_seconds(delivering, released.max(merged).max(from), to),
            union_seconds([(merged, released)], from, to),
        ),
        None => (union_seconds(delivering, from, to), 0),
    };
    FeatureTime {
        work: bucket(&agent("work")),
        blocked_on_others: bucket(&agent("blocked")),
        plan_approval: bucket(&owner("plan_approval")),
        blocked_on_you: bucket(&owner("blocked_on_you")),
        ready_to_merge: bucket(&owner("ready_to_merge")),
        delivering,
        merged_to_released,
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
    /// Released tasks whose lag was over 24 hours.
    pub lag_over_day: i64,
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
        lag_over_day: c.lags.iter().filter(|l| l.seconds() > 86_400).count() as i64,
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

/// One trailing week of merge-queue outcomes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct QueueWeek {
    pub merged: i64,
    pub failed_checks: i64,
    /// Dequeues for any other reason.
    pub other_dequeues: i64,
}

/// A dequeue reason in words: GitHub's `FAILED_CHECKS` is `failed checks`.
pub fn reason_words(reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => r.replace('_', " ").to_lowercase(),
        None => "no reason given".to_string(),
    }
}

/// One trailing week of features done.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FeatureWeek {
    pub cycle_seconds: Spread,
    /// Every feature's buckets added up.
    pub time: FeatureTime,
}

/// The step buckets of steps per feature against cycle time.
pub const STEP_BUCKETS: [&str; 5] = ["0", "1", "2", "3–4", "5+"];

fn step_bucket(steps: i64) -> usize {
    match steps {
        ..=0 => 0,
        1 => 1,
        2 => 2,
        3 | 4 => 3,
        _ => 4,
    }
}

/// Per `STEP_BUCKETS` bucket: the cycle times of its features (a feature never claimed has
/// none) and how many features it holds, claimed or not.
pub fn step_rows(features: &[FeatureReport]) -> (Vec<Spread>, Vec<i64>) {
    let mut cycles = vec![Vec::new(); STEP_BUCKETS.len()];
    let mut counts = vec![0; STEP_BUCKETS.len()];
    for f in features {
        let b = step_bucket(f.steps);
        cycles[b].extend(f.cycle_seconds);
        counts[b] += 1;
    }
    (cycles.into_iter().map(Spread::of).collect(), counts)
}

/// The index of the trailing period `at` falls in (0 is the latest), counted in `len`
/// periods back from `until`; `None` outside the `n` periods.
fn trailing(at: OffsetDateTime, until: OffsetDateTime, len: Duration, n: i64) -> Option<usize> {
    (0..n)
        .find(|w| at >= until - len * (*w as i32 + 1) && at < until - len * (*w as i32))
        .map(|w| (n - 1 - w) as usize)
}

/// The weeks of the tiles' sparklines, whatever the window.
pub const TREND_WEEKS: i64 = 12;

/// Velocity and feature flow over one window.
#[derive(Debug, Clone, Serialize)]
pub struct VelocityReport {
    pub weeks: Vec<VelocityWeek>,
    /// Merges in the window and in the one before it.
    pub merged: i64,
    pub previous_merged: i64,
    /// Merges in the window per type, in `TYPES` order then `other`, every type listed.
    pub by_type: Vec<(&'static str, i64)>,
    /// Features done per trailing week, oldest first.
    pub feature_weeks: Vec<FeatureWeek>,
    /// Per `STEP_BUCKETS` bucket: the features' cycle times (features never claimed are
    /// left out of the percentiles) ...
    pub step_buckets: Vec<Spread>,
    /// ... and every feature done, claimed or not.
    pub step_features: Vec<i64>,
    /// The cycle times of the features done in the previous window.
    pub previous_cycle_seconds: Spread,
    /// Merges per trailing week over the last `TREND_WEEKS` weeks, oldest first.
    pub merged_trend: Vec<i64>,
    /// Features' cycle time p50 per trailing week over the last `TREND_WEEKS` weeks (by
    /// done), oldest first; `None` for a week with none.
    pub cycle_trend: Vec<Option<i64>>,
    /// Releases per trailing week, oldest first.
    pub release_weeks: Vec<i64>,
    /// Merge-queue outcomes per trailing week, oldest first.
    pub queue_weeks: Vec<QueueWeek>,
    /// Dequeues by reason in words, most first.
    pub dequeue_reasons: Vec<(String, i64)>,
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
/// Merges and features are read over the window before it too, for the comparisons, and over
/// at least `TREND_WEEKS` weeks, for the sparklines; the five reads run at once.
pub async fn velocity_report(
    store: &dyn Store,
    filter: &DeliveryMergeFilter,
) -> StoreResult<VelocityReport> {
    let span = filter.until - filter.since;
    let weeks = span.whole_weeks().max(1);
    let days = span.whole_days().max(1);
    let before = filter.since - span;
    let week = Duration::weeks(1);
    let wide = DeliveryMergeFilter {
        since: before.min(filter.until - week * TREND_WEEKS as i32),
        ..*filter
    };
    let (merges, flows, wip_spans, cadence, events) = tokio::try_join!(
        store.velocity_merges(&wide),
        store.feature_flow(&wide),
        store.wip_spans(filter),
        store.release_cadence(filter),
        store.merge_queue_events(filter),
    )?;
    let mut merged_trend = vec![0; TREND_WEEKS as usize];
    for m in &merges {
        if let Some(i) = trailing(m.merged_at, filter.until, week, TREND_WEEKS) {
            merged_trend[i] += 1;
        }
    }
    let (merges, previous): (Vec<_>, Vec<_>) = merges
        .into_iter()
        .filter(|m| m.merged_at >= before)
        .partition(|m| m.merged_at >= filter.since);
    let all: Vec<FeatureReport> = flows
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
    let mut trend_cycles = vec![Vec::new(); TREND_WEEKS as usize];
    for f in &all {
        if let Some(i) = trailing(f.done_at, filter.until, week, TREND_WEEKS) {
            trend_cycles[i].extend(f.cycle_seconds);
        }
    }
    let cycle_trend = trend_cycles
        .into_iter()
        .map(|c| percentile(c, 50))
        .collect();
    let (features, previous_features): (Vec<_>, Vec<_>) = all
        .into_iter()
        .filter(|f| f.done_at >= before)
        .partition(|f| f.done_at >= filter.since);
    let wip = wip_days(&wip_spans, filter.until, days);
    let releases = release_report(&cadence);
    let merge_queue = merge_queue_health(&events);
    let mut feature_cycles = vec![Vec::new(); weeks as usize];
    let mut feature_weeks = vec![FeatureWeek::default(); weeks as usize];
    let (step_buckets, step_features) = step_rows(&features);
    for f in &features {
        let cycle = f.cycle_seconds;
        if let Some(i) = trailing(f.done_at, filter.until, week, weeks) {
            feature_cycles[i].extend(cycle);
            let t = &mut feature_weeks[i].time;
            t.work += f.time.work;
            t.blocked_on_others += f.time.blocked_on_others;
            t.plan_approval += f.time.plan_approval;
            t.blocked_on_you += f.time.blocked_on_you;
            t.ready_to_merge += f.time.ready_to_merge;
            t.delivering += f.time.delivering;
            t.merged_to_released += f.time.merged_to_released;
        }
    }
    for (w, cycles) in feature_weeks.iter_mut().zip(feature_cycles) {
        w.cycle_seconds = Spread::of(cycles);
    }
    let mut release_weeks = vec![0; weeks as usize];
    for v in &cadence.versions {
        if let Some(i) = trailing(v.released_at, filter.until, week, weeks) {
            release_weeks[i] += 1;
        }
    }
    let mut queue_weeks = vec![QueueWeek::default(); weeks as usize];
    let mut reasons: Vec<(String, i64)> = Vec::new();
    for e in &events {
        let failed = failed_checks(e.reason.as_deref());
        if e.kind == MergeQueueEventKind::Dequeued {
            let words = reason_words(e.reason.as_deref());
            match reasons.iter_mut().find(|(r, _)| *r == words) {
                Some((_, n)) => *n += 1,
                None => reasons.push((words, 1)),
            }
        }
        let Some(i) = trailing(e.at, filter.until, week, weeks) else {
            continue;
        };
        match e.kind {
            MergeQueueEventKind::Merged => queue_weeks[i].merged += 1,
            MergeQueueEventKind::Dequeued if failed => queue_weeks[i].failed_checks += 1,
            MergeQueueEventKind::Dequeued => queue_weeks[i].other_dequeues += 1,
            _ => {}
        }
    }
    reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(VelocityReport {
        weeks: velocity_weeks(&merges, filter.until, weeks),
        merged: merges.len() as i64,
        previous_merged: previous.len() as i64,
        by_type: TYPES
            .into_iter()
            .chain(["other"])
            .map(|ty| {
                let n = merges.iter().filter(|m| title_type(&m.title) == ty).count();
                (ty, n as i64)
            })
            .collect(),
        feature_weeks,
        step_buckets,
        step_features,
        previous_cycle_seconds: Spread::of(
            previous_features
                .iter()
                .filter_map(|f| f.cycle_seconds)
                .collect(),
        ),
        merged_trend,
        cycle_trend,
        release_weeks,
        queue_weeks,
        dequeue_reasons: reasons,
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
    fn trailing_periods_match_the_weeks() {
        let until = time::macros::datetime!(2026-12-09 0:00 UTC);
        let w = Duration::weeks(1);
        // A week's start is in it, its end is not (as in `velocity_weeks`).
        assert_eq!(trailing(until - w, until, w, 2), Some(1));
        assert_eq!(trailing(until - Duration::seconds(1), until, w, 2), Some(1));
        assert_eq!(
            trailing(until - w - Duration::seconds(1), until, w, 2),
            Some(0)
        );
        assert_eq!(trailing(until, until, w, 2), None);
        assert_eq!(
            trailing(until - w * 2 - Duration::seconds(1), until, w, 2),
            None
        );
        assert_eq!(step_bucket(4), 3);
        assert_eq!(reason_words(Some("FAILED_CHECKS")), "failed checks");
        assert_eq!(reason_words(None), "no reason given");
    }

    #[test]
    fn step_rows_count_features_never_claimed() {
        let feature = |steps, cycle_seconds| FeatureReport {
            task_id: TaskId::from(uuid::Uuid::now_v7()),
            project_id: ProjectId::from(uuid::Uuid::now_v7()),
            title: "f".into(),
            done_at: time::macros::datetime!(2026-12-09 0:00 UTC),
            cycle_seconds,
            steps,
            time: FeatureTime::default(),
        };
        // Two features with 1 step, one never claimed (no cycle time), one with 3.
        let (spreads, counts) =
            step_rows(&[feature(1, Some(3_600)), feature(1, None), feature(3, None)]);
        assert_eq!(counts, [0, 2, 0, 1, 0]);
        assert_eq!(spreads[1].samples, 1, "the unclaimed one has no cycle time");
        assert_eq!(spreads[1].p50, Some(3_600));
        assert_eq!(spreads[3].samples, 0);
        assert_eq!(spreads[3].p50, None);
    }

    #[test]
    fn percentiles_are_nearest_rank() {
        assert_eq!(percentile([10, 1, 2], 50), Some(2));
        assert_eq!(percentile([10, 1, 2], 90), Some(10));
        assert_eq!(percentile(Vec::<i64>::new(), 50), None);
    }
}
