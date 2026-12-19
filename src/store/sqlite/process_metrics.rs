use sqlx::{Sqlite, Transaction};

use crate::store::process_metrics::{
    ProcessMetricsQueries, StageAggregate, failing_names, in_progress_query,
    process_metrics_queries, stage_aggregates, stages,
};
use crate::store::{
    CiWrite, DeliveryWaitFilter, FlowSample, ProcessClaimActivity, ProcessMetrics,
    ProcessMetricsFilter, ReviewWrite, StoreResult,
};

use super::SqliteStore;
use super::common::{ts, uuid_of};
use super::task_flow::completed_stages;

pub const QUERIES: ProcessMetricsQueries = process_metrics_queries!(
    "WITH params AS (
        SELECT CAST(?1 AS TEXT) AS scope_id, CAST(?2 AS TEXT) AS project,
               CAST(?3 AS TEXT) AS since, CAST(?4 AS TEXT) AS snapshot
    )",
    "(unixepoch(substr(end_at, 1, 19)) - unixepoch(substr(start_at, 1, 19))) * 1000000
     + CAST(substr(end_at, 21, 6) AS INTEGER) - CAST(substr(start_at, 21, 6) AS INTEGER)",
    "CROSS JOIN json_each(o.check_names) AS checks"
);

/// The in-progress samples, of every project or of `?2`.
const IN_PROGRESS: &str = in_progress_query!(
    "WITH params AS (
            SELECT CAST(?1 AS TEXT) AS scope_id, CAST(?2 AS TEXT) AS project,
                   CAST(?3 AS TEXT) AS since, CAST(?4 AS TEXT) AS snapshot
        )",
    "(unixepoch(substr(end_at, 1, 19)) - unixepoch(substr(start_at, 1, 19))) * 1000000
         + CAST(substr(end_at, 21, 6) AS INTEGER) - CAST(substr(start_at, 21, 6) AS INTEGER)",
    ""
);
const IN_PROGRESS_PROJECT: &str = in_progress_query!(
    "WITH params AS (
            SELECT CAST(?1 AS TEXT) AS scope_id, CAST(?2 AS TEXT) AS project,
                   CAST(?3 AS TEXT) AS since, CAST(?4 AS TEXT) AS snapshot
        )",
    "(unixepoch(substr(end_at, 1, 19)) - unixepoch(substr(start_at, 1, 19))) * 1000000
         + CAST(substr(end_at, 21, 6) AS INTEGER) - CAST(substr(start_at, 21, 6) AS INTEGER)",
    "AND t.project_id = p.project"
);

/// Each guardrail rule's blocks and overrides in the period, from the `checked` events'
/// rule results. A run recorded on several tasks counts once: by its `run_id`, or for an
/// event written before `run_id`, by its head, base, session and second.
const GUARDRAIL_RULES: &str = "WITH params AS (
        SELECT CAST(?1 AS TEXT) AS scope_id, CAST(?2 AS TEXT) AS project,
               CAST(?3 AS TEXT) AS since, CAST(?4 AS TEXT) AS snapshot
    )
    SELECT json_extract(r.value, '$.id') AS rule,
           COUNT(DISTINCT CASE WHEN json_extract(r.value, '$.status') = 'block' THEN COALESCE(json_extract(e.payload, '$.run_id'), COALESCE(json_extract(e.payload, '$.head'), '') || '|' || COALESCE(json_extract(e.payload, '$.base'), '') || '|' || COALESCE(e.actor_session_id, '') || '|' || substr(e.created_at, 1, 19)) END) AS blocked,
           COUNT(DISTINCT CASE WHEN json_extract(r.value, '$.status') = 'override' THEN COALESCE(json_extract(e.payload, '$.run_id'), COALESCE(json_extract(e.payload, '$.head'), '') || '|' || COALESCE(json_extract(e.payload, '$.base'), '') || '|' || COALESCE(e.actor_session_id, '') || '|' || substr(e.created_at, 1, 19)) END) AS overridden
      FROM params p CROSS JOIN task_events e
      JOIN tasks t ON t.scope_id = ?1 AND t.id = e.task_id
      CROSS JOIN json_each(e.payload, '$.rules') AS r
     WHERE e.scope_id = ?1 AND e.kind = 'checked'
       AND (p.project IS NULL OR t.project_id = p.project)
       AND e.created_at BETWEEN p.since AND p.snapshot
       AND json_extract(r.value, '$.status') IN ('block', 'override')
     GROUP BY 1
     ORDER BY blocked DESC, overridden DESC, rule";

macro_rules! bind_filter {
    ($query:expr, $scope:expr, $filter:expr) => {
        $query
            .bind($scope)
            .bind($filter.project.map(|p| p.to_string()))
            .bind(ts::enc($filter.since))
            .bind(ts::enc($filter.now))
    };
}

impl SqliteStore {
    /// The tasks deployed in `filter`'s window, from first push to deployed.
    pub(super) async fn push_to_deploy_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<FlowSample>> {
        super::task_flow::push_to_deploy_samples(
            &mut *self.db.read().await?,
            self.db.scope(),
            filter,
        )
        .await
    }

    /// The process metrics, the stage durations read through the task-flow rollup (see
    /// `process_metrics_from`).
    pub(super) async fn process_metrics(
        &self,
        filter: &ProcessMetricsFilter,
    ) -> StoreResult<ProcessMetrics> {
        self.process_metrics_from(filter, false).await
    }

    /// The process metrics with the stage durations from the raw rows: the reference the
    /// rollup is checked against.
    pub(super) async fn process_metrics_raw(
        &self,
        filter: &ProcessMetricsFilter,
    ) -> StoreResult<ProcessMetrics> {
        self.process_metrics_from(filter, true).await
    }

    /// `raw`: the stage durations from `tasks`, `task_events` and `task_stages` (one query
    /// over every task). Otherwise the completed samples from the rollup and its raw edges,
    /// and the in-progress ones from the open tasks.
    async fn process_metrics_from(
        &self,
        filter: &ProcessMetricsFilter,
        raw: bool,
    ) -> StoreResult<ProcessMetrics> {
        let scope = self.db.scope();
        let mut tx = self.db.snapshot().await?;
        let stages: Vec<StageAggregate> = if raw {
            bind_filter!(sqlx::query_as(QUERIES.stages), scope, filter)
                .fetch_all(&mut *tx)
                .await?
        } else {
            let completed = completed_stages(&mut tx, scope, filter).await?;
            let in_progress = if filter.project.is_some() {
                IN_PROGRESS_PROJECT
            } else {
                IN_PROGRESS
            };
            let in_progress: Vec<(String, i64, i64)> =
                bind_filter!(sqlx::query_as(in_progress), scope, filter)
                    .fetch_all(&mut *tx)
                    .await?;
            stage_aggregates(&completed, &in_progress)
        };
        let review_rounds = bind_filter!(sqlx::query_as(QUERIES.review_rounds), scope, filter)
            .fetch_all(&mut *tx)
            .await?;
        let ci_causes = bind_filter!(sqlx::query_as(QUERIES.ci_causes), scope, filter)
            .fetch_all(&mut *tx)
            .await?;
        // The raw reference and a one-project report read the observations; every project
        // reads the episodes.
        let flakes = if raw || filter.project.is_some() {
            bind_filter!(sqlx::query_as(QUERIES.flakes), scope, filter)
                .fetch_one(&mut *tx)
                .await?
        } else {
            super::ci_episodes::flakes(&mut tx, scope, filter).await?
        };
        let claim_activity = bind_filter!(
            sqlx::query_as::<_, (String, String, String, String)>(QUERIES.claim_activity),
            scope,
            filter
        )
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|(task, project, title, activity)| {
            Ok(ProcessClaimActivity {
                task_id: uuid_of(task)?,
                project_id: uuid_of(project)?,
                title: title.clone(),
                last_activity_at: ts::dec(activity)?,
            })
        })
        .collect::<StoreResult<_>>()?;
        let refused_wakes = bind_filter!(sqlx::query_scalar(QUERIES.refused_wakes), scope, filter)
            .fetch_one(&mut *tx)
            .await?;
        let guardrail_rules = bind_filter!(sqlx::query_as(GUARDRAIL_RULES), scope, filter)
            .fetch_all(&mut *tx)
            .await?;
        Ok(ProcessMetrics {
            stages: self::stages(stages),
            review_rounds,
            ci_causes,
            flakes,
            claim_activity,
            refused_wakes,
            guardrail_rules,
        })
    }
}

pub(super) async fn observe_ci(
    tx: &mut Transaction<'_, Sqlite>,
    in_scope: &str,
    w: &CiWrite,
) -> StoreResult<()> {
    let names = failing_names(w.state, &w.failing);
    let checks = serde_json::to_string(&names).expect("strings serialize");
    let id = uuid::Uuid::now_v7().to_string();
    let inserted = sqlx::query(
        "INSERT INTO process_observations
           (id, scope_id, task_id, repo, pr_number, head_sha, observed_at, kind, ci_state,
            item_count, check_names)
         SELECT ?2, ?1, ?3, ?4, ?5, ?6, ?7, 'ci', ?8, ?9, ?10
          WHERE NOT EXISTS (
              SELECT 1 FROM (
                 SELECT ci_state, check_names FROM process_observations
                  WHERE scope_id = ?1 AND repo = ?4 AND pr_number = ?5
                    AND head_sha = ?6 AND kind = 'ci'
                  ORDER BY observed_at DESC, id DESC LIMIT 1
              ) AS last WHERE last.ci_state = ?8 AND last.check_names = ?10
          )",
    )
    .bind(in_scope)
    .bind(&id)
    .bind(w.task.to_string())
    .bind(&w.repo)
    .bind(w.number)
    .bind(&w.head_sha)
    .bind(ts::enc(w.now))
    .bind(w.state.as_str())
    .bind(names.len() as i64)
    .bind(checks)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if inserted > 0 {
        super::ci_episodes::record(tx, in_scope, w).await?;
    }
    Ok(())
}

pub(super) async fn observe_reviews(
    tx: &mut Transaction<'_, Sqlite>,
    in_scope: &str,
    w: &ReviewWrite,
    heads: &[String],
) -> StoreResult<()> {
    let new: Vec<_> = heads
        .iter()
        .map(|head| (uuid::Uuid::now_v7().to_string(), head))
        .collect();
    sqlx::query(
        "WITH heads AS (
            SELECT json_extract(value, '$[0]') AS id, json_extract(value, '$[1]') AS head
              FROM json_each(?2)
         )
         INSERT INTO process_observations
           (id, scope_id, task_id, repo, pr_number, head_sha, observed_at, kind, item_count)
         SELECT h.id, ?1, ?3, ?4, ?5, h.head, ?6, 'review', 1
           FROM heads h
          WHERE NOT EXISTS (
                SELECT 1 FROM process_observations o
                 WHERE o.scope_id = ?1 AND o.kind = 'review' AND o.repo = ?4 AND o.pr_number = ?5
                   AND (substr(o.head_sha, 1, length(h.head)) = h.head
                        OR substr(h.head, 1, length(o.head_sha)) = o.head_sha)
          )",
    )
    .bind(in_scope)
    .bind(serde_json::to_string(&new).expect("strings serialize"))
    .bind(w.task.to_string())
    .bind(&w.repo)
    .bind(w.number)
    .bind(ts::enc(w.now))
    .execute(&mut **tx)
    .await?;
    Ok(())
}
