//! Shared filtering and metric definitions for the signed-in page and the JSON API.

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

use super::settings;
use crate::delivery::followups::{FOLLOWUP_WINDOW, FollowupCounts, MergeOutcome, count};
use crate::domain::{ProjectId, TaskId};
use crate::store::{
    DeliveryMergeFilter, ProcessCiCause, ProcessFlakes, ProcessMetricsFilter, ProcessReviewRounds,
    ProcessStageMetrics, Store, StoreError,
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
    pub ci_causes: Vec<ProcessCiCause>,
    pub flakes: ProcessFlakes,
    /// Fraction of observed failure episodes that passed on the same head.
    pub flake_rate: Option<f64>,
    pub stalled_tasks: Vec<ProcessStalledTask>,
    pub refused_wakes: i64,
    pub delivery: DeliveryHealth,
}

/// Weeks the follow-up strip shows.
pub const FOLLOWUP_WEEKS: usize = 12;

/// Delivery health: what happened after merges (see `delivery::followups`).
#[derive(Debug, Serialize)]
pub struct DeliveryHealth {
    pub followups: FollowupReport,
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
    fn of(
        outcomes: &[MergeOutcome],
        start: OffsetDateTime,
        end: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Self {
        let counts = count(outcomes, start, end);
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
    let period = Duration::days(i64::from(days));
    let week = Duration::days(7);
    let since = now - period;
    let weeks_start = now - week * FOLLOWUP_WEEKS as i32;
    let outcomes = store
        .delivery_merge_outcomes(&DeliveryMergeFilter {
            project,
            since: (since - period).min(weeks_start),
            until: now,
        })
        .await?;
    let current = FollowupPeriod::of(&outcomes, since, now, now);
    let previous = FollowupPeriod::of(&outcomes, since - period, since, now);
    let rate_change_percent = match (current.rate_per_1000, previous.rate_per_1000) {
        (Some(c), Some(p)) if p > 0.0 => Some((c - p) / p * 100.0),
        _ => None,
    };
    let weeks = (0..FOLLOWUP_WEEKS as i32)
        .rev()
        .map(|i| FollowupPeriod::of(&outcomes, now - week * (i + 1), now - week * i, now))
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
    let metrics = store
        .process_metrics(&ProcessMetricsFilter {
            project: project_id,
            since,
            now,
        })
        .await?;
    let effective = settings::all_effective(store).await?;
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
    let followups = followups(store, project_id, days, now).await?;
    let flake_rate = (metrics.flakes.failure_episodes > 0)
        .then(|| metrics.flakes.recovered as f64 / metrics.flakes.failure_episodes as f64);

    Ok(ProcessMetricsReport {
        project: project.map(|p| p.key),
        project_id,
        days,
        window_start: timestamp(since),
        snapshot_at: timestamp(now),
        stages: metrics.stages,
        review_rounds: metrics.review_rounds,
        ci_causes: metrics.ci_causes,
        flakes: metrics.flakes,
        flake_rate,
        stalled_tasks,
        refused_wakes: metrics.refused_wakes,
        delivery: DeliveryHealth { followups },
    })
}
