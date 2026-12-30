use sqlx::{Postgres, Transaction, types::Json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::store::process_metrics::{
    ProcessMetricsQueries, StageAggregate, failing_names, in_progress_query,
    process_metrics_queries, stage_aggregates, stages,
};
use crate::store::{
    CiWrite, DeliveryWaitFilter, FlowSample, ProcessClaimActivity, ProcessMetrics,
    ProcessMetricsFilter, ReviewWrite, StoreResult,
};

use super::PostgresStore;
use super::task_flow::completed_stages;

pub const QUERIES: ProcessMetricsQueries = process_metrics_queries!(
    "WITH params AS (
        SELECT CAST($1 AS UUID) AS scope_id, CAST($2 AS UUID) AS project,
               CAST($3 AS TIMESTAMPTZ) AS since, CAST($4 AS TIMESTAMPTZ) AS snapshot
    )",
    "CAST(EXTRACT(EPOCH FROM (end_at - start_at)) * 1000000 AS BIGINT)",
    "CROSS JOIN LATERAL jsonb_array_elements_text(o.check_names) AS checks(value)"
);

/// The in-progress samples, of every project or of `$2`.
const IN_PROGRESS: &str = in_progress_query!(
    "WITH params AS (
            SELECT CAST($1 AS UUID) AS scope_id, CAST($2 AS UUID) AS project,
                   CAST($3 AS TIMESTAMPTZ) AS since, CAST($4 AS TIMESTAMPTZ) AS snapshot
        )",
    "CAST(EXTRACT(EPOCH FROM (end_at - start_at)) * 1000000 AS BIGINT)",
    ""
);
const IN_PROGRESS_PROJECT: &str = in_progress_query!(
    "WITH params AS (
            SELECT CAST($1 AS UUID) AS scope_id, CAST($2 AS UUID) AS project,
                   CAST($3 AS TIMESTAMPTZ) AS since, CAST($4 AS TIMESTAMPTZ) AS snapshot
        )",
    "CAST(EXTRACT(EPOCH FROM (end_at - start_at)) * 1000000 AS BIGINT)",
    "AND t.project_id = p.project"
);

/// Each guardrail rule's blocks and overrides in the period, from the `checked` events'
/// rule results. A run recorded on several tasks counts once: by its `run_id`, or for an
/// event written before `run_id`, by its head, base, session and second.
pub const GUARDRAIL_RULES: &str = "WITH params AS (
        SELECT CAST($1 AS UUID) AS scope_id, CAST($2 AS UUID) AS project,
               CAST($3 AS TIMESTAMPTZ) AS since, CAST($4 AS TIMESTAMPTZ) AS snapshot
    )
    SELECT r.value->>'id' AS rule,
           COUNT(DISTINCT CASE WHEN r.value->>'status' = 'block' THEN COALESCE(e.payload->>'run_id', concat_ws('|', e.payload->>'head', e.payload->>'base', e.actor_session_id::text, date_trunc('second', e.created_at)::text)) END) AS blocked,
           COUNT(DISTINCT CASE WHEN r.value->>'status' = 'override' THEN COALESCE(e.payload->>'run_id', concat_ws('|', e.payload->>'head', e.payload->>'base', e.actor_session_id::text, date_trunc('second', e.created_at)::text)) END) AS overridden
      FROM params p CROSS JOIN task_events e
      JOIN tasks t ON t.scope_id = e.scope_id AND t.id = e.task_id
      CROSS JOIN LATERAL jsonb_array_elements(e.payload->'rules') AS r(value)
     WHERE e.scope_id = p.scope_id AND e.kind = 'checked'
       AND (p.project IS NULL OR t.project_id = p.project)
       AND e.created_at BETWEEN p.since AND p.snapshot
       AND r.value->>'status' IN ('block', 'override')
     GROUP BY 1
     ORDER BY blocked DESC, overridden DESC, rule";

macro_rules! bind_filter {
    ($query:expr, $scope:expr, $filter:expr) => {
        $query
            .bind($scope.as_uuid())
            .bind($filter.project.map(|p| p.as_uuid()))
            .bind($filter.since)
            .bind($filter.now)
    };
}

impl PostgresStore {
    /// The tasks deployed in `filter`'s window, from first push to deployed.
    pub(super) async fn push_to_deploy_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<FlowSample>> {
        super::task_flow::push_to_deploy_samples(&mut *self.db.read().await?, filter).await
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
        let scope = self.db.scope_id();
        let mut tx = self.db.snapshot().await?;
        let stages: Vec<StageAggregate> = if raw {
            bind_filter!(sqlx::query_as(QUERIES.stages), scope, filter)
                .fetch_all(&mut *tx)
                .await?
        } else {
            let completed = completed_stages(&mut tx, filter).await?;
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
            super::ci_episodes::flakes(&mut tx, filter).await?
        };
        let claim_activity = bind_filter!(
            sqlx::query_as::<_, (Uuid, Uuid, String, OffsetDateTime)>(QUERIES.claim_activity),
            scope,
            filter
        )
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(
            |(task, project, title, last_activity_at)| ProcessClaimActivity {
                task_id: task.into(),
                project_id: project.into(),
                title,
                last_activity_at,
            },
        )
        .collect();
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

pub(super) async fn observe_ci(tx: &mut Transaction<'_, Postgres>, w: &CiWrite) -> StoreResult<()> {
    let names = failing_names(w.state, &w.failing);
    let id = Uuid::now_v7();
    let inserted = sqlx::query(
        "INSERT INTO process_observations
           (id, task_id, repo, pr_number, head_sha, observed_at, kind, ci_state, item_count, check_names)
         SELECT $1, $2, $3, $4, $5, $6, 'ci', $7, $8, $9
          WHERE NOT EXISTS (
              SELECT 1 FROM (
                 SELECT ci_state, check_names FROM process_observations
                  WHERE scope_id = axl_current_scope() AND repo = $3
                    AND pr_number = $4 AND head_sha = $5 AND kind = 'ci'
                  ORDER BY observed_at DESC, id DESC LIMIT 1
              ) AS last WHERE last.ci_state = $7 AND last.check_names = $9
          )",
    )
    .bind(id)
    .bind(w.task.as_uuid())
    .bind(&w.repo)
    .bind(w.number)
    .bind(&w.head_sha)
    .bind(w.now)
    .bind(w.state.as_str())
    .bind(names.len() as i64)
    .bind(Json(names))
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if inserted > 0 {
        super::ci_episodes::record(tx, w).await?;
    }
    Ok(())
}

pub(super) async fn observe_reviews(
    tx: &mut Transaction<'_, Postgres>,
    w: &ReviewWrite,
    heads: &[String],
) -> StoreResult<()> {
    let ids: Vec<_> = heads.iter().map(|_| Uuid::now_v7()).collect();
    sqlx::query(
        "INSERT INTO process_observations
           (id, task_id, repo, pr_number, head_sha, observed_at, kind, item_count)
         SELECT h.id, $2, $3, $4, h.head, $5, 'review', 1
           FROM UNNEST($1::uuid[], $6::text[]) AS h(id, head)
          WHERE NOT EXISTS (
                SELECT 1 FROM process_observations o
                 WHERE o.scope_id = axl_current_scope() AND o.kind = 'review'
                   AND o.repo = $3 AND o.pr_number = $4
                   AND (starts_with(o.head_sha, h.head) OR starts_with(h.head, o.head_sha))
          )",
    )
    .bind(ids)
    .bind(w.task.as_uuid())
    .bind(&w.repo)
    .bind(w.number)
    .bind(w.now)
    .bind(heads)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
