//! The velocity reads and the merge-queue writer on SQLite (see `store::velocity`).

use sqlx::Row;

use crate::store::{
    DeliveryMergeFilter, FeatureFlow, FlowSample, MergeQueueEvent, MergeQueueEventKind,
    MergeQueueEventWrite, ReleaseCadence, ReleasedVersion, StoreError, StoreResult, TaskSpan,
    VelocityMerge,
};

use super::SqliteStore;
use super::common::{opt_uuid, ts, uuid_of};
use super::task_spans::span_from;

/// The features of the window and their trees. Binds: scope, since, until, project.
const TREES: &str = "WITH RECURSIVE roots AS (
        SELECT id FROM tasks
         WHERE scope_id = ?1 AND status = 'done' AND done_at >= ?2 AND done_at < ?3
           AND parent_id IS NULL AND (?4 IS NULL OR project_id = ?4)
    ), tree(root, id, status) AS (
        SELECT id, id, 'done' FROM roots
        UNION ALL
        SELECT tree.root, t.id, t.status FROM tree
          JOIN tasks t ON +t.scope_id = ?1 AND t.parent_id = tree.id
    ), features AS (
        SELECT DISTINCT x.root FROM tree x
          JOIN task_prs p ON +p.scope_id = ?1 AND p.task_id = x.id
    )";
// `+scope_id`: seek the parent and task indexes. Without statistics SQLite seeks the scope
// prefix instead and reads every task (every PR) of the scope for each row of the tree.

fn opt_ts(row: &sqlx::sqlite::SqliteRow, col: &str) -> StoreResult<Option<time::OffsetDateTime>> {
    row.try_get::<Option<String>, _>(col)?
        .as_deref()
        .map(ts::dec)
        .transpose()
}

impl SqliteStore {
    pub(super) async fn velocity_merges(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<VelocityMerge>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT m.project_id, m.repo, m.number, m.title, m.merged_at, m.opened_at,
                    m.additions, m.deletions
               FROM delivery_merges m
              WHERE m.scope_id = ?1 AND m.is_release = 0
                AND m.merged_at >= ?2 AND m.merged_at < ?3
                AND (?4 IS NULL OR EXISTS (
                     SELECT 1 FROM projects p
                      WHERE p.scope_id = ?1 AND (p.id = ?4 OR p.merged_into = ?4)
                        AND p.id = COALESCE(
                            (SELECT t.project_id FROM task_prs t
                              WHERE t.scope_id = ?1 AND t.repo = m.repo AND t.number = m.number
                              LIMIT 1),
                            m.project_id)))
              ORDER BY m.merged_at, m.repo, m.number",
        )
        .bind(in_scope)
        .bind(ts::enc(filter.since))
        .bind(ts::enc(filter.until))
        .bind(filter.project.map(|p| p.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(VelocityMerge {
                    project_id: opt_uuid(r, "project_id")?,
                    repo: r.try_get("repo")?,
                    number: r.try_get("number")?,
                    title: r.try_get("title")?,
                    merged_at: ts::dec(r.try_get("merged_at")?)?,
                    opened_at: opt_ts(r, "opened_at")?,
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
        let in_scope = self.db.scope();
        let mut tx = self.db.snapshot().await?;
        let bind = |q: &'static str| {
            sqlx::query(q)
                .bind(in_scope)
                .bind(ts::enc(filter.since))
                .bind(ts::enc(filter.until))
                .bind(filter.project.map(|p| p.to_string()))
        };
        static FEATURES: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            format!(
                "{TREES}
                 , agg AS (
                     SELECT x.root, MIN(f.claimed_at) AS started_at,
                            COUNT(*) FILTER (WHERE x.id <> x.root AND x.status <> 'cancelled')
                                AS steps
                       FROM features r JOIN tree x ON x.root = r.root
                       LEFT JOIN task_flow f ON f.scope_id = ?1 AND f.task_id = x.id
                      GROUP BY x.root)
                 SELECT t.id, t.project_id, t.title, t.done_at, a.started_at, a.steps
                   FROM agg a JOIN tasks t ON t.scope_id = ?1 AND t.id = a.root
                  ORDER BY t.done_at, t.id"
            )
        });
        static SPANS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            format!(
                "{TREES}
                 SELECT x.root, s.id, s.task_id, s.lane, s.kind, s.started_at, s.ended_at,
                        s.ref, s.label
                   FROM features r JOIN tree x ON x.root = r.root
                   JOIN task_spans s ON s.scope_id = ?1 AND s.task_id = x.id
                  ORDER BY s.started_at, s.id"
            )
        });
        let features = bind(FEATURES.as_str()).fetch_all(&mut *tx).await?;
        let spans = bind(SPANS.as_str()).fetch_all(&mut *tx).await?;
        let mut out = features
            .iter()
            .map(|r| {
                Ok(FeatureFlow {
                    task_id: uuid_of(r.try_get("id")?)?,
                    project_id: uuid_of(r.try_get("project_id")?)?,
                    title: r.try_get("title")?,
                    started_at: opt_ts(r, "started_at")?,
                    done_at: ts::dec(r.try_get("done_at")?)?,
                    steps: r.try_get("steps")?,
                    spans: Vec::new(),
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;
        let at: std::collections::HashMap<crate::domain::TaskId, usize> = out
            .iter()
            .enumerate()
            .map(|(i, f)| (f.task_id, i))
            .collect();
        for r in &spans {
            let root: crate::domain::TaskId = uuid_of(r.try_get("root")?)?;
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
        let in_scope = self.db.scope();
        // Ended in or after the window, or still open; each half seeks the lane index.
        let rows = sqlx::query(
            "SELECT s.id, s.task_id, s.lane, s.kind, s.started_at, s.ended_at, s.ref, s.label
               FROM task_spans s
               JOIN tasks t ON t.scope_id = ?1 AND t.id = s.task_id
              WHERE s.scope_id = ?1
                AND ((s.lane = 'agent' AND s.kind IN ('work', 'blocked', 'review', 'delivering'))
                     OR (s.lane = 'owner' AND s.kind = 'blocked_on_you'))
                AND (s.ended_at >= ?2 OR s.ended_at IS NULL) AND s.started_at < ?3
                AND (?4 IS NULL OR t.project_id = ?4)
              ORDER BY s.started_at, s.id",
        )
        .bind(in_scope)
        .bind(ts::enc(filter.since))
        .bind(ts::enc(filter.until))
        .bind(filter.project.map(|p| p.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(span_from).collect()
    }

    pub(super) async fn release_cadence(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<ReleaseCadence> {
        let in_scope = self.db.scope();
        let mut tx = self.db.snapshot().await?;
        let versions: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT project_id, version, released_at FROM delivery_versions
              WHERE scope_id = ?1 AND released_at >= ?2 AND released_at < ?3
                AND (?4 IS NULL OR project_id = ?4)
              ORDER BY released_at, project_id, version",
        )
        .bind(in_scope)
        .bind(ts::enc(filter.since))
        .bind(ts::enc(filter.until))
        .bind(filter.project.map(|p| p.to_string()))
        .fetch_all(&mut *tx)
        .await?;
        let lags: Vec<(String, String)> = sqlx::query_as(
            "SELECT merged_at, released_at FROM task_flow
              WHERE scope_id = ?1 AND released_at >= ?2 AND released_at < ?3
                AND merged_at IS NOT NULL AND (?4 IS NULL OR project_id = ?4)
              ORDER BY released_at, task_id",
        )
        .bind(in_scope)
        .bind(ts::enc(filter.since))
        .bind(ts::enc(filter.until))
        .bind(filter.project.map(|p| p.to_string()))
        .fetch_all(&mut *tx)
        .await?;
        Ok(ReleaseCadence {
            versions: versions
                .iter()
                .map(|(p, v, at)| {
                    Ok(ReleasedVersion {
                        project_id: uuid_of(p)?,
                        version: v.clone(),
                        released_at: ts::dec(at)?,
                    })
                })
                .collect::<StoreResult<_>>()?,
            lags: lags
                .iter()
                .map(|(m, r)| {
                    Ok(FlowSample {
                        started_at: ts::dec(m)?,
                        ended_at: ts::dec(r)?,
                    })
                })
                .collect::<StoreResult<_>>()?,
        })
    }

    pub(super) async fn merge_queue_events(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeQueueEvent>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT project_id, repo, number, kind, reason, head, at FROM merge_queue_events
              WHERE scope_id = ?1 AND at >= ?2 AND at < ?3
                AND (?4 IS NULL OR project_id = ?4)
              ORDER BY at, id",
        )
        .bind(in_scope)
        .bind(ts::enc(filter.since))
        .bind(ts::enc(filter.until))
        .bind(filter.project.map(|p| p.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                let kind: String = r.try_get("kind")?;
                Ok(MergeQueueEvent {
                    project_id: opt_uuid(r, "project_id")?,
                    repo: r.try_get("repo")?,
                    number: r.try_get("number")?,
                    kind: MergeQueueEventKind::parse(&kind)
                        .ok_or_else(|| StoreError::Corrupt(format!("merge queue kind {kind}")))?,
                    reason: r.try_get("reason")?,
                    head: r.try_get("head")?,
                    at: ts::dec(r.try_get("at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn record_merge_queue_event(
        &self,
        w: &MergeQueueEventWrite<'_>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project =
            super::delivery_merges::project_of(&mut tx, in_scope, w.repo, w.number).await?;
        let existed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM merge_queue_events
                             WHERE scope_id = ?1 AND dedupe_key = ?2)",
        )
        .bind(in_scope)
        .bind(w.dedupe_key)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO merge_queue_events
                 (scope_id, id, project_id, repo, number, kind, reason, head, at, dedupe_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (scope_id, dedupe_key) DO UPDATE SET
                 reason = COALESCE(merge_queue_events.reason, excluded.reason)",
        )
        .bind(in_scope)
        .bind(uuid::Uuid::now_v7().to_string())
        .bind(project.map(|p| p.to_string()))
        .bind(w.repo)
        .bind(w.number)
        .bind(w.kind.as_str())
        .bind(w.reason)
        .bind(w.head)
        .bind(ts::enc(w.at))
        .bind(w.dedupe_key)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(!existed)
    }
}
