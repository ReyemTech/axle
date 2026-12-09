//! Shared filtering and metric definitions for the signed-in page and the JSON API.

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

use super::settings;
use crate::domain::{ProjectId, TaskId};
use crate::store::{
    ProcessCiCause, ProcessFlakes, ProcessMetricsFilter, ProcessReviewRounds, ProcessStageMetrics,
    Store, StoreError,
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
    })
}
