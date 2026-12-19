//! Set-based read model for the process metrics report.

use serde::Serialize;
use time::OffsetDateTime;

use crate::domain::{CiState, ProjectId, TaskId};

mod episodes;
mod flow;
mod queries;
pub use flow::*;
pub(super) use queries::{in_progress_query, process_metrics_queries};

#[derive(Debug, Clone, Copy)]
pub struct ProcessMetricsFilter {
    pub project: Option<ProjectId>,
    pub since: OffsetDateTime,
    pub now: OffsetDateTime,
}

#[derive(Debug, Default)]
pub struct ProcessMetrics {
    pub stages: Vec<ProcessStageMetrics>,
    pub review_rounds: Vec<ProcessReviewRounds>,
    pub ci_causes: Vec<ProcessCiCause>,
    pub flakes: ProcessFlakes,
    pub claim_activity: Vec<ProcessClaimActivity>,
    pub refused_wakes: i64,
    pub guardrail_rules: Vec<ProcessGuardrailRule>,
}

/// One guardrail rule's failures in the period, from the `checked` task events
/// (docs/guardrails.md): the runs where it blocked, and the runs where it failed and was
/// overridden with a reason. Most blocks first.
#[derive(Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct ProcessGuardrailRule {
    pub rule: String,
    pub blocked: i64,
    pub overridden: i64,
}

#[derive(Debug, Serialize)]
pub struct ProcessStageMetrics {
    pub stage: &'static str,
    pub completed: ProcessDuration,
    pub in_progress: ProcessDuration,
}

impl ProcessStageMetrics {
    pub fn label(&self) -> &'static str {
        STAGES
            .iter()
            .find_map(|(stage, label)| (*stage == self.stage).then_some(*label))
            .unwrap_or(self.stage)
    }
}

#[derive(Debug, Serialize)]
pub struct ProcessDuration {
    pub samples: i64,
    pub mean_seconds: Option<i64>,
}

#[derive(Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct ProcessReviewRounds {
    pub repo: String,
    pub number: i64,
    pub rounds: i64,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ProcessCiCause {
    pub name: String,
    pub observations: i64,
}

#[derive(Debug, Default, Serialize, sqlx::FromRow)]
pub struct ProcessFlakes {
    pub failure_episodes: i64,
    pub recovered: i64,
}

#[derive(Debug)]
pub struct ProcessClaimActivity {
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub title: String,
    pub last_activity_at: OffsetDateTime,
}

/// SQLite and Postgres return this same aggregate representation.
#[derive(sqlx::FromRow)]
pub(super) struct StageAggregate {
    stage: String,
    completed_samples: i64,
    completed_microseconds: Option<i64>,
    in_progress_samples: i64,
    in_progress_microseconds: Option<i64>,
}

impl StageAggregate {
    /// One stage's row from its completed count and sum (the rollup plus the raw edges) and
    /// its in-progress count and sum (the open tasks). A sum over no sample is `None`, as
    /// SQL's `SUM` over no row.
    pub(super) fn from_parts(
        stage: &str,
        completed: (i64, i64),
        in_progress: (i64, i64),
    ) -> StageAggregate {
        let sum = |(n, micros): (i64, i64)| (n > 0).then_some(micros);
        StageAggregate {
            stage: stage.to_string(),
            completed_samples: completed.0,
            completed_microseconds: sum(completed),
            in_progress_samples: in_progress.0,
            in_progress_microseconds: sum(in_progress),
        }
    }
}

/// Every stage's row from the per-stage `(stage, samples, micros)` sums of the completed
/// parts (summed here) and of the in-progress samples.
pub(super) fn stage_aggregates(
    completed: &[(String, i64, i64)],
    in_progress: &[(String, i64, i64)],
) -> Vec<StageAggregate> {
    let total = |rows: &[(String, i64, i64)], stage: &str| {
        rows.iter()
            .filter(|(s, _, _)| s == stage)
            .fold((0, 0), |(n, m), (_, rn, rm)| (n + rn, m + rm))
    };
    STAGES
        .iter()
        .map(|(stage, _)| {
            StageAggregate::from_parts(stage, total(completed, stage), total(in_progress, stage))
        })
        .collect()
}

pub(super) const STAGES: [(&str, &str); 6] = [
    ("cycle_time", "Created to done"),
    ("open_to_claimed", "Open to claimed"),
    ("claimed_to_in_pr", "Claimed to In PR"),
    ("in_pr_to_merged", "In PR to Merged"),
    ("merged_to_released", "Merged to Released"),
    ("push_to_deployed", "First push to deployed"),
];

pub(super) fn stages(rows: Vec<StageAggregate>) -> Vec<ProcessStageMetrics> {
    let duration = |samples, micros: Option<i64>| ProcessDuration {
        samples,
        mean_seconds: micros.map(|total| total / samples / 1_000_000),
    };
    STAGES
        .into_iter()
        .map(|(stage, _)| {
            let row = rows.iter().find(|row| row.stage == stage);
            let completed = duration(
                row.map_or(0, |row| row.completed_samples),
                row.and_then(|row| row.completed_microseconds),
            );
            let in_progress = duration(
                row.map_or(0, |row| row.in_progress_samples),
                row.and_then(|row| row.in_progress_microseconds),
            );
            ProcessStageMetrics {
                stage,
                completed,
                in_progress,
            }
        })
        .collect()
}

pub(super) fn failing_names(state: CiState, failing: &[String]) -> Vec<&str> {
    if state != CiState::Failing {
        return Vec::new();
    }
    let mut names: Vec<_> = failing.iter().map(String::as_str).collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// The statements behind `process_metrics`, one per read; each backend has its own
/// (`sqlite::PROCESS_METRICS_QUERIES`, `postgres::PROCESS_METRICS_QUERIES`). Public only so
/// the stats benches (`tests/bench_stats.rs`) can time each read on its own.
#[doc(hidden)]
pub struct ProcessMetricsQueries {
    pub stages: &'static str,
    pub review_rounds: &'static str,
    pub ci_causes: &'static str,
    pub flakes: &'static str,
    pub claim_activity: &'static str,
    pub refused_wakes: &'static str,
}
