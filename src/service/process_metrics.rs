//! Shared filtering and metric definitions for the signed-in page and the JSON API.

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

use super::settings;
use crate::delivery::followups::{FOLLOWUP_WINDOW, FollowupCounts};
use crate::domain::{ProjectId, TaskId};
use crate::store::{
    DeliveryMergeFilter, DeliveryWaitFilter, FollowupDay, ProcessCiCause, ProcessFlakes,
    ProcessGuardrailRule, ProcessMetricsFilter, ProcessReviewRounds, ProcessStageMetrics, Store,
    StoreError, WaitKind, WaitSample,
};

pub const PERIODS: [u8; 3] = [7, 30, 90];
pub const DEFAULT_DAYS: u8 = 30;

#[derive(Debug, Default, Deserialize)]
pub struct ProcessMetricsQuery {
    pub project: Option<String>,
    pub days: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessMetricsError {
    #[error("Days must be 7, 30, or 90.")]
    Days,
    #[error("Unknown project.")]
    Project,
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Serialize)]
pub struct ProcessMetricsReport {
    pub project: Option<String>,
    pub project_id: Option<ProjectId>,
    pub days: u8,
    pub window_start: String,
    pub snapshot_at: String,
    pub stages: Vec<ProcessStageMetrics>,
    pub review_rounds: Vec<ProcessReviewRounds>,
    /// The 95th percentile (nearest rank) of `review_rounds`' per-PR counts; `None` when no
    /// PR has a round in the period.
    pub review_rounds_p95: Option<i64>,
    pub ci_causes: Vec<ProcessCiCause>,
    pub flakes: ProcessFlakes,
    /// Fraction of observed failure episodes that passed on the same head.
    pub flake_rate: Option<f64>,
    pub stalled_tasks: Vec<ProcessStalledTask>,
    pub refused_wakes: i64,
    /// Each guardrail rule's blocks and overrides in the period, most blocks first.
    pub guardrail_rules: Vec<ProcessGuardrailRule>,
    pub delivery: DeliveryHealth,
}

/// The 95th percentile of `values` by nearest rank (the smallest value at or above 95% of
/// them); `None` for no values.
pub fn p95(values: impl IntoIterator<Item = i64>) -> Option<i64> {
    let mut v: Vec<i64> = values.into_iter().collect();
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let rank = (v.len() * 95).div_ceil(100);
    Some(v[rank.max(1) - 1])
}

/// Weeks the follow-up strip shows.
pub const FOLLOWUP_WEEKS: usize = 12;
pub const FOLLOWUP_HISTORY_MIN_MERGES: i64 = 20;

/// Delivery health: what happened after merges (see `delivery::followups`), how long work
/// waited on the owner (see `store::delivery_waits`) and how long a change took from its
/// first push to deployed.
#[derive(Debug, Serialize)]
pub struct DeliveryHealth {
    pub followups: FollowupReport,
    /// One entry per kind of wait, in `WaitKind::ALL` order.
    pub owner_waits: Vec<OwnerWaitReport>,
    /// From a task's first push to its deployment (see `store::process_metrics::flow`).
    pub push_to_deploy: PushToDeployReport,
}

/// How long one kind of wait on the owner took: the episodes answered in the selected
/// period, the one before it and each of the last `FOLLOWUP_WEEKS` weeks (dated by when
/// the owner answered).
#[derive(Debug, Serialize)]
pub struct OwnerWaitReport {
    pub kind: WaitKind,
    #[serde(skip)]
    pub label: &'static str,
    pub current: WaitStats,
    pub previous: WaitStats,
    /// Oldest first; the last one ends at the snapshot.
    pub weeks: Vec<WaitStats>,
}

/// The p50 and p90 (nearest rank) of the waits answered in `[start, end)`, in seconds.
#[derive(Debug, Serialize)]
pub struct WaitStats {
    pub start: String,
    pub end: String,
    pub samples: i64,
    pub p50_seconds: Option<i64>,
    pub p90_seconds: Option<i64>,
}

/// The value at percentile `p` (0 < p <= 1) of `sorted` by nearest rank; `None` when empty.
pub fn nearest_rank(sorted: &[i64], p: f64) -> Option<i64> {
    let n = sorted.len();
    (n > 0).then(|| sorted[((p * n as f64).ceil() as usize).clamp(1, n) - 1])
}

impl WaitStats {
    fn of(
        samples: &[WaitSample],
        kind: WaitKind,
        start: OffsetDateTime,
        end: OffsetDateTime,
    ) -> Self {
        Self::over(
            samples
                .iter()
                .filter(|s| s.kind == kind)
                .map(|s| (s.ended_at, s.seconds())),
            start,
            end,
        )
    }

    /// The stats of the `(ended_at, seconds)` samples that ended in `[start, end)`.
    fn over(
        samples: impl Iterator<Item = (OffsetDateTime, i64)>,
        start: OffsetDateTime,
        end: OffsetDateTime,
    ) -> Self {
        let mut secs: Vec<i64> = samples
            .filter(|(ended, _)| *ended >= start && *ended < end)
            .map(|(_, secs)| secs)
            .collect();
        secs.sort_unstable();
        Self {
            start: timestamp(start),
            end: timestamp(end),
            samples: secs.len() as i64,
            p50_seconds: nearest_rank(&secs, 0.5),
            p90_seconds: nearest_rank(&secs, 0.9),
        }
    }

    /// The week's first day, as the strip labels it (`Dec 7`).
    pub fn start_label(&self) -> String {
        OffsetDateTime::parse(&self.start, &Rfc3339)
            .map(|t| format!("{} {}", month_abbr(t.month()), t.day()))
            .unwrap_or_default()
    }
}

/// First push to deployed: the tasks deployed in the selected period, the one before it
/// and each of the last `FOLLOWUP_WEEKS` weeks (dated by when they were deployed).
#[derive(Debug, Serialize)]
pub struct PushToDeployReport {
    pub current: WaitStats,
    pub previous: WaitStats,
    /// Oldest first; the last one ends at the snapshot.
    pub weeks: Vec<WaitStats>,
}

async fn push_to_deploy(
    store: &dyn Store,
    project: Option<ProjectId>,
    days: u8,
    now: OffsetDateTime,
) -> Result<PushToDeployReport, StoreError> {
    let period = Duration::days(i64::from(days));
    let week = Duration::days(7);
    let since = now - period;
    let weeks_start = now - week * FOLLOWUP_WEEKS as i32;
    let samples: Vec<(OffsetDateTime, i64)> = store
        .push_to_deploy_samples(&DeliveryWaitFilter {
            project,
            since: (since - period).min(weeks_start),
            until: now,
        })
        .await?
        .iter()
        .map(|s| (s.ended_at, s.seconds()))
        .collect();
    let stats = |start, end| WaitStats::over(samples.iter().copied(), start, end);
    Ok(PushToDeployReport {
        current: stats(since, now),
        previous: stats(since - period, since),
        weeks: (0..FOLLOWUP_WEEKS as i32)
            .rev()
            .map(|i| stats(now - week * (i + 1), now - week * i))
            .collect(),
    })
}

async fn owner_waits(
    store: &dyn Store,
    project: Option<ProjectId>,
    days: u8,
    now: OffsetDateTime,
) -> Result<Vec<OwnerWaitReport>, StoreError> {
    let period = Duration::days(i64::from(days));
    let week = Duration::days(7);
    let since = now - period;
    let weeks_start = now - week * FOLLOWUP_WEEKS as i32;
    let samples = store
        .delivery_wait_samples(&DeliveryWaitFilter {
            project,
            since: (since - period).min(weeks_start),
            until: now,
        })
        .await?;
    Ok(WaitKind::ALL
        .into_iter()
        .map(|kind| OwnerWaitReport {
            kind,
            label: kind.label(),
            current: WaitStats::of(&samples, kind, since, now),
            previous: WaitStats::of(&samples, kind, since - period, since),
            weeks: (0..FOLLOWUP_WEEKS as i32)
                .rev()
                .map(|i| WaitStats::of(&samples, kind, now - week * (i + 1), now - week * i))
                .collect(),
        })
        .collect())
}

/// The follow-up rate of the selected period, the one before it and the last
/// `FOLLOWUP_WEEKS` weeks. Merges in the last seven days (from `provisional_since`) can
/// still be reverted or fixed forward, so their counts are provisional.
#[derive(Debug, Serialize)]
pub struct FollowupReport {
    pub window_days: i64,
    pub provisional_since: String,
    pub current: FollowupPeriod,
    pub previous: FollowupPeriod,
    /// The rate's change from the previous period, in percent (`None` when either period
    /// has no rate, or the previous one is zero).
    pub rate_change_percent: Option<f64>,
    /// Oldest first; the last one ends at the snapshot.
    pub weeks: Vec<FollowupPeriod>,
}

/// The follow-up counts of the merges in `[start, end)`.
#[derive(Debug, Serialize)]
pub struct FollowupPeriod {
    pub start: String,
    pub end: String,
    #[serde(flatten)]
    pub counts: FollowupCounts,
    /// Follow-ups per 1,000 merges (`None` without merges).
    pub rate_per_1000: Option<f64>,
    /// Holds merges from the last seven days.
    pub provisional: bool,
}

impl FollowupPeriod {
    /// The merges in `[now - older days, now - newer days)`.
    fn of(days: &[FollowupDay], newer: i64, older: i64, now: OffsetDateTime) -> Self {
        let (start, end) = (now - Duration::days(older), now - Duration::days(newer));
        let counts = crate::store::sum_days(days, newer, older);
        Self {
            start: timestamp(start),
            end: timestamp(end),
            rate_per_1000: counts.rate(),
            counts,
            provisional: end > now - FOLLOWUP_WINDOW,
        }
    }

    /// The rate as the page shows it: `125.0`, or `No merges`.
    pub fn rate_words(&self) -> String {
        self.rate_per_1000
            .map_or_else(|| "No merges".to_string(), |r| format!("{r:.1}"))
    }

    /// The week's first day, as the strip labels it (`Dec 7`).
    pub fn start_label(&self) -> String {
        OffsetDateTime::parse(&self.start, &Rfc3339)
            .map(|t| format!("{} {}", month_abbr(t.month()), t.day()))
            .unwrap_or_default()
    }
}

/// A day as the charts label it (`Dec 7`).
pub fn day_label(t: OffsetDateTime) -> String {
    format!("{} {}", month_abbr(t.month()), t.day())
}

fn month_abbr(m: time::Month) -> &'static str {
    use time::Month::*;
    match m {
        January => "Jan",
        February => "Feb",
        March => "Mar",
        April => "Apr",
        May => "May",
        June => "Jun",
        July => "Jul",
        August => "Aug",
        September => "Sep",
        October => "Oct",
        November => "Nov",
        December => "Dec",
    }
}

impl FollowupReport {
    /// The rate's change in words: `up 12%`, `down 5%`, `no change`, or why there is none.
    pub fn rate_change_words(&self) -> String {
        if self.previous.counts.merges < FOLLOWUP_HISTORY_MIN_MERGES
            || self.previous.counts.file_records == 0
        {
            return "not enough history".to_string();
        }
        match (
            self.rate_change_percent,
            self.current.rate_per_1000,
            self.previous.rate_per_1000,
        ) {
            (Some(p), _, _) if p.round() > 0.0 => format!("up {:.0}% (worse)", p),
            (Some(p), _, _) if p.round() < 0.0 => format!("down {:.0}% (better)", -p),
            (Some(_), _, _) => "no change".to_string(),
            (None, Some(c), Some(_)) if c > 0.0 => "up from zero (worse)".to_string(),
            (None, Some(_), Some(_)) => "no change".to_string(),
            _ => "no comparison".to_string(),
        }
    }
}

/// A count's change in words: `up 3`, `down 1`, `no change`.
pub fn count_change_words(current: i64, previous: i64) -> String {
    match current - previous {
        0 => "no change".to_string(),
        d if d > 0 => format!("up {d}"),
        d => format!("down {}", -d),
    }
}

async fn followups(
    store: &dyn Store,
    project: Option<ProjectId>,
    days: u8,
    now: OffsetDateTime,
) -> Result<FollowupReport, StoreError> {
    let period = i64::from(days);
    let weeks = FOLLOWUP_WEEKS as i64;
    let counted = store
        .delivery_followup_days(&DeliveryMergeFilter {
            project,
            since: now - Duration::days((2 * period).max(7 * weeks)),
            until: now,
        })
        .await?;
    let current = FollowupPeriod::of(&counted, 0, period, now);
    let previous = FollowupPeriod::of(&counted, period, 2 * period, now);
    let rate_change_percent = match (current.rate_per_1000, previous.rate_per_1000) {
        _ if previous.counts.merges < FOLLOWUP_HISTORY_MIN_MERGES
            || previous.counts.file_records == 0 =>
        {
            None
        }
        (Some(c), Some(p)) if p > 0.0 => Some((c - p) / p * 100.0),
        _ => None,
    };
    let weeks = (0..weeks)
        .rev()
        .map(|i| FollowupPeriod::of(&counted, 7 * i, 7 * (i + 1), now))
        .collect();
    Ok(FollowupReport {
        window_days: FOLLOWUP_WINDOW.whole_days(),
        provisional_since: timestamp(now - FOLLOWUP_WINDOW),
        current,
        previous,
        rate_change_percent,
        weeks,
    })
}

/// Days Home's delivery line covers.
pub const SUMMARY_DAYS: i64 = 30;

/// Home's delivery line: the follow-ups of the merges, the owner waits answered (every kind
/// together) and the tasks deployed in the last `SUMMARY_DAYS` days.
#[derive(Debug)]
pub struct DeliverySummary {
    pub followups: FollowupCounts,
    pub owner_wait: WaitStats,
    pub push_to_deploy: WaitStats,
}

/// `DeliverySummary` of `project` (every project for `None`), from the same reads as the
/// metrics page's Delivery health, run at once.
pub async fn summary(
    store: &dyn Store,
    project: Option<ProjectId>,
    now: OffsetDateTime,
) -> Result<DeliverySummary, StoreError> {
    let since = now - Duration::days(SUMMARY_DAYS);
    let window = DeliveryWaitFilter {
        project,
        since,
        until: now,
    };
    let merges = DeliveryMergeFilter {
        project,
        since,
        until: now,
    };
    let (counted, waits, pushes) = tokio::try_join!(
        store.delivery_followup_days(&merges),
        store.delivery_wait_samples(&window),
        store.push_to_deploy_samples(&window),
    )?;
    Ok(DeliverySummary {
        followups: crate::store::sum_days(&counted, 0, SUMMARY_DAYS),
        owner_wait: WaitStats::over(waits.iter().map(|s| (s.ended_at, s.seconds())), since, now),
        push_to_deploy: WaitStats::over(
            pushes.iter().map(|s| (s.ended_at, s.seconds())),
            since,
            now,
        ),
    })
}

impl DeliverySummary {
    /// The line in words (`follow-ups 12.5 per 1,000 merges (1 of 80) · owner wait p50 3h 0m
    /// (14 answered) · first push to deployed p50 8h 0m (9 deployed)`); `None` when the period
    /// has no merge, no answered wait and no deployment.
    pub fn words(&self) -> Option<String> {
        let f = &self.followups;
        if f.merges == 0 && self.owner_wait.samples == 0 && self.push_to_deploy.samples == 0 {
            return None;
        }
        let followups = match f.rate() {
            Some(r) => format!(
                "follow-ups {r:.1} per 1,000 merges ({} of {})",
                f.followed_up, f.merges
            ),
            None => "no merges".to_string(),
        };
        let owner = match self.owner_wait.p50_seconds {
            Some(s) => format!(
                "owner wait p50 {} ({} answered)",
                duration_words(s),
                self.owner_wait.samples
            ),
            None => "no owner wait answered".to_string(),
        };
        let deploy = match self.push_to_deploy.p50_seconds {
            Some(s) => format!(
                "first push to deployed p50 {} ({} deployed)",
                duration_words(s),
                self.push_to_deploy.samples
            ),
            None => "nothing deployed".to_string(),
        };
        Some(format!("{followups} · {owner} · {deploy}"))
    }
}

/// A duration in words, its two largest units: `2d 3h`, `3h 5m`, `4m 10s`, `9s`.
pub fn duration_words(seconds: i64) -> String {
    match seconds {
        86_400.. => format!("{}d {}h", seconds / 86_400, seconds / 3_600 % 24),
        3_600.. => format!("{}h {}m", seconds / 3_600, seconds / 60 % 60),
        60.. => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{seconds}s"),
    }
}

#[derive(Debug, Serialize)]
pub struct ProcessStalledTask {
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub title: String,
    pub last_activity_at: String,
    pub idle_seconds: i64,
    pub threshold_minutes: i64,
}

fn timestamp(at: OffsetDateTime) -> String {
    at.to_offset(UtcOffset::UTC)
        .format(&Rfc3339)
        .expect("stored UTC timestamp formats as RFC 3339")
}

pub async fn report(
    store: &dyn Store,
    query: &ProcessMetricsQuery,
    now: OffsetDateTime,
) -> Result<ProcessMetricsReport, ProcessMetricsError> {
    let days = match query.days.as_deref() {
        None => DEFAULT_DAYS,
        Some(raw) => raw
            .parse::<u8>()
            .ok()
            .filter(|n| PERIODS.contains(n))
            .ok_or(ProcessMetricsError::Days)?,
    };
    let project = match query.project.as_deref() {
        None | Some("" | "all") => None,
        Some(raw) => {
            let project = match raw.parse::<ProjectId>() {
                Ok(id) => store.get_project(id).await?,
                Err(_) => store.get_project_by_key(raw).await?,
            }
            .ok_or(ProcessMetricsError::Project)?;
            Some(project)
        }
    };
    let project_id = project.as_ref().map(|p| p.id);
    let since = now - Duration::days(i64::from(days));
    let filter = ProcessMetricsFilter {
        project: project_id,
        since,
        now,
    };
    // Independent reads, run at once: the page waits for the slowest, not their sum.
    let (metrics, effective, followups, owner_waits, push_to_deploy) = tokio::try_join!(
        store.process_metrics(&filter),
        settings::all_effective(store),
        followups(store, project_id, days, now),
        owner_waits(store, project_id, days, now),
        push_to_deploy(store, project_id, days, now),
    )?;
    let stalled_tasks = metrics
        .claim_activity
        .into_iter()
        .filter_map(|task| {
            let threshold_minutes = effective.get(Some(task.project_id)).stall_minutes();
            let idle = now - task.last_activity_at;
            (idle >= Duration::minutes(threshold_minutes)).then(|| ProcessStalledTask {
                task_id: task.task_id,
                project_id: task.project_id,
                title: task.title,
                last_activity_at: timestamp(task.last_activity_at),
                idle_seconds: idle.whole_seconds(),
                threshold_minutes,
            })
        })
        .collect();
    let flake_rate = (metrics.flakes.failure_episodes > 0)
        .then_some(metrics.flakes.recovered as f64 / metrics.flakes.failure_episodes as f64);

    Ok(ProcessMetricsReport {
        project: project.map(|p| p.key),
        project_id,
        days,
        window_start: timestamp(since),
        snapshot_at: timestamp(now),
        stages: metrics.stages,
        review_rounds_p95: p95(metrics.review_rounds.iter().map(|r| r.rounds)),
        review_rounds: metrics.review_rounds,
        ci_causes: metrics.ci_causes,
        flakes: metrics.flakes,
        flake_rate,
        stalled_tasks,
        refused_wakes: metrics.refused_wakes,
        guardrail_rules: metrics.guardrail_rules,
        delivery: DeliveryHealth {
            followups,
            owner_waits,
            push_to_deploy,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::{DeliverySummary, FollowupCounts, WaitStats, duration_words, nearest_rank, p95};
    use time::macros::datetime;

    fn stats(secs: &[i64]) -> WaitStats {
        let at = datetime!(2026-12-01 0:00 UTC);
        WaitStats::over(
            secs.iter().map(|s| (at, *s)),
            at,
            at + time::Duration::days(1),
        )
    }

    #[test]
    fn summary_words() {
        let mut s = DeliverySummary {
            followups: FollowupCounts::default(),
            owner_wait: stats(&[]),
            push_to_deploy: stats(&[]),
        };
        assert_eq!(s.words(), None, "an empty period has no line");
        s.owner_wait = stats(&[60, 7_200, 10_800]);
        assert_eq!(
            s.words().unwrap(),
            "no merges · owner wait p50 2h 0m (3 answered) · nothing deployed"
        );
        s.followups = FollowupCounts {
            merges: 80,
            followed_up: 1,
            reverted: 1,
            fixed_forward: 0,
            ..FollowupCounts::default()
        };
        s.push_to_deploy = stats(&[90_000]);
        assert_eq!(
            s.words().unwrap(),
            "follow-ups 12.5 per 1,000 merges (1 of 80) · owner wait p50 2h 0m (3 answered) \
             · first push to deployed p50 1d 1h (1 deployed)"
        );
    }

    #[test]
    fn duration_words_two_largest_units() {
        assert_eq!(duration_words(9), "9s");
        assert_eq!(duration_words(250), "4m 10s");
        assert_eq!(duration_words(11_100), "3h 5m");
        assert_eq!(duration_words(183_600), "2d 3h");
    }

    #[test]
    fn nearest_rank_percentiles() {
        assert_eq!(nearest_rank(&[], 0.5), None);
        assert_eq!(nearest_rank(&[7], 0.9), Some(7));
        let ten: Vec<i64> = (1..=10).collect();
        assert_eq!(nearest_rank(&ten, 0.5), Some(5));
        assert_eq!(nearest_rank(&ten, 0.9), Some(9));
        assert_eq!(nearest_rank(&[1, 2, 3], 0.5), Some(2));
        assert_eq!(nearest_rank(&[1, 2, 3], 0.9), Some(3));
    }

    #[test]
    fn p95_is_the_nearest_rank() {
        assert_eq!(p95([]), None);
        assert_eq!(p95([3]), Some(3));
        // 20 PRs: the 19th smallest.
        let twenty: Vec<i64> = (1..=20).collect();
        assert_eq!(p95(twenty), Some(19));
        assert_eq!(p95([1, 1, 1, 5]), Some(5));
    }
}
