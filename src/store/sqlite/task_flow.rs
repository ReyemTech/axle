//! The task-flow rollup on SQLite (see `store::process_metrics::flow`): the `task_flow` fact
//! rows, their deltas to `task_flow_rollup`, the rebuild and the stage reads. A write
//! transaction is the database's single writer, so no lock of its own.

use std::collections::BTreeSet;

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::{Duration, OffsetDateTime};

use crate::domain::TaskId;
use crate::store::rollup::{RollupDomain, RollupRebuilt, split_range};
use crate::store::{
    DeliveryWaitFilter, FLOW_PARTIAL_LIMIT, FlowDelta, FlowSample, ProcessMetricsFilter,
    StoreResult, TaskFlowFacts, flow_buckets, flow_change,
};

use super::common::{ts, uuid_of};
use super::rollup::bucket_start;

/// Every task's marks as the raw stage query reads them (binds: scope; the per-task form
/// also the task). `$ev`, `$st` and `$t` narrow the events, stages and PR links, and tasks.
/// The first push is the earliest of the PRs' `createdAt` (`opened_at`) and `linked_at`;
/// the deployed mark is the `deployed` stage, or the `released` stage when the project's
/// enabled stages end at `released`.
macro_rules! facts_sql {
    ($ev:literal, $st:literal, $t:literal) => {
        concat!(
            "SELECT t.id, t.project_id, t.created_at, c.claimed_at, s.in_pr_at, s.merged_at,
                    s.released_at, t.done_at, u.first_push_at,
                    COALESCE(s.deployed_at,
                             CASE WHEN d.stages LIKE '%\"released\"%'
                                   AND d.stages NOT LIKE '%\"deployed\"%'
                                  THEN s.released_at END) AS deployed_at
               FROM tasks t
               LEFT JOIN (SELECT task_id, MIN(created_at) AS claimed_at FROM task_events
                           WHERE scope_id = ?1 AND kind = 'claimed' ",
            $ev,
            " GROUP BY task_id) c ON c.task_id = t.id
               LEFT JOIN (SELECT task_id,
                                 MAX(CASE WHEN stage = 'in_pr' THEN reached_at END) AS in_pr_at,
                                 MAX(CASE WHEN stage = 'merged' THEN reached_at END) AS merged_at,
                                 MAX(CASE WHEN stage = 'released' THEN reached_at END)
                                     AS released_at,
                                 MAX(CASE WHEN stage = 'deployed' THEN reached_at END)
                                     AS deployed_at
                            FROM task_stages WHERE scope_id = ?1 AND NOT implied ",
            $st,
            " GROUP BY task_id) s ON s.task_id = t.id
               LEFT JOIN (SELECT task_id,
                                 MIN(CASE WHEN opened_at < linked_at THEN opened_at
                                          ELSE linked_at END) AS first_push_at
                            FROM task_prs WHERE scope_id = ?1 ",
            $st,
            " GROUP BY task_id) u ON u.task_id = t.id
               LEFT JOIN project_delivery d ON d.scope_id = ?1 AND d.project_id = t.project_id
              WHERE t.scope_id = ?1 ",
            $t
        )
    };
}

const FACTS_ONE: &str = facts_sql!("AND task_id = ?2", "AND task_id = ?2", "AND t.id = ?2");

/// The full rebuild's (and the migration's) fact rows.
const FACTS_ALL: &str = concat!(
    "INSERT INTO task_flow (scope_id, task_id, project_id, created_at, claimed_at, in_pr_at,
                            merged_at, released_at, done_at, first_push_at, deployed_at)
     SELECT ?1, f.* FROM (",
    facts_sql!("", "", ""),
    ") f"
);

/// The duration in microseconds between two stored timestamps (`…SS.ffffffZ`), exactly.
macro_rules! micros {
    ($start:literal, $end:literal) => {
        concat!(
            "((unixepoch(substr(",
            $end,
            ", 1, 19)) - unixepoch(substr(",
            $start,
            ", 1, 19))) * 1000000 + CAST(substr(",
            $end,
            ", 21, 6) AS INTEGER) - CAST(substr(",
            $start,
            ", 21, 6) AS INTEGER))"
        )
    };
}

/// One stage's completed spans in `task_flow` whose end is in `[?2, ?3)`, plus `$p` (a
/// project condition or nothing): `stage, project_id, end_at, micros`.
macro_rules! span_sql {
    ($stage:literal, $start:literal, $end:literal, $p:literal) => {
        concat!(
            "SELECT '",
            $stage,
            "' AS stage, project_id, ",
            $end,
            " AS end_at, ",
            micros!($start, $end),
            " AS micros FROM task_flow WHERE scope_id = ?1 AND ",
            $end,
            " >= ?2 AND ",
            $end,
            " < ?3 AND ",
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

/// The cells of the spans ending in `[?2, ?3)` (with `$p`, of one project), from `task_flow`.
macro_rules! rebuild_cells_sql {
    ($p:literal) => {
        concat!(
            "INSERT INTO task_flow_rollup (scope_id, cell_key, bucket, project_id, stage,
                                           completed_n, completed_micros)
             SELECT ?1, x.bucket || '|' || x.project_id || '|' || x.stage, x.bucket,
                    x.project_id, x.stage, COUNT(*), SUM(x.micros)
               FROM (SELECT stage, project_id, substr(end_at, 1, 13) AS bucket, micros
                       FROM (",
            spans_sql!($p),
            ")) x
              GROUP BY x.bucket, x.project_id, x.stage"
        )
    };
}

const REBUILD_CELLS: &str = rebuild_cells_sql!("");
const REBUILD_PROJECT_CELLS: &str = rebuild_cells_sql!("AND project_id = ?4");

/// The completed spans ending in `[?2, ?3)` from `task_flow` (the raw edges of a read),
/// summed per stage; with `$p`, of one project.
macro_rules! edge_sql {
    ($p:literal) => {
        concat!(
            "SELECT stage, COUNT(*), CAST(SUM(micros) AS INTEGER) FROM (",
            spans_sql!($p),
            ") GROUP BY stage"
        )
    };
}

const EDGE: &str = edge_sql!("");
const EDGE_PROJECT: &str = edge_sql!("AND project_id = ?4");

/// The first and last instants any timestamp text can hold, for a whole-table rebuild.
const EVER: (&str, &str) = ("0000", "9999");

fn opt_ts(row: &SqliteRow, col: &str) -> StoreResult<Option<OffsetDateTime>> {
    row.try_get::<Option<&str>, _>(col)?
        .map(ts::dec)
        .transpose()
}

fn facts_from(row: &SqliteRow) -> StoreResult<TaskFlowFacts> {
    Ok(TaskFlowFacts {
        project: uuid_of(row.try_get("project_id")?)?,
        created: ts::dec(row.try_get("created_at")?)?,
        claimed: opt_ts(row, "claimed_at")?,
        in_pr: opt_ts(row, "in_pr_at")?,
        merged: opt_ts(row, "merged_at")?,
        released: opt_ts(row, "released_at")?,
        done: opt_ts(row, "done_at")?,
        first_push: opt_ts(row, "first_push_at")?,
        deployed: opt_ts(row, "deployed_at")?,
    })
}

/// The stored `task_flow` row of `task`.
async fn stored(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: &str,
) -> StoreResult<Option<TaskFlowFacts>> {
    sqlx::query(
        "SELECT project_id, created_at, claimed_at, in_pr_at, merged_at, released_at, done_at,
                first_push_at, deployed_at
           FROM task_flow WHERE scope_id = ?1 AND task_id = ?2",
    )
    .bind(in_scope)
    .bind(task)
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(facts_from)
    .transpose()
}

/// `task`'s marks as the raw rows hold them now.
async fn computed(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: &str,
) -> StoreResult<Option<TaskFlowFacts>> {
    sqlx::query(FACTS_ONE)
        .bind(in_scope)
        .bind(task)
        .fetch_optional(&mut *c)
        .await?
        .as_ref()
        .map(facts_from)
        .transpose()
}

/// Stores `new` as `task`'s fact row (none: deletes it).
async fn store_facts(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: &str,
    new: Option<&TaskFlowFacts>,
) -> StoreResult<()> {
    let Some(f) = new else {
        sqlx::query("DELETE FROM task_flow WHERE scope_id = ?1 AND task_id = ?2")
            .bind(in_scope)
            .bind(task)
            .execute(&mut *c)
            .await?;
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO task_flow (scope_id, task_id, project_id, created_at, claimed_at, in_pr_at,
                                merged_at, released_at, done_at, first_push_at, deployed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (scope_id, task_id) DO UPDATE SET
             project_id = excluded.project_id, created_at = excluded.created_at,
             claimed_at = excluded.claimed_at, in_pr_at = excluded.in_pr_at,
             merged_at = excluded.merged_at, released_at = excluded.released_at,
             done_at = excluded.done_at, first_push_at = excluded.first_push_at,
             deployed_at = excluded.deployed_at",
    )
    .bind(in_scope)
    .bind(task)
    .bind(f.project.to_string())
    .bind(ts::enc(f.created))
    .bind(f.claimed.map(ts::enc))
    .bind(f.in_pr.map(ts::enc))
    .bind(f.merged.map(ts::enc))
    .bind(f.released.map(ts::enc))
    .bind(f.done.map(ts::enc))
    .bind(f.first_push.map(ts::enc))
    .bind(f.deployed.map(ts::enc))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Adds `deltas` (from `flow_change`: merged and sorted) to their cells.
async fn apply_deltas(
    c: &mut SqliteConnection,
    in_scope: &str,
    deltas: &[FlowDelta],
) -> StoreResult<()> {
    for d in deltas {
        sqlx::query(
            "INSERT INTO task_flow_rollup (scope_id, cell_key, bucket, project_id, stage,
                                           completed_n, completed_micros)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (scope_id, cell_key) DO UPDATE SET
                 completed_n = task_flow_rollup.completed_n + excluded.completed_n,
                 completed_micros = task_flow_rollup.completed_micros + excluded.completed_micros",
        )
        .bind(in_scope)
        .bind(&d.key)
        .bind(&d.bucket)
        .bind(d.project.to_string())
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
pub(super) async fn refresh_task_flow(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
) -> StoreResult<()> {
    refresh_id(c, in_scope, &task.to_string()).await
}

async fn refresh_id(c: &mut SqliteConnection, in_scope: &str, id: &str) -> StoreResult<()> {
    let old = stored(c, in_scope, id).await?;
    let new = computed(c, in_scope, id).await?;
    if old == new {
        return Ok(());
    }
    store_facts(c, in_scope, id, new.as_ref()).await?;
    apply_deltas(c, in_scope, &flow_change(old.as_ref(), new.as_ref())).await
}

/// `project`'s delivery stages changed (its settings, or a project merge): refreshes its
/// tasks whose deployed mark can follow them, the ones with a `released` stage.
pub(super) async fn refresh_project_flow(
    c: &mut SqliteConnection,
    in_scope: &str,
    project: &str,
) -> StoreResult<()> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT task_id FROM task_flow
          WHERE scope_id = ?1 AND project_id = ?2 AND released_at IS NOT NULL
          ORDER BY task_id",
    )
    .bind(in_scope)
    .bind(project)
    .fetch_all(&mut *c)
    .await?;
    for id in &ids {
        refresh_id(c, in_scope, id).await?;
    }
    Ok(())
}

/// The first-push-to-deployed samples deployed in `[since, until)`, of every project or of
/// one: `(first_push_at, deployed_at)`, oldest deployment first.
pub(super) async fn push_to_deploy_samples(
    c: &mut SqliteConnection,
    in_scope: &str,
    filter: &DeliveryWaitFilter,
) -> StoreResult<Vec<FlowSample>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT first_push_at, deployed_at FROM task_flow
          WHERE scope_id = ?1 AND deployed_at >= ?2 AND deployed_at < ?3
            AND deployed_at >= first_push_at AND (?4 IS NULL OR project_id = ?4)
          ORDER BY deployed_at, task_id",
    )
    .bind(in_scope)
    .bind(ts::enc(filter.since))
    .bind(ts::enc(filter.until))
    .bind(filter.project.map(|p| p.to_string()))
    .fetch_all(&mut *c)
    .await?;
    rows.iter()
        .map(|(s, e)| {
            Ok(FlowSample {
                started_at: ts::dec(s)?,
                ended_at: ts::dec(e)?,
            })
        })
        .collect()
}

/// A project merge moved `src`'s tasks to `dst`: their facts follow, and both projects'
/// cells are recomputed from the facts.
pub(super) async fn move_task_flow_project(
    c: &mut SqliteConnection,
    in_scope: &str,
    src: &str,
    dst: &str,
) -> StoreResult<()> {
    sqlx::query("UPDATE task_flow SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2")
        .bind(in_scope)
        .bind(src)
        .bind(dst)
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "DELETE FROM task_flow_rollup WHERE scope_id = ?1 AND (project_id = ?2 OR project_id = ?3)",
    )
    .bind(in_scope)
    .bind(src)
    .bind(dst)
    .execute(&mut *c)
    .await?;
    sqlx::query(REBUILD_PROJECT_CELLS)
        .bind(in_scope)
        .bind(EVER.0)
        .bind(EVER.1)
        .bind(dst)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Recomputes the task-flow facts and cells inside the caller's write transaction: with
/// `since`, the tasks updated (or given a stage) at or after it, and every hour their old or
/// new spans end in; without, everything. Then records the cursor (the newest
/// `updated_at`) and `now` in `rollup_state`.
pub(super) async fn rebuild_task_flow(
    c: &mut SqliteConnection,
    in_scope: &str,
    since: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> StoreResult<RollupRebuilt> {
    let changed: Option<Vec<String>> = match since {
        None => None,
        Some(since) => {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM tasks WHERE scope_id = ?1 AND updated_at >= ?2
                 UNION
                 SELECT task_id FROM task_stages WHERE scope_id = ?1 AND reached_at >= ?2",
            )
            .bind(in_scope)
            .bind(ts::enc(since))
            .fetch_all(&mut *c)
            .await?;
            (ids.len() <= FLOW_PARTIAL_LIMIT).then_some(ids)
        }
    };
    let mut out = RollupRebuilt::default();
    match changed {
        None => {
            sqlx::query("DELETE FROM task_flow WHERE scope_id = ?1")
                .bind(in_scope)
                .execute(&mut *c)
                .await?;
            sqlx::query(FACTS_ALL)
                .bind(in_scope)
                .execute(&mut *c)
                .await?;
            sqlx::query("DELETE FROM task_flow_rollup WHERE scope_id = ?1")
                .bind(in_scope)
                .execute(&mut *c)
                .await?;
            out.rows = sqlx::query(REBUILD_CELLS)
                .bind(in_scope)
                .bind(EVER.0)
                .bind(EVER.1)
                .execute(&mut *c)
                .await?
                .rows_affected();
        }
        Some(ids) => {
            let mut buckets = BTreeSet::new();
            for id in &ids {
                let old = stored(c, in_scope, id).await?;
                let new = computed(c, in_scope, id).await?;
                buckets.extend(flow_buckets(old.as_ref(), new.as_ref()));
                if old != new {
                    store_facts(c, in_scope, id, new.as_ref()).await?;
                }
            }
            for b in &buckets {
                let start = bucket_start(b)?;
                sqlx::query("DELETE FROM task_flow_rollup WHERE scope_id = ?1 AND bucket = ?2")
                    .bind(in_scope)
                    .bind(b)
                    .execute(&mut *c)
                    .await?;
                out.rows += sqlx::query(REBUILD_CELLS)
                    .bind(in_scope)
                    .bind(ts::enc(start))
                    .bind(ts::enc(start + Duration::hours(1)))
                    .execute(&mut *c)
                    .await?
                    .rows_affected();
            }
            out.buckets = Some(buckets.len() as u64);
        }
    }
    let cursor: Option<String> =
        sqlx::query_scalar("SELECT MAX(updated_at) FROM tasks WHERE scope_id = ?1")
            .bind(in_scope)
            .fetch_one(&mut *c)
            .await?;
    sqlx::query(
        "INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (scope_id, domain) DO UPDATE SET
             version = excluded.version, cursor = excluded.cursor,
             rebuilt_at = excluded.rebuilt_at",
    )
    .bind(in_scope)
    .bind(RollupDomain::TaskFlow.as_str())
    .bind(RollupDomain::TaskFlow.version())
    .bind(cursor)
    .bind(ts::enc(now))
    .execute(&mut *c)
    .await?;
    Ok(out)
}

/// The completed stage samples of `filter`, per stage `(stage, samples, micros)`: the whole
/// hours from `task_flow_rollup`, the partial hours at the edges from `task_flow`. A sample
/// counts when its end is in `[since, now]`, as in the raw query.
pub(super) async fn completed_stages(
    c: &mut SqliteConnection,
    in_scope: &str,
    filter: &ProcessMetricsFilter,
) -> StoreResult<Vec<(String, i64, i64)>> {
    // `[since, now]`: the end is inclusive, a microsecond on.
    let split = split_range(
        Some(filter.since),
        Some(filter.now + Duration::microseconds(1)),
    );
    let project = filter.project.map(|p| p.to_string());
    let mut out = Vec::new();
    if let Some((Some(lo), Some(hi))) = split.buckets {
        let rows: Vec<(String, i64, i64)> = match &project {
            None => {
                sqlx::query_as(
                    "SELECT stage, CAST(SUM(completed_n) AS INTEGER),
                            CAST(SUM(completed_micros) AS INTEGER)
                       FROM task_flow_rollup
                      WHERE scope_id = ?1 AND bucket >= ?2 AND bucket < ?3
                      GROUP BY stage",
                )
                .bind(in_scope)
                .bind(lo)
                .bind(hi)
                .fetch_all(&mut *c)
                .await?
            }
            Some(p) => {
                sqlx::query_as(
                    "SELECT stage, CAST(SUM(completed_n) AS INTEGER),
                            CAST(SUM(completed_micros) AS INTEGER)
                       FROM task_flow_rollup
                      WHERE scope_id = ?1 AND bucket >= ?2 AND bucket < ?3 AND project_id = ?4
                      GROUP BY stage",
                )
                .bind(in_scope)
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
        .bind(in_scope)
        .bind(ts::enc(from))
        .bind(ts::enc(to));
        let q = match &project {
            Some(p) => q.bind(p.clone()),
            None => q,
        };
        out.extend(q.fetch_all(&mut *c).await?);
    }
    Ok(out)
}
