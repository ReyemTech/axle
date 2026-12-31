//! The velocity reads and the merge-queue writer on Postgres (see `store::velocity`). Rows
//! are scoped by the column default and row-level security.

use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{ProjectId, TaskId};
use crate::store::{
    DeliveryMergeFilter, FeatureFlow, FlowSample, MergeQueueEvent, MergeQueueEventKind,
    MergeQueueEventWrite, ReleaseCadence, ReleasedVersion, StoreError, StoreResult, TaskSpan,
    VelocityMerge,
};

use super::PostgresStore;
use super::common::begin;
use super::task_spans::span_from;

/// The features of the window and their trees. Binds: since, until, project.
const TREES: &str = "WITH RECURSIVE roots AS (
        SELECT id FROM tasks
         WHERE scope_id = axl_current_scope() AND status = 'done'
           AND done_at >= $1 AND done_at < $2
           AND parent_id IS NULL AND ($3::uuid IS NULL OR project_id = $3::uuid)
    ), tree(root, id, status) AS (
        SELECT id, id, 'done'::text FROM roots
        UNION ALL
        SELECT tree.root, t.id, t.status FROM tree
          JOIN tasks t ON t.scope_id = axl_current_scope() AND t.parent_id = tree.id
    ), features AS (
        SELECT DISTINCT x.root FROM tree x
          JOIN task_prs p ON p.scope_id = axl_current_scope() AND p.task_id = x.id
    )";

/// `feature_flow`'s features. Binds: since, until, project.
pub static FEATURES: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "{TREES}
         , agg AS (
             SELECT x.root, MIN(f.claimed_at) AS started_at,
                    COUNT(*) FILTER (WHERE x.id <> x.root AND x.status <> 'cancelled') AS steps
               FROM features r JOIN tree x ON x.root = r.root
               LEFT JOIN task_flow f ON f.scope_id = axl_current_scope() AND f.task_id = x.id
              GROUP BY x.root)
         SELECT t.id, t.project_id, t.title, t.done_at, a.started_at, a.steps
           FROM agg a
           JOIN tasks t ON t.scope_id = axl_current_scope() AND t.id = a.root
          ORDER BY t.done_at, t.id"
    )
});

/// `feature_flow`'s spans of the features' trees. Binds: since, until, project.
pub static SPANS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "{TREES}
         SELECT x.root, s.id, s.task_id, s.lane, s.kind, s.started_at, s.ended_at,
                s.ref, s.label
           FROM features r JOIN tree x ON x.root = r.root
           JOIN task_spans s ON s.scope_id = axl_current_scope() AND s.task_id = x.id
          ORDER BY s.started_at, s.id"
    )
});

/// `wip_spans`' statement. Binds: since, until, project.
pub const WIP_SPANS: &str =
    "SELECT s.id, s.task_id, s.lane, s.kind, s.started_at, s.ended_at, s.ref, s.label
       FROM task_spans s
       JOIN tasks t ON t.scope_id = axl_current_scope() AND t.id = s.task_id
      WHERE s.scope_id = axl_current_scope()
        AND ((s.lane = 'agent' AND s.kind IN ('work', 'blocked', 'review', 'delivering'))
             OR (s.lane = 'owner' AND s.kind = 'blocked_on_you'))
        AND (s.ended_at >= $1 OR s.ended_at IS NULL) AND s.started_at < $2
        AND ($3::uuid IS NULL OR t.project_id = $3::uuid)
      ORDER BY s.started_at, s.id";

/// Project-filtered `velocity_merges`; preserve the stored project in the output while
/// resolving task-link attribution only for matching the requested canonical project.
pub const VELOCITY_MERGES_FOR_PROJECT: &str = "SELECT m.project_id, m.repo, m.number, m.title,
              m.merged_at, m.opened_at, m.additions, m.deletions
         FROM delivery_merges m
         LEFT JOIN task_prs t
           ON t.scope_id = axl_current_scope() AND t.repo = m.repo AND t.number = m.number
         JOIN projects project
           ON project.scope_id = axl_current_scope()
          AND project.id = COALESCE(t.project_id, m.project_id)
          AND (project.id = $3::uuid OR project.merged_into = $3::uuid)
        WHERE m.scope_id = axl_current_scope() AND NOT m.is_release
          AND m.merged_at >= $1 AND m.merged_at < $2
        ORDER BY m.merged_at, m.repo, m.number";

impl PostgresStore {
    pub(super) async fn velocity_merges(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<VelocityMerge>> {
        let statement = if filter.project.is_some() {
            VELOCITY_MERGES_FOR_PROJECT
        } else {
            "SELECT m.project_id, m.repo, m.number, m.title, m.merged_at, m.opened_at,
                    m.additions, m.deletions
               FROM delivery_merges m
              WHERE m.scope_id = axl_current_scope() AND NOT m.is_release
                AND m.merged_at >= $1 AND m.merged_at < $2
                AND ($3::uuid IS NULL OR EXISTS (
                     SELECT 1 FROM projects p
                      WHERE p.scope_id = axl_current_scope()
                        AND (p.id = $3::uuid OR p.merged_into = $3::uuid)
                        AND p.id = COALESCE(
                            (SELECT t.project_id FROM task_prs t
                              WHERE t.scope_id = axl_current_scope() AND t.repo = m.repo
                                AND t.number = m.number
                              LIMIT 1),
                            m.project_id)))
              ORDER BY m.merged_at, m.repo, m.number"
        };
        let rows = sqlx::query(statement)
            .bind(filter.since)
            .bind(filter.until)
            .bind(filter.project.map(|p| p.as_uuid()))
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        rows.iter()
            .map(|r| {
                Ok(VelocityMerge {
                    project_id: r
                        .try_get::<Option<Uuid>, _>("project_id")?
                        .map(ProjectId::from),
                    repo: r.try_get("repo")?,
                    number: r.try_get("number")?,
                    title: r.try_get("title")?,
                    merged_at: r.try_get("merged_at")?,
                    opened_at: r.try_get("opened_at")?,
                    additions: r.try_get("additions")?,
                    deletions: r.try_get("deletions")?,
                })
            })
            .collect()
    }

    pub(super) async fn feature_flow(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<FeatureFlow>> {
        let mut tx = self.db.snapshot().await?;
        let bind = |q: &'static str| {
            sqlx::query(q)
                .bind(filter.since)
                .bind(filter.until)
                .bind(filter.project.map(|p| p.as_uuid()))
        };
        let features = bind(FEATURES.as_str()).fetch_all(&mut *tx).await?;
        let spans = bind(SPANS.as_str()).fetch_all(&mut *tx).await?;
        let mut out = features
            .iter()
            .map(|r| {
                Ok(FeatureFlow {
                    task_id: TaskId::from(r.try_get::<Uuid, _>("id")?),
                    project_id: ProjectId::from(r.try_get::<Uuid, _>("project_id")?),
                    title: r.try_get("title")?,
                    started_at: r.try_get("started_at")?,
                    done_at: r.try_get("done_at")?,
                    steps: r.try_get("steps")?,
                    spans: Vec::new(),
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;
        let at: std::collections::HashMap<TaskId, usize> = out
            .iter()
            .enumerate()
            .map(|(i, f)| (f.task_id, i))
            .collect();
        for r in &spans {
            let root = TaskId::from(r.try_get::<Uuid, _>("root")?);
            if let Some(&i) = at.get(&root) {
                out[i].spans.push(span_from(r)?);
            }
        }
        Ok(out)
    }

    pub(super) async fn wip_spans(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<TaskSpan>> {
        let rows = sqlx::query(WIP_SPANS)
            .bind(filter.since)
            .bind(filter.until)
            .bind(filter.project.map(|p| p.as_uuid()))
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        rows.iter().map(span_from).collect()
    }

    pub(super) async fn release_cadence(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<ReleaseCadence> {
        let mut tx = self.db.snapshot().await?;
        let versions: Vec<(Uuid, String, OffsetDateTime)> = sqlx::query_as(
            "SELECT project_id, version, released_at FROM delivery_versions
              WHERE scope_id = axl_current_scope() AND released_at >= $1 AND released_at < $2
                AND ($3::uuid IS NULL OR project_id = $3::uuid)
              ORDER BY released_at, project_id, version",
        )
        .bind(filter.since)
        .bind(filter.until)
        .bind(filter.project.map(|p| p.as_uuid()))
        .fetch_all(&mut *tx)
        .await?;
        let lags: Vec<(OffsetDateTime, OffsetDateTime)> = sqlx::query_as(
            "SELECT merged_at, released_at FROM task_flow
              WHERE scope_id = axl_current_scope() AND released_at >= $1 AND released_at < $2
                AND merged_at IS NOT NULL AND ($3::uuid IS NULL OR project_id = $3::uuid)
              ORDER BY released_at, task_id",
        )
        .bind(filter.since)
        .bind(filter.until)
        .bind(filter.project.map(|p| p.as_uuid()))
        .fetch_all(&mut *tx)
        .await?;
        Ok(ReleaseCadence {
            versions: versions
                .into_iter()
                .map(|(p, version, released_at)| ReleasedVersion {
                    project_id: ProjectId::from(p),
                    version,
                    released_at,
                })
                .collect(),
            lags: lags
                .into_iter()
                .map(|(started_at, ended_at)| FlowSample {
                    started_at,
                    ended_at,
                })
                .collect(),
        })
    }

    pub(super) async fn merge_queue_events(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeQueueEvent>> {
        let rows = sqlx::query(
            "SELECT project_id, repo, number, kind, reason, head, at FROM merge_queue_events
              WHERE scope_id = axl_current_scope() AND at >= $1 AND at < $2
                AND ($3::uuid IS NULL OR project_id = $3::uuid)
              ORDER BY at, id",
        )
        .bind(filter.since)
        .bind(filter.until)
        .bind(filter.project.map(|p| p.as_uuid()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                let kind: String = r.try_get("kind")?;
                Ok(MergeQueueEvent {
                    project_id: r
                        .try_get::<Option<Uuid>, _>("project_id")?
                        .map(ProjectId::from),
                    repo: r.try_get("repo")?,
                    number: r.try_get("number")?,
                    kind: MergeQueueEventKind::parse(&kind)
                        .ok_or_else(|| StoreError::Corrupt(format!("merge queue kind {kind}")))?,
                    reason: r.try_get("reason")?,
                    head: r.try_get("head")?,
                    at: r.try_get("at")?,
                })
            })
            .collect()
    }

    pub(super) async fn record_merge_queue_event(
        &self,
        w: &MergeQueueEventWrite<'_>,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let project = super::delivery_merges::project_of(&mut tx, w.repo, w.number).await?;
        // `xmax = 0`: the row was inserted, not updated by the conflict.
        let inserted: bool = sqlx::query_scalar(
            "INSERT INTO merge_queue_events
                 (id, project_id, repo, number, kind, reason, head, at, dedupe_key)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (scope_id, dedupe_key) DO UPDATE SET
                 reason = COALESCE(merge_queue_events.reason, excluded.reason)
             RETURNING (xmax = 0)",
        )
        .bind(Uuid::now_v7())
        .bind(project.map(|p| p.as_uuid()))
        .bind(w.repo)
        .bind(w.number)
        .bind(w.kind.as_str())
        .bind(w.reason)
        .bind(w.head)
        .bind(w.at)
        .bind(w.dedupe_key)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(inserted)
    }
}
