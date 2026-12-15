//! The task-flow rollup on PostgreSQL (see `store::process_metrics::flow`): the `task_flow`
//! fact rows, their deltas to `task_flow_rollup`, the rebuild and the stage reads.
//!
//! **Locks** (the rollup module's rule, adapted): a task writer refreshes a task's facts
//! when it records the task's event or stage, so it takes the task-flow rollup lock shared
//! there, after its row locks. That is safe: a rebuild, which holds the lock exclusively,
//! only reads the raw rows (it waits on no row lock), and the `task_flow` and
//! `task_flow_rollup` rows a writer locks are locked only after the shared lock is held. A
//! writer locks the task's fact row (`FOR UPDATE`) before reading it, so two writers of one
//! task apply their deltas one after the other, each from the other's result.

use std::collections::BTreeSet;

use sqlx::PgConnection;
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::domain::TaskId;
use crate::store::rollup::{RollupDomain, RollupRebuilt, split_range};
use crate::store::{
    DeliveryWaitFilter, FLOW_PARTIAL_LIMIT, FlowDelta, FlowSample, ProcessMetricsFilter,
    StoreResult, TaskFlowFacts, flow_buckets, flow_change,
};

use super::rollup::lock_rollup_shared;

/// Every task's marks as the raw stage query reads them. `$ev`, `$st` and `$t` narrow the
/// events, stages and PR links, and tasks (the per-task form binds the task as `$1`). The
/// first push is the earliest of the PRs' `createdAt` (`opened_at`) and `linked_at`; the
/// deployed mark is the `deployed` stage, or the `released` stage when the project's
/// enabled stages end at `released`.
macro_rules! facts_sql {
    ($ev:literal, $st:literal, $t:literal) => {
        concat!(
            "SELECT t.id, t.project_id, t.created_at, c.claimed_at, s.in_pr_at, s.merged_at,
                    s.released_at, t.done_at, u.first_push_at,
                    COALESCE(s.deployed_at,
                             CASE WHEN d.stages @> '[\"released\"]'
                                   AND NOT d.stages @> '[\"deployed\"]'
                                  THEN s.released_at END) AS deployed_at
               FROM tasks t
               LEFT JOIN (SELECT task_id, MIN(created_at) AS claimed_at FROM task_events
                           WHERE scope_id = axl_current_scope() AND kind = 'claimed' ",
            $ev,
            " GROUP BY task_id) c ON c.task_id = t.id
               LEFT JOIN (SELECT task_id,
                                 MAX(CASE WHEN stage = 'in_pr' THEN reached_at END) AS in_pr_at,
                                 MAX(CASE WHEN stage = 'merged' THEN reached_at END) AS merged_at,
                                 MAX(CASE WHEN stage = 'released' THEN reached_at END)
                                     AS released_at,
                                 MAX(CASE WHEN stage = 'deployed' THEN reached_at END)
                                     AS deployed_at
                            FROM task_stages
                           WHERE scope_id = axl_current_scope() AND NOT implied ",
            $st,
            " GROUP BY task_id) s ON s.task_id = t.id
               LEFT JOIN (SELECT task_id,
                                 MIN(CASE WHEN opened_at < linked_at THEN opened_at
                                          ELSE linked_at END) AS first_push_at
                            FROM task_prs WHERE scope_id = axl_current_scope() ",
            $st,
            " GROUP BY task_id) u ON u.task_id = t.id
               LEFT JOIN project_delivery d
                      ON d.scope_id = axl_current_scope() AND d.project_id = t.project_id
              WHERE t.scope_id = axl_current_scope() ",
            $t
        )
    };
}

const FACTS_ONE: &str = facts_sql!("AND task_id = $1", "AND task_id = $1", "AND t.id = $1");

/// The full rebuild's (and the migration's) fact rows.
const FACTS_ALL: &str = concat!(
    "INSERT INTO task_flow (task_id, project_id, created_at, claimed_at, in_pr_at, merged_at,
                            released_at, done_at, first_push_at, deployed_at) ",
    facts_sql!("", "", "")
);

/// The duration in microseconds between two timestamps, exactly.
macro_rules! micros {
    ($start:literal, $end:literal) => {
        concat!(
            "CAST(EXTRACT(EPOCH FROM (",
            $end,
            " - ",
            $start,
            ")) * 1000000 AS BIGINT)"
        )
    };
}

/// One stage's completed spans in `task_flow` whose end is in `[$1, $2)`, plus `$p` (a
/// project condition or nothing): `stage, project_id, end_at, micros`.
macro_rules! span_sql {
    ($stage:literal, $start:literal, $end:literal, $p:literal) => {
        concat!(
            "SELECT '",
            $stage,
            "'::text AS stage, project_id, ",
            $end,
            " AS end_at, ",
            micros!($start, $end),
            " AS micros FROM task_flow WHERE scope_id = axl_current_scope() AND ",
            $end,
            " >= $1 AND ",
            $end,
            " < $2 AND ",
            $end,
            " >= ",
            $start,
            " ",
            $p
        )
    };
}

macro_rules! spans_sql {
    ($p:literal) => {
        concat!(
            span_sql!("cycle_time", "created_at", "done_at", $p),
            " UNION ALL ",
            span_sql!("open_to_claimed", "created_at", "claimed_at", $p),
            " UNION ALL ",
            span_sql!("claimed_to_in_pr", "claimed_at", "in_pr_at", $p),
            " UNION ALL ",
            span_sql!("in_pr_to_merged", "in_pr_at", "merged_at", $p),
            " UNION ALL ",
            span_sql!("merged_to_released", "merged_at", "released_at", $p),
            " UNION ALL ",
            span_sql!("push_to_deployed", "first_push_at", "deployed_at", $p)
        )
    };
}

/// The cells of the spans ending in `[$1, $2)` (with `$p`, of one project), from `task_flow`.
macro_rules! rebuild_cells_sql {
    ($p:literal) => {
        concat!(
            "INSERT INTO task_flow_rollup (cell_key, bucket, project_id, stage, completed_n,
                                           completed_micros)
             SELECT x.bucket || '|' || x.project_id::text || '|' || x.stage, x.bucket,
                    x.project_id, x.stage, COUNT(*), SUM(x.micros)
               FROM (SELECT stage, project_id,
                            to_char(end_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24') AS bucket,
                            micros
                       FROM (",
            spans_sql!($p),
            ") spans) x
              GROUP BY x.bucket, x.project_id, x.stage"
        )
    };
}

const REBUILD_CELLS: &str = rebuild_cells_sql!("");
const REBUILD_PROJECT_CELLS: &str = rebuild_cells_sql!("AND project_id = $3");

/// The completed spans ending in `[$1, $2)` from `task_flow` (the raw edges of a read),
/// summed per stage; with `$p`, of one project.
macro_rules! edge_sql {
    ($p:literal) => {
        concat!(
            "SELECT stage, COUNT(*), CAST(SUM(micros) AS BIGINT) FROM (",
            spans_sql!($p),
            ") spans GROUP BY stage"
        )
    };
}

const EDGE: &str = edge_sql!("");
const EDGE_PROJECT: &str = edge_sql!("AND project_id = $3");

/// Bounds that hold every stored time, for a whole-table rebuild.
const EVER: (OffsetDateTime, OffsetDateTime) = (
    time::macros::datetime!(0001-01-01 0:00 UTC),
    time::macros::datetime!(9999-12-31 0:00 UTC),
);

fn facts_from(row: &PgRow) -> StoreResult<TaskFlowFacts> {
    Ok(TaskFlowFacts {
        project: row.try_get::<Uuid, _>("project_id")?.into(),
        created: row.try_get("created_at")?,
        claimed: row.try_get("claimed_at")?,
        in_pr: row.try_get("in_pr_at")?,
        merged: row.try_get("merged_at")?,
        released: row.try_get("released_at")?,
        done: row.try_get("done_at")?,
        first_push: row.try_get("first_push_at")?,
        deployed: row.try_get("deployed_at")?,
    })
}

/// The stored `task_flow` row of `task`, locked for the rest of the transaction.
async fn stored(c: &mut PgConnection, task: Uuid) -> StoreResult<Option<TaskFlowFacts>> {
    sqlx::query(
        "SELECT project_id, created_at, claimed_at, in_pr_at, merged_at, released_at, done_at,
                first_push_at, deployed_at
           FROM task_flow WHERE scope_id = axl_current_scope() AND task_id = $1 FOR UPDATE",
    )
    .bind(task)
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(facts_from)
    .transpose()
}

/// `task`'s marks as the raw rows hold them now.
async fn computed(c: &mut PgConnection, task: Uuid) -> StoreResult<Option<TaskFlowFacts>> {
    sqlx::query(FACTS_ONE)
        .bind(task)
        .fetch_optional(&mut *c)
        .await?
        .as_ref()
        .map(facts_from)
        .transpose()
}

/// Stores `new` as `task`'s fact row (none: deletes it).
async fn store_facts(
    c: &mut PgConnection,
    task: Uuid,
    new: Option<&TaskFlowFacts>,
) -> StoreResult<()> {
    let Some(f) = new else {
        sqlx::query("DELETE FROM task_flow WHERE scope_id = axl_current_scope() AND task_id = $1")
            .bind(task)
            .execute(&mut *c)
            .await?;
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO task_flow (task_id, project_id, created_at, claimed_at, in_pr_at,
                                merged_at, released_at, done_at, first_push_at, deployed_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (scope_id, task_id) DO UPDATE SET
             project_id = excluded.project_id, created_at = excluded.created_at,
             claimed_at = excluded.claimed_at, in_pr_at = excluded.in_pr_at,
             merged_at = excluded.merged_at, released_at = excluded.released_at,
             done_at = excluded.done_at, first_push_at = excluded.first_push_at,
             deployed_at = excluded.deployed_at",
    )
    .bind(task)
    .bind(f.project.as_uuid())
    .bind(f.created)
    .bind(f.claimed)
    .bind(f.in_pr)
    .bind(f.merged)
    .bind(f.released)
    .bind(f.done)
    .bind(f.first_push)
    .bind(f.deployed)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Adds `deltas` (from `flow_change`: merged and sorted by key) to their cells.
async fn apply_deltas(c: &mut PgConnection, deltas: &[FlowDelta]) -> StoreResult<()> {
    for d in deltas {
        sqlx::query(
            "INSERT INTO task_flow_rollup (cell_key, bucket, project_id, stage, completed_n,
                                           completed_micros)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (scope_id, cell_key) DO UPDATE SET
                 completed_n = task_flow_rollup.completed_n + excluded.completed_n,
                 completed_micros = task_flow_rollup.completed_micros + excluded.completed_micros",
        )
        .bind(&d.key)
        .bind(&d.bucket)
        .bind(d.project.as_uuid())
        .bind(d.stage)
        .bind(d.n)
        .bind(d.micros)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

/// Recomputes `task`'s facts from the raw rows inside the writer's transaction and adds
/// the change to the rollup: the old spans out, the new ones in. Runs after every task
/// event and stage write; a write that changed no mark writes nothing.
pub(super) async fn refresh_task_flow(c: &mut PgConnection, task: TaskId) -> StoreResult<()> {
    lock_rollup_shared(c, RollupDomain::TaskFlow).await?;
    refresh_id(c, task.as_uuid()).await
}

/// `refresh_task_flow` once the caller holds the rollup lock.
async fn refresh_id(c: &mut PgConnection, id: Uuid) -> StoreResult<()> {
    let old = stored(c, id).await?;
    let new = computed(c, id).await?;
    if old == new {
        return Ok(());
    }
    store_facts(c, id, new.as_ref()).await?;
    apply_deltas(c, &flow_change(old.as_ref(), new.as_ref())).await
}

/// `project`'s delivery stages changed (its settings, or a project merge): refreshes its
/// tasks whose deployed mark can follow them, the ones with a `released` stage. Called after
/// the caller's task row locks, as every task writer takes the rollup lock.
pub(super) async fn refresh_project_flow(c: &mut PgConnection, project: Uuid) -> StoreResult<()> {
    lock_rollup_shared(c, RollupDomain::TaskFlow).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT task_id FROM task_flow
          WHERE scope_id = axl_current_scope() AND project_id = $1 AND released_at IS NOT NULL
          ORDER BY task_id",
    )
    .bind(project)
    .fetch_all(&mut *c)
    .await?;
    for id in ids {
        refresh_id(c, id).await?;
    }
    Ok(())
}

/// The first-push-to-deployed samples deployed in `[since, until)`, of every project or of
/// one, oldest deployment first.
pub(super) async fn push_to_deploy_samples(
    c: &mut PgConnection,
    filter: &DeliveryWaitFilter,
) -> StoreResult<Vec<FlowSample>> {
    let rows: Vec<(OffsetDateTime, OffsetDateTime)> = sqlx::query_as(
        "SELECT first_push_at, deployed_at FROM task_flow
          WHERE scope_id = axl_current_scope() AND deployed_at >= $1 AND deployed_at < $2
            AND deployed_at >= first_push_at AND ($3::uuid IS NULL OR project_id = $3)
          ORDER BY deployed_at, task_id",
    )
    .bind(filter.since)
    .bind(filter.until)
    .bind(filter.project.map(|p| p.as_uuid()))
    .fetch_all(&mut *c)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(started_at, ended_at)| FlowSample {
            started_at,
            ended_at,
        })
        .collect())
}

/// A project merge moved `src`'s tasks to `dst`: their facts follow, and both projects'
/// cells are recomputed from the facts. The caller holds `MERGE_LOCK` exclusively (no
/// writer runs); this takes the rollup lock exclusively against a rebuild.
pub(super) async fn move_task_flow_project(
    c: &mut PgConnection,
    src: Uuid,
    dst: Uuid,
) -> StoreResult<()> {
    super::rollup::lock_rollup(c, RollupDomain::TaskFlow).await?;
    sqlx::query(
        "UPDATE task_flow SET project_id = $2
          WHERE scope_id = axl_current_scope() AND project_id = $1",
    )
    .bind(src)
    .bind(dst)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "DELETE FROM task_flow_rollup
          WHERE scope_id = axl_current_scope() AND (project_id = $1 OR project_id = $2)",
    )
    .bind(src)
    .bind(dst)
    .execute(&mut *c)
    .await?;
    sqlx::query(REBUILD_PROJECT_CELLS)
        .bind(EVER.0)
        .bind(EVER.1)
        .bind(dst)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Recomputes the task-flow facts and cells inside the caller's write transaction, which
/// holds the rollup lock exclusively: with `since`, the tasks updated (or given a stage) at
/// or after it, and every hour their old or new spans end in; without, everything. Then
/// records the cursor (the newest `updated_at`) and `now` in `rollup_state`.
pub(super) async fn rebuild_task_flow(
    c: &mut PgConnection,
    since: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> StoreResult<RollupRebuilt> {
    let changed: Option<Vec<Uuid>> = match since {
        None => None,
        Some(since) => {
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM tasks WHERE scope_id = axl_current_scope() AND updated_at >= $1
                 UNION
                 SELECT task_id FROM task_stages
                  WHERE scope_id = axl_current_scope() AND reached_at >= $1",
            )
            .bind(since)
            .fetch_all(&mut *c)
            .await?;
            (ids.len() <= FLOW_PARTIAL_LIMIT).then_some(ids)
        }
    };
    let mut out = RollupRebuilt::default();
    match changed {
        None => {
            sqlx::query("DELETE FROM task_flow WHERE scope_id = axl_current_scope()")
                .execute(&mut *c)
                .await?;
            // Grouped events and stages join every task: hash joins, whatever the
            // statistics say (see `rebuild_usage`). `SET LOCAL` ends with this transaction.
            sqlx::query("SET LOCAL enable_nestloop = off")
                .execute(&mut *c)
                .await?;
            sqlx::query(FACTS_ALL).execute(&mut *c).await?;
            sqlx::query("DELETE FROM task_flow_rollup WHERE scope_id = axl_current_scope()")
                .execute(&mut *c)
                .await?;
            out.rows = sqlx::query(REBUILD_CELLS)
                .bind(EVER.0)
                .bind(EVER.1)
                .execute(&mut *c)
                .await?
                .rows_affected();
        }
        Some(ids) => {
            let mut buckets = BTreeSet::new();
            for id in ids {
                let old = stored(c, id).await?;
                let new = computed(c, id).await?;
                buckets.extend(flow_buckets(old.as_ref(), new.as_ref()));
                if old != new {
                    store_facts(c, id, new.as_ref()).await?;
                }
            }
            for b in &buckets {
                let start = OffsetDateTime::parse(
                    &format!("{b}:00:00Z"),
                    &time::format_description::well_known::Rfc3339,
                )
                .map_err(|e| crate::store::StoreError::Corrupt(format!("{b}: {e}")))?;
                sqlx::query(
                    "DELETE FROM task_flow_rollup
                      WHERE scope_id = axl_current_scope() AND bucket = $1",
                )
                .bind(b)
                .execute(&mut *c)
                .await?;
                out.rows += sqlx::query(REBUILD_CELLS)
                    .bind(start)
                    .bind(start + Duration::hours(1))
                    .execute(&mut *c)
                    .await?
                    .rows_affected();
            }
            out.buckets = Some(buckets.len() as u64);
        }
    }
    sqlx::query(
        "INSERT INTO rollup_state (domain, version, cursor, rebuilt_at)
         VALUES ($1, $2, (SELECT MAX(updated_at) FROM tasks
                           WHERE scope_id = axl_current_scope()), $3)
         ON CONFLICT (scope_id, domain) DO UPDATE SET
             version = excluded.version, cursor = excluded.cursor,
             rebuilt_at = excluded.rebuilt_at",
    )
    .bind(RollupDomain::TaskFlow.as_str())
    .bind(RollupDomain::TaskFlow.version())
    .bind(now)
    .execute(&mut *c)
    .await?;
    Ok(out)
}

/// The completed stage samples of `filter`, per stage `(stage, samples, micros)`: the whole
/// hours from `task_flow_rollup`, the partial hours at the edges from `task_flow`. A sample
/// counts when its end is in `[since, now]`, as in the raw query.
pub(super) async fn completed_stages(
    c: &mut PgConnection,
    filter: &ProcessMetricsFilter,
) -> StoreResult<Vec<(String, i64, i64)>> {
    // `[since, now]`: the end is inclusive, a microsecond on.
    let split = split_range(
        Some(filter.since),
        Some(filter.now + Duration::microseconds(1)),
    );
    let project = filter.project.map(|p| p.as_uuid());
    let mut out = Vec::new();
    if let Some((Some(lo), Some(hi))) = split.buckets {
        let rows: Vec<(String, i64, i64)> = match project {
            None => {
                sqlx::query_as(
                    "SELECT stage, CAST(SUM(completed_n) AS BIGINT),
                            CAST(SUM(completed_micros) AS BIGINT)
                       FROM task_flow_rollup
                      WHERE scope_id = axl_current_scope() AND bucket >= $1 AND bucket < $2
                      GROUP BY stage",
                )
                .bind(lo)
                .bind(hi)
                .fetch_all(&mut *c)
                .await?
            }
            Some(p) => {
                sqlx::query_as(
                    "SELECT stage, CAST(SUM(completed_n) AS BIGINT),
                            CAST(SUM(completed_micros) AS BIGINT)
                       FROM task_flow_rollup
                      WHERE scope_id = axl_current_scope() AND bucket >= $1 AND bucket < $2
                        AND project_id = $3
                      GROUP BY stage",
                )
                .bind(lo)
                .bind(hi)
                .bind(p)
                .fetch_all(&mut *c)
                .await?
            }
        };
        out.extend(rows);
    }
    for (from, to) in split.raw {
        let q = sqlx::query_as::<_, (String, i64, i64)>(if project.is_some() {
            EDGE_PROJECT
        } else {
            EDGE
        })
        .bind(from)
        .bind(to);
        let q = match project {
            Some(p) => q.bind(p),
            None => q,
        };
        out.extend(q.fetch_all(&mut *c).await?);
    }
    Ok(out)
}
