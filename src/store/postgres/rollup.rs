//! Rollups on PostgreSQL (see `store::rollup`): applying deltas, rebuilding and reading
//! `usage_rollup`.
//!
//! **Lock rule:** a transaction that writes a domain's raw rows takes that domain's rollup
//! lock (`rollup_lock`) shared, right after `MERGE_LOCK` and before any row lock, and holds
//! it until it commits; a rebuild takes it exclusively. A rebuild therefore never reads raw
//! rows whose deltas are not yet in the rollup, nor overwrites a delta applied after it read.
//! Writers apply their deltas in `cell_key` order, so two writers never wait on each other's
//! cells in opposite orders.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Postgres, QueryBuilder, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::store::rollup::{
    CellDelta, RollupDomain, RollupRebuilt, RollupState, UsageFacts, split_range,
};
use crate::store::{StoreResult, TaskScope, UsageCounts, UsageFilter, UsageGroup, UsageRow};

use super::PostgresStore;
use super::common::{begin, opt_id, parse_text, scope_lock, scope_lock_shared};

/// The usage rollup's advisory-lock class (per scope, `scope_lock`). Apart from every other
/// two-key class.
const USAGE_ROLLUP_LOCK: i32 = 0x6178_6c72; // "axlr"
/// The task-flow rollup's advisory-lock class.
const TASK_FLOW_ROLLUP_LOCK: i32 = 0x6178_6c74; // "axlt"
/// The CI-episode facts' advisory-lock class.
const CI_EPISODES_LOCK: i32 = 0x6178_6c65; // "axle"

fn rollup_lock(domain: RollupDomain) -> i32 {
    match domain {
        RollupDomain::Usage => USAGE_ROLLUP_LOCK,
        RollupDomain::TaskFlow => TASK_FLOW_ROLLUP_LOCK,
        RollupDomain::CiEpisodes => CI_EPISODES_LOCK,
    }
}

/// A writer's share of `domain`'s rollup lock (see the module's lock rule).
pub(super) async fn lock_rollup_shared(
    c: &mut PgConnection,
    domain: RollupDomain,
) -> StoreResult<()> {
    scope_lock_shared(c, rollup_lock(domain)).await
}

/// A rebuild's hold on `domain`'s rollup lock.
pub(super) async fn lock_rollup(c: &mut PgConnection, domain: RollupDomain) -> StoreResult<()> {
    scope_lock(c, rollup_lock(domain)).await
}

/// Adds `deltas` (merged and sorted by `rollup::merge_deltas`) to their cells, inside the
/// writer's transaction (which holds the rollup lock shared).
pub(super) async fn apply_usage_deltas(
    c: &mut PgConnection,
    deltas: &[CellDelta],
) -> StoreResult<()> {
    for d in deltas {
        let (cell, m) = (&d.cell, &d.measures);
        sqlx::query(
            "INSERT INTO usage_rollup (cell_key, bucket, session_id, model, billing, task_id,
                                       agent_id, project_id, harness, input, output,
                                       cache_write, cache_read, cost_micros, alloc_requests,
                                       lead_requests, alloc_unpriced, lead_unpriced)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                     $17, $18)
             ON CONFLICT (scope_id, cell_key) DO UPDATE SET
                 input = usage_rollup.input + excluded.input,
                 output = usage_rollup.output + excluded.output,
                 cache_write = usage_rollup.cache_write + excluded.cache_write,
                 cache_read = usage_rollup.cache_read + excluded.cache_read,
                 cost_micros = usage_rollup.cost_micros + excluded.cost_micros,
                 alloc_requests = usage_rollup.alloc_requests + excluded.alloc_requests,
                 lead_requests = usage_rollup.lead_requests + excluded.lead_requests,
                 alloc_unpriced = usage_rollup.alloc_unpriced + excluded.alloc_unpriced,
                 lead_unpriced = usage_rollup.lead_unpriced + excluded.lead_unpriced",
        )
        .bind(&d.key)
        .bind(&cell.bucket)
        .bind(cell.session.as_uuid())
        .bind(&cell.model)
        .bind(cell.billing.as_str())
        .bind(cell.task.map(|t| t.as_uuid()))
        .bind(cell.agent.as_uuid())
        .bind(cell.project.map(|p| p.as_uuid()))
        .bind(&cell.harness)
        .bind(m.input)
        .bind(m.output)
        .bind(m.cache_write)
        .bind(m.cache_read)
        .bind(m.cost_micros)
        .bind(m.alloc_requests)
        .bind(m.lead_requests)
        .bind(m.alloc_unpriced)
        .bind(m.lead_unpriced)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

/// The stored record `id` as the rollup sees it, locked for the rest of the transaction
/// (`None` when it does not exist).
pub(super) async fn usage_facts(c: &mut PgConnection, id: Uuid) -> StoreResult<Option<UsageFacts>> {
    let Some(row) = sqlx::query(
        "SELECT session_id, model, billing, agent_id, project_id, harness, input_tokens,
                output_tokens, cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
                reasoning_tokens, cost_micros, occurred_at
           FROM usage_records WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    else {
        return Ok(None);
    };
    let allocations =
        sqlx::query("SELECT task_id, parts FROM usage_allocations WHERE usage_id = $1")
            .bind(id)
            .fetch_all(&mut *c)
            .await?
            .iter()
            .map(|a| Ok((opt_id(a, "task_id")?, a.try_get("parts")?)))
            .collect::<StoreResult<Vec<_>>>()?;
    Ok(Some(facts_from(&row, allocations)?))
}

fn facts_from(
    row: &PgRow,
    allocations: Vec<(Option<crate::domain::TaskId>, i64)>,
) -> StoreResult<UsageFacts> {
    Ok(UsageFacts {
        occurred_at: row.try_get("occurred_at")?,
        session: row.try_get::<Uuid, _>("session_id")?.into(),
        model: row.try_get("model")?,
        billing: parse_text(row.try_get("billing")?)?,
        agent: row.try_get::<Uuid, _>("agent_id")?.into(),
        project: opt_id(row, "project_id")?,
        harness: row.try_get("harness")?,
        counts: UsageCounts {
            input: row.try_get("input_tokens")?,
            output: row.try_get("output_tokens")?,
            cache_write_5m: row.try_get("cache_write_5m_tokens")?,
            cache_write_1h: row.try_get("cache_write_1h_tokens")?,
            cache_read: row.try_get("cache_read_tokens")?,
            reasoning: row.try_get("reasoning_tokens")?,
        },
        cost_micros: row.try_get("cost_micros")?,
        allocations,
    })
}

/// Every cell of the raw rows with `occurred_at` in `[$1, $2)`, computed as the
/// migration's backfill computes it.
const REBUILD_RANGE: &str =
    "INSERT INTO usage_rollup (cell_key, bucket, session_id, model, billing, task_id, agent_id,
                          project_id, harness, input, output, cache_write, cache_read,
                          cost_micros, alloc_requests, lead_requests, alloc_unpriced,
                          lead_unpriced)
SELECT x.bucket || '|' || x.session_id::text || '|' || COALESCE(x.task_id::text, '-')
           || '|' || x.agent_id::text || '|' || COALESCE(x.project_id::text, '-')
           || '|' || x.billing || '|' || length(x.harness)::text || ':' || x.harness
           || '|' || x.model,
       x.bucket, x.session_id, x.model, x.billing, x.task_id, x.agent_id, x.project_id,
       x.harness,
       SUM(x.input_tokens::float8 / x.parts), SUM(x.output_tokens::float8 / x.parts),
       SUM(x.cache_write::float8 / x.parts), SUM(x.cache_read_tokens::float8 / x.parts),
       COALESCE(SUM(x.cost_micros::float8 / x.parts), 0),
       COUNT(*), SUM(x.lead),
       SUM(CASE WHEN x.cost_micros IS NULL THEN 1 ELSE 0 END),
       SUM(CASE WHEN x.cost_micros IS NULL THEN x.lead ELSE 0 END)
  FROM (SELECT to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24') AS bucket,
               r.session_id, r.model, r.billing, a.task_id, r.agent_id, r.project_id,
               r.harness, r.input_tokens, r.output_tokens,
               r.cache_write_5m_tokens + r.cache_write_1h_tokens AS cache_write,
               r.cache_read_tokens, r.cost_micros, a.parts,
               CASE WHEN ROW_NUMBER() OVER (
                        PARTITION BY a.usage_id
                        ORDER BY COALESCE(a.task_id::text, '') COLLATE \"C\") = 1
                    THEN 1 ELSE 0 END AS lead
          FROM usage_records r
          JOIN usage_allocations a ON a.scope_id = r.scope_id AND a.usage_id = r.id
         WHERE r.scope_id = axl_current_scope()
           AND r.occurred_at >= $1 AND r.occurred_at < $2) x
 GROUP BY x.bucket, x.session_id, x.model, x.billing, x.task_id, x.agent_id,
          x.project_id, x.harness";

/// Bounds that hold every stored time, for a whole-table rebuild.
const EVER: (OffsetDateTime, OffsetDateTime) = (
    time::macros::datetime!(0001-01-01 0:00 UTC),
    time::macros::datetime!(9999-12-31 0:00 UTC),
);

/// Recomputes the usage cells inside the caller's write transaction, which holds the
/// rollup lock exclusively: every bucket with a raw row received at or after `since`, or the
/// whole rollup without one. Then records the reconcile cursor (the newest `received_at`)
/// and `now` in `rollup_state`.
pub(super) async fn rebuild_usage(
    c: &mut PgConnection,
    since: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> StoreResult<RollupRebuilt> {
    let mut out = RollupRebuilt::default();
    match since {
        None => {
            sqlx::query("DELETE FROM usage_rollup WHERE scope_id = axl_current_scope()")
                .execute(&mut *c)
                .await?;
            // Every record joins its allocations: a hash join, whatever the statistics say.
            // Right after an import (or before the first ANALYZE) the planner believes the
            // tables are nearly empty and picks a nested loop that is quadratic in the rows.
            // `SET LOCAL` ends with this transaction.
            sqlx::query("SET LOCAL enable_nestloop = off")
                .execute(&mut *c)
                .await?;
            out.rows = sqlx::query(REBUILD_RANGE)
                .bind(EVER.0)
                .bind(EVER.1)
                .execute(&mut *c)
                .await?
                .rows_affected();
        }
        Some(since) => {
            let buckets: Vec<OffsetDateTime> = sqlx::query_scalar(
                "SELECT DISTINCT date_trunc('hour', occurred_at AT TIME ZONE 'UTC')
                                 AT TIME ZONE 'UTC'
                   FROM usage_records
                  WHERE scope_id = axl_current_scope() AND received_at >= $1 ORDER BY 1",
            )
            .bind(since)
            .fetch_all(&mut *c)
            .await?;
            for start in &buckets {
                sqlx::query(
                    "DELETE FROM usage_rollup WHERE scope_id = axl_current_scope() AND bucket = $1",
                )
                .bind(crate::store::rollup::bucket_of(*start))
                .execute(&mut *c)
                .await?;
                out.rows += sqlx::query(REBUILD_RANGE)
                    .bind(*start)
                    .bind(*start + Duration::hours(1))
                    .execute(&mut *c)
                    .await?
                    .rows_affected();
            }
            out.buckets = Some(buckets.len() as u64);
        }
    }
    sqlx::query(
        "INSERT INTO rollup_state (domain, version, cursor, rebuilt_at)
         VALUES ($1, $2, (SELECT MAX(received_at) FROM usage_records
                           WHERE scope_id = axl_current_scope()), $3)
         ON CONFLICT (scope_id, domain) DO UPDATE SET
             version = excluded.version, cursor = excluded.cursor,
             rebuilt_at = excluded.rebuilt_at",
    )
    .bind(RollupDomain::Usage.as_str())
    .bind(RollupDomain::Usage.version())
    .bind(now)
    .execute(&mut *c)
    .await?;
    Ok(out)
}

/// Whether a summary counts every allocation (a task key or a single-task filter: a record
/// has at most one allocation per task) or each record once, on its lead allocation.
fn per_allocation(filter: &UsageFilter, group: UsageGroup) -> bool {
    group == UsageGroup::Task || matches!(filter.task, Some(TaskScope::Task { .. }))
}

/// The group key (text) over a rollup row (`u`) or a raw record (`r`, with allocation `a`).
fn key_sql(group: UsageGroup, raw: bool) -> String {
    let p = if raw { "r" } else { "u" };
    match group {
        UsageGroup::Total => "NULL::text".into(),
        UsageGroup::Project => format!(
            "COALESCE((SELECT merged_into FROM projects WHERE id = {p}.project_id),
                      {p}.project_id)::text"
        ),
        UsageGroup::Agent => format!(
            "COALESCE((SELECT merged_into FROM agents WHERE id = {p}.agent_id),
                      {p}.agent_id)::text"
        ),
        UsageGroup::Task if raw => "a.task_id::text".into(),
        UsageGroup::Task => "u.task_id::text".into(),
        UsageGroup::Harness => format!("{p}.harness"),
        UsageGroup::Host => "g.host".into(),
        UsageGroup::Account => {
            format!("(SELECT s.account_name FROM sessions s WHERE s.id = {p}.session_id)")
        }
        UsageGroup::Model => format!("{p}.model"),
        UsageGroup::Day if raw => "to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')".into(),
        UsageGroup::Day => "substr(u.bucket, 1, 10)".into(),
        UsageGroup::Hour if raw => {
            "to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24')".into()
        }
        UsageGroup::Hour => "u.bucket".into(),
    }
}

/// `AND` the filter's conditions over `u` (rollup) or `r`/`a` (raw); only the filters set,
/// so the plan never carries a `($n IS NULL OR …)` branch.
fn push_filters(b: &mut QueryBuilder<Postgres>, f: &UsageFilter, raw: bool) {
    let p = if raw { "r" } else { "u" };
    let task = if raw { "a.task_id" } else { "u.task_id" };
    if let Some(project) = f.project {
        b.push(format!(
            " AND COALESCE((SELECT merged_into FROM projects WHERE id = {p}.project_id),
                           {p}.project_id) = "
        ))
        .push_bind(project.as_uuid());
    }
    if !f.agents.is_empty() {
        b.push(format!(
            " AND COALESCE((SELECT merged_into FROM agents WHERE id = {p}.agent_id),
                           {p}.agent_id) = ANY("
        ))
        .push_bind(f.agents.iter().map(|a| a.as_uuid()).collect::<Vec<_>>())
        .push(")");
    }
    if !f.harnesses.is_empty() {
        b.push(format!(" AND {p}.harness = ANY("))
            .push_bind(f.harnesses.clone())
            .push(")");
    }
    if !f.hosts.is_empty() {
        b.push(" AND g.host = ANY(")
            .push_bind(f.hosts.clone())
            .push(")");
    }
    if let Some(model) = &f.model {
        b.push(format!(" AND {p}.model = "))
            .push_bind(model.clone());
    }
    if let Some(billing) = f.billing {
        b.push(format!(" AND {p}.billing = "))
            .push_bind(billing.as_str());
    }
    match f.task {
        None => {}
        Some(TaskScope::NoTask) => {
            b.push(format!(" AND {task} IS NULL"));
        }
        Some(TaskScope::Task { id, .. }) => {
            b.push(format!(" AND {task} = ")).push_bind(id.as_uuid());
        }
    }
}

fn usage_row(r: &PgRow) -> StoreResult<UsageRow> {
    Ok(UsageRow {
        key: r.try_get("key")?,
        requests: r.try_get("requests")?,
        sessions: r.try_get("sessions")?,
        input: r.try_get("input")?,
        output: r.try_get("output")?,
        cache_write: r.try_get("cache_write")?,
        cache_read: r.try_get("cache_read")?,
        cost_micros: r.try_get("cost_micros")?,
        unpriced: r.try_get("unpriced")?,
        estimated: r.try_get("estimated")?,
        estimated_cost_micros: r.try_get("estimated_cost_micros")?,
    })
}

impl PostgresStore {
    /// `usage_summary` through the rollup: whole hours from `usage_rollup`, the partial
    /// hours at the range's edges from the raw rows, summed per key. A task-and-subtasks
    /// filter (which counts a record once across several tasks) reads the raw rows.
    pub(super) async fn usage_summary_rollup(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        if matches!(filter.task, Some(TaskScope::Task { subtasks: true, .. })) {
            return self.usage_summary_raw(filter, group).await;
        }
        let split = split_range(filter.from, filter.to);
        let (req, unp) = if per_allocation(filter, group) {
            ("u.alloc_requests", "u.alloc_unpriced")
        } else {
            ("u.lead_requests", "u.lead_unpriced")
        };
        let host = group == UsageGroup::Host || !filter.hosts.is_empty();
        // Total has no GROUP BY (one row even when nothing matches), so no key column.
        let mut b = QueryBuilder::<Postgres>::new(if group == UsageGroup::Total {
            "SELECT NULL::text AS key,"
        } else {
            "SELECT c.key AS key,"
        });
        b.push(
            " COALESCE(SUM(c.requests), 0)::bigint AS requests,
                    COUNT(DISTINCT CASE WHEN c.requests > 0 THEN c.session_id END) AS sessions,
                    COALESCE(SUM(c.input), 0)::float8 AS input,
                    COALESCE(SUM(c.output), 0)::float8 AS output,
                    COALESCE(SUM(c.cache_write), 0)::float8 AS cache_write,
                    COALESCE(SUM(c.cache_read), 0)::float8 AS cache_read,
                    COALESCE(SUM(c.cost), 0)::float8 AS cost_micros,
                    COALESCE(SUM(c.unpriced), 0)::bigint AS unpriced,
                    COALESCE(SUM(c.estimated), 0)::bigint AS estimated,
                    COALESCE(SUM(c.est_cost), 0)::float8 AS estimated_cost_micros
               FROM (",
        );
        let mut parts = 0;
        if let Some((lo, hi)) = split.buckets {
            b.push(format!(
                "SELECT {key} AS key, u.session_id, {req} AS requests, u.input, u.output,
                        u.cache_write, u.cache_read, u.cost_micros AS cost, {unp} AS unpriced,
                        CASE WHEN u.billing <> 'api' THEN {req} ELSE 0 END AS estimated,
                        CASE WHEN u.billing <> 'api' THEN u.cost_micros ELSE 0 END AS est_cost
                   FROM usage_rollup u",
                key = key_sql(group, false)
            ));
            if host {
                b.push(" JOIN agents g ON g.id = u.agent_id");
            }
            b.push(" WHERE u.scope_id = axl_current_scope()");
            if let Some(lo) = lo {
                b.push(" AND u.bucket >= ").push_bind(lo);
            }
            if let Some(hi) = hi {
                b.push(" AND u.bucket < ").push_bind(hi);
            }
            push_filters(&mut b, filter, false);
            parts += 1;
        }
        for (from, to) in split.raw {
            if parts > 0 {
                b.push(" UNION ALL ");
            }
            b.push(format!(
                "SELECT {key} AS key, r.session_id, COUNT(DISTINCT r.id) AS requests,
                        SUM(r.input_tokens::float8 / a.parts) AS input,
                        SUM(r.output_tokens::float8 / a.parts) AS output,
                        SUM((r.cache_write_5m_tokens + r.cache_write_1h_tokens)::float8
                            / a.parts) AS cache_write,
                        SUM(r.cache_read_tokens::float8 / a.parts) AS cache_read,
                        COALESCE(SUM(r.cost_micros::float8 / a.parts), 0) AS cost,
                        COUNT(DISTINCT CASE WHEN r.cost_micros IS NULL THEN r.id END) AS unpriced,
                        COUNT(DISTINCT CASE WHEN r.billing <> 'api' THEN r.id END) AS estimated,
                        COALESCE(SUM(CASE WHEN r.billing <> 'api'
                                          THEN r.cost_micros::float8 / a.parts END), 0) AS est_cost
                   FROM usage_records r
                   JOIN usage_allocations a ON a.scope_id = r.scope_id AND a.usage_id = r.id",
                key = key_sql(group, true)
            ));
            if host {
                b.push(" JOIN agents g ON g.id = r.agent_id");
            }
            b.push(" WHERE r.scope_id = axl_current_scope() AND r.occurred_at >= ")
                .push_bind(from)
                .push(" AND r.occurred_at < ")
                .push_bind(to);
            push_filters(&mut b, filter, true);
            b.push(" GROUP BY 1, 2");
            parts += 1;
        }
        if parts == 0 {
            // An empty range: no part, so an empty set of the parts' shape.
            b.push(
                "SELECT NULL::text AS key, NULL::uuid AS session_id, 0::bigint AS requests,
                        0::float8 AS input, 0::float8 AS output, 0::float8 AS cache_write,
                        0::float8 AS cache_read, 0::float8 AS cost, 0::bigint AS unpriced,
                        0::bigint AS estimated, 0::float8 AS est_cost WHERE false",
            );
        }
        b.push(") c");
        if group != UsageGroup::Total {
            b.push(" GROUP BY c.key");
        }
        let rows = b.build().fetch_all(&mut *self.db.read().await?).await?;
        rows.iter().map(usage_row).collect()
    }

    pub(super) async fn rebuild_rollup(
        &self,
        domain: RollupDomain,
        since: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<RollupRebuilt> {
        let mut tx = begin(&self.db).await?;
        lock_rollup(&mut tx, domain).await?;
        let out = match domain {
            RollupDomain::Usage => rebuild_usage(&mut tx, since, now).await?,
            RollupDomain::TaskFlow => {
                super::task_flow::rebuild_task_flow(&mut tx, since, now).await?
            }
            RollupDomain::CiEpisodes => {
                super::ci_episodes::rebuild_ci_episodes(&mut tx, since, now).await?
            }
        };
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn rollup_state(
        &self,
        domain: RollupDomain,
    ) -> StoreResult<Option<RollupState>> {
        let row = sqlx::query(
            "SELECT domain, version, cursor, rebuilt_at FROM rollup_state
              WHERE scope_id = axl_current_scope() AND domain = $1",
        )
        .bind(domain.as_str())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(RollupState {
                domain: r.try_get("domain")?,
                version: r.try_get("version")?,
                cursor: r.try_get("cursor")?,
                rebuilt_at: r.try_get("rebuilt_at")?,
            })
        })
        .transpose()
    }
}
