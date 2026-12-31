//! Rollups on SQLite (see `store::rollup`): applying deltas, rebuilding and reading
//! `usage_rollup`. A write transaction is the database's single writer (`BEGIN IMMEDIATE`),
//! so writers and rebuilds never interleave and need no lock of their own.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::{Duration, OffsetDateTime};

use crate::store::rollup::{
    CellDelta, RollupDomain, RollupRebuilt, RollupState, UsageFacts, split_range,
};
use crate::store::{StoreResult, TaskScope, UsageCounts, UsageFilter, UsageGroup, UsageRow};

use super::SqliteStore;
use super::common::{opt_uuid, parse_text, ts, uuid_of};

/// Adds `deltas` (merged and sorted by `rollup::merge_deltas`) to their cells, inside the
/// writer's transaction.
pub(super) async fn apply_usage_deltas(
    c: &mut SqliteConnection,
    in_scope: &str,
    deltas: &[CellDelta],
) -> StoreResult<()> {
    for d in deltas {
        let (cell, m) = (&d.cell, &d.measures);
        sqlx::query(
            "INSERT INTO usage_rollup (scope_id, cell_key, bucket, session_id, model, billing,
                                       task_id, agent_id, project_id, harness, input, output,
                                       cache_write, cache_read, cost_micros, alloc_requests,
                                       lead_requests, alloc_unpriced, lead_unpriced)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                     ?18, ?19)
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
        .bind(in_scope)
        .bind(&d.key)
        .bind(&cell.bucket)
        .bind(cell.session.to_string())
        .bind(&cell.model)
        .bind(cell.billing.as_str())
        .bind(cell.task.map(|t| t.to_string()))
        .bind(cell.agent.to_string())
        .bind(cell.project.map(|p| p.to_string()))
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

/// The stored record `id` as the rollup sees it (`None` when it does not exist).
pub(super) async fn usage_facts(
    c: &mut SqliteConnection,
    in_scope: &str,
    id: &str,
) -> StoreResult<Option<UsageFacts>> {
    let Some(row) = sqlx::query(
        "SELECT session_id, model, billing, agent_id, project_id, harness, input_tokens,
                output_tokens, cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
                reasoning_tokens, cost_micros, occurred_at
           FROM usage_records WHERE scope_id = ?1 AND id = ?2",
    )
    .bind(in_scope)
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    else {
        return Ok(None);
    };
    let allocations = sqlx::query(
        "SELECT task_id, parts FROM usage_allocations WHERE scope_id = ?1 AND usage_id = ?2",
    )
    .bind(in_scope)
    .bind(id)
    .fetch_all(&mut *c)
    .await?
    .iter()
    .map(|a| Ok((opt_uuid(a, "task_id")?, a.try_get("parts")?)))
    .collect::<StoreResult<Vec<_>>>()?;
    Ok(Some(facts_from(&row, allocations)?))
}

fn facts_from(
    row: &SqliteRow,
    allocations: Vec<(Option<crate::domain::TaskId>, i64)>,
) -> StoreResult<UsageFacts> {
    Ok(UsageFacts {
        occurred_at: ts::dec(row.try_get("occurred_at")?)?,
        session: uuid_of(row.try_get("session_id")?)?,
        model: row.try_get("model")?,
        billing: parse_text(row.try_get("billing")?)?,
        agent: uuid_of(row.try_get("agent_id")?)?,
        project: opt_uuid(row, "project_id")?,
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

/// Every cell of the raw rows with `occurred_at` in `[?2, ?3)` (both bound; `?1` the
/// scope), computed as the migration's backfill computes it.
const REBUILD_RANGE: &str =
    "INSERT INTO usage_rollup (scope_id, cell_key, bucket, session_id, model, billing, task_id,
                          agent_id, project_id, harness, input, output, cache_write,
                          cache_read, cost_micros, alloc_requests, lead_requests,
                          alloc_unpriced, lead_unpriced)
SELECT ?1,
       x.bucket || '|' || x.session_id || '|' || COALESCE(x.task_id, '-') || '|' || x.agent_id
           || '|' || COALESCE(x.project_id, '-') || '|' || x.billing || '|'
           || length(x.harness) || ':' || x.harness || '|' || x.model,
       x.bucket, x.session_id, x.model, x.billing, x.task_id, x.agent_id, x.project_id,
       x.harness,
       SUM(x.input_tokens * 1.0 / x.parts), SUM(x.output_tokens * 1.0 / x.parts),
       SUM(x.cache_write * 1.0 / x.parts), SUM(x.cache_read_tokens * 1.0 / x.parts),
       COALESCE(SUM(x.cost_micros * 1.0 / x.parts), 0.0),
       COUNT(*), SUM(x.lead),
       SUM(CASE WHEN x.cost_micros IS NULL THEN 1 ELSE 0 END),
       SUM(CASE WHEN x.cost_micros IS NULL THEN x.lead ELSE 0 END)
  FROM (SELECT substr(r.occurred_at, 1, 13) AS bucket, r.session_id, r.model,
               r.billing, a.task_id, r.agent_id, r.project_id, r.harness, r.input_tokens,
               r.output_tokens, r.cache_write_5m_tokens + r.cache_write_1h_tokens AS cache_write,
               r.cache_read_tokens, r.cost_micros, a.parts,
               CASE WHEN ROW_NUMBER() OVER (PARTITION BY a.usage_id
                                            ORDER BY COALESCE(a.task_id, '')) = 1
                    THEN 1 ELSE 0 END AS lead
          FROM usage_records r
          JOIN usage_allocations a ON a.scope_id = ?1 AND a.usage_id = r.id
         WHERE r.scope_id = ?1 AND r.occurred_at >= ?2 AND r.occurred_at < ?3) x
 GROUP BY x.bucket, x.session_id, x.model, x.billing, x.task_id, x.agent_id,
          x.project_id, x.harness";

/// The first and last instants any timestamp text can hold, for a whole-table rebuild.
const EVER: (&str, &str) = ("0000", "9999");

/// Recomputes the usage cells inside the caller's write transaction: every bucket with a
/// raw row received at or after `since`, or the whole rollup without one. Then records the
/// reconcile cursor (the newest `received_at`) and `now` in `rollup_state`.
pub(super) async fn rebuild_usage(
    c: &mut SqliteConnection,
    in_scope: &str,
    since: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> StoreResult<RollupRebuilt> {
    let mut out = RollupRebuilt::default();
    match since {
        None => {
            sqlx::query("DELETE FROM usage_rollup WHERE scope_id = ?1")
                .bind(in_scope)
                .execute(&mut *c)
                .await?;
            out.rows = sqlx::query(REBUILD_RANGE)
                .bind(in_scope)
                .bind(EVER.0)
                .bind(EVER.1)
                .execute(&mut *c)
                .await?
                .rows_affected();
        }
        Some(since) => {
            let buckets: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT substr(occurred_at, 1, 13) FROM usage_records
                  WHERE scope_id = ?1 AND received_at >= ?2 ORDER BY 1",
            )
            .bind(in_scope)
            .bind(ts::enc(since))
            .fetch_all(&mut *c)
            .await?;
            for b in &buckets {
                let start = bucket_start(b)?;
                sqlx::query("DELETE FROM usage_rollup WHERE scope_id = ?1 AND bucket = ?2")
                    .bind(in_scope)
                    .bind(b)
                    .execute(&mut *c)
                    .await?;
                out.rows += sqlx::query(REBUILD_RANGE)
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
        sqlx::query_scalar("SELECT MAX(received_at) FROM usage_records WHERE scope_id = ?1")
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
    .bind(RollupDomain::Usage.as_str())
    .bind(RollupDomain::Usage.version())
    .bind(cursor)
    .bind(ts::enc(now))
    .execute(&mut *c)
    .await?;
    Ok(out)
}

/// The start of bucket `b` (`YYYY-MM-DDTHH`).
pub(crate) fn bucket_start(b: &str) -> StoreResult<OffsetDateTime> {
    ts::dec(&format!("{b}:00:00Z"))
}

/// A statement built at run time with numbered text parameters: the scope is always `?1`.
struct Sql {
    text: String,
    args: Vec<String>,
}

impl Sql {
    fn new(scope: &str) -> Self {
        Sql {
            text: String::new(),
            args: vec![scope.to_string()],
        }
    }

    fn push(&mut self, s: &str) -> &mut Self {
        self.text.push_str(s);
        self
    }

    /// Appends a parameter holding `v`.
    fn bind(&mut self, v: impl Into<String>) -> &mut Self {
        self.args.push(v.into());
        let n = self.args.len();
        self.text.push_str(&format!("?{n}"));
        self
    }

    /// Appends `(?a, ?b, …)`.
    fn list(&mut self, values: impl IntoIterator<Item = String>) -> &mut Self {
        self.text.push('(');
        for (i, v) in values.into_iter().enumerate() {
            if i > 0 {
                self.text.push_str(", ");
            }
            self.bind(v);
        }
        self.text.push(')');
        self
    }
}

/// Whether a summary counts every allocation (a task key or a single-task filter: a record
/// has at most one allocation per task) or each record once, on its lead allocation.
pub(crate) fn per_allocation(filter: &UsageFilter, group: UsageGroup) -> bool {
    group == UsageGroup::Task || matches!(filter.task, Some(TaskScope::Task { .. }))
}

/// The group key over a rollup row (`u`) or a raw record (`r`, with allocation `a`).
fn key_sql(group: UsageGroup, raw: bool) -> String {
    let p = if raw { "r" } else { "u" };
    match group {
        UsageGroup::Total => "NULL".into(),
        UsageGroup::Project => format!(
            "COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1 AND id = {p}.project_id),
                      {p}.project_id)"
        ),
        UsageGroup::Agent => format!(
            "COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1 AND id = {p}.agent_id),
                      {p}.agent_id)"
        ),
        UsageGroup::Task if raw => "a.task_id".into(),
        UsageGroup::Task => "u.task_id".into(),
        UsageGroup::Harness => format!("{p}.harness"),
        UsageGroup::Host => "g.host".into(),
        UsageGroup::Account => format!(
            "(SELECT s.account_name FROM sessions s WHERE s.scope_id = ?1 AND s.id = {p}.session_id)"
        ),
        UsageGroup::Model => format!("{p}.model"),
        UsageGroup::Day if raw => "substr(r.occurred_at, 1, 10)".into(),
        UsageGroup::Day => "substr(u.bucket, 1, 10)".into(),
        UsageGroup::Hour if raw => "substr(r.occurred_at, 1, 13)".into(),
        UsageGroup::Hour => "u.bucket".into(),
    }
}

/// `AND` the filter's conditions over `u` (rollup) or `r`/`a` (raw); only the filters set.
fn push_filters(q: &mut Sql, f: &UsageFilter, raw: bool) {
    let p = if raw { "r" } else { "u" };
    let task = if raw { "a.task_id" } else { "u.task_id" };
    if let Some(project) = f.project {
        q.push(&format!(
            " AND COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1
                             AND id = {p}.project_id), {p}.project_id) = "
        ))
        .bind(project.to_string());
    }
    if !f.agents.is_empty() {
        q.push(&format!(
            " AND COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1
                             AND id = {p}.agent_id), {p}.agent_id) IN "
        ))
        .list(f.agents.iter().map(|a| a.to_string()));
    }
    if !f.harnesses.is_empty() {
        q.push(&format!(" AND {p}.harness IN "))
            .list(f.harnesses.iter().cloned());
    }
    if !f.hosts.is_empty() {
        q.push(" AND g.host IN ").list(f.hosts.iter().cloned());
    }
    if let Some(model) = &f.model {
        q.push(&format!(" AND {p}.model = ")).bind(model.as_str());
    }
    if let Some(billing) = f.billing {
        q.push(&format!(" AND {p}.billing = "))
            .bind(billing.as_str());
    }
    match f.task {
        None => {}
        Some(TaskScope::NoTask) => {
            q.push(&format!(" AND {task} IS NULL"));
        }
        Some(TaskScope::Task { id, .. }) => {
            q.push(&format!(" AND {task} = ")).bind(id.to_string());
        }
    }
}

fn usage_row(r: &SqliteRow) -> StoreResult<UsageRow> {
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

impl SqliteStore {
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
        let scope = self.db.scope();
        let split = split_range(filter.from, filter.to);
        let (req, unp) = if per_allocation(filter, group) {
            ("u.alloc_requests", "u.alloc_unpriced")
        } else {
            ("u.lead_requests", "u.lead_unpriced")
        };
        let mut q = Sql::new(scope);
        // Total has no GROUP BY (one row even when nothing matches), so no key column.
        q.push(if group == UsageGroup::Total {
            "SELECT NULL AS key,"
        } else {
            "SELECT c.key AS key,"
        });
        q.push(
            " COALESCE(SUM(c.requests), 0) AS requests,
                    COUNT(DISTINCT CASE WHEN c.requests > 0 THEN c.session_id END) AS sessions,
                    COALESCE(SUM(c.input), 0.0) AS input, COALESCE(SUM(c.output), 0.0) AS output,
                    COALESCE(SUM(c.cache_write), 0.0) AS cache_write,
                    COALESCE(SUM(c.cache_read), 0.0) AS cache_read,
                    COALESCE(SUM(c.cost), 0.0) AS cost_micros,
                    COALESCE(SUM(c.unpriced), 0) AS unpriced,
                    COALESCE(SUM(c.estimated), 0) AS estimated,
                    COALESCE(SUM(c.est_cost), 0.0) AS estimated_cost_micros
               FROM (",
        );
        let mut parts = 0;
        if let Some((lo, hi)) = split.buckets {
            q.push(&format!(
                "SELECT {key} AS key, u.session_id, {req} AS requests, u.input, u.output,
                        u.cache_write, u.cache_read, u.cost_micros AS cost, {unp} AS unpriced,
                        CASE WHEN u.billing <> 'api' THEN {req} ELSE 0 END AS estimated,
                        CASE WHEN u.billing <> 'api' THEN u.cost_micros ELSE 0.0 END AS est_cost
                   FROM usage_rollup u
                   JOIN agents g ON g.scope_id = ?1 AND g.id = u.agent_id
                  WHERE u.scope_id = ?1",
                key = key_sql(group, false)
            ));
            if let Some(lo) = lo {
                q.push(" AND u.bucket >= ").bind(lo);
            }
            if let Some(hi) = hi {
                q.push(" AND u.bucket < ").bind(hi);
            }
            push_filters(&mut q, filter, false);
            parts += 1;
        }
        for (from, to) in split.raw {
            if parts > 0 {
                q.push(" UNION ALL ");
            }
            q.push(&format!(
                "SELECT {key} AS key, r.session_id, COUNT(DISTINCT r.id) AS requests,
                        SUM(r.input_tokens * 1.0 / a.parts) AS input,
                        SUM(r.output_tokens * 1.0 / a.parts) AS output,
                        SUM((r.cache_write_5m_tokens + r.cache_write_1h_tokens) * 1.0 / a.parts)
                            AS cache_write,
                        SUM(r.cache_read_tokens * 1.0 / a.parts) AS cache_read,
                        COALESCE(SUM(r.cost_micros * 1.0 / a.parts), 0.0) AS cost,
                        COUNT(DISTINCT CASE WHEN r.cost_micros IS NULL THEN r.id END) AS unpriced,
                        COUNT(DISTINCT CASE WHEN r.billing <> 'api' THEN r.id END) AS estimated,
                        COALESCE(SUM(CASE WHEN r.billing <> 'api'
                                          THEN r.cost_micros * 1.0 / a.parts END), 0.0) AS est_cost
                   FROM usage_records r
                   JOIN usage_allocations a ON a.scope_id = ?1 AND a.usage_id = r.id
                   JOIN agents g ON g.scope_id = ?1 AND g.id = r.agent_id
                  WHERE r.scope_id = ?1",
                key = key_sql(group, true)
            ));
            q.push(" AND r.occurred_at >= ")
                .bind(ts::enc(from))
                .push(" AND r.occurred_at < ")
                .bind(ts::enc(to));
            push_filters(&mut q, filter, true);
            q.push(" GROUP BY 1, 2");
            parts += 1;
        }
        if parts == 0 {
            // An empty range: no part, so an empty set of the parts' shape.
            q.push(
                "SELECT NULL AS key, NULL AS session_id, 0 AS requests, 0.0 AS input,
                        0.0 AS output, 0.0 AS cache_write, 0.0 AS cache_read, 0.0 AS cost,
                        0 AS unpriced, 0 AS estimated, 0.0 AS est_cost WHERE 0",
            );
        }
        q.push(") c");
        if group != UsageGroup::Total {
            q.push(" GROUP BY c.key");
        }
        let mut query = sqlx::query(sqlx::AssertSqlSafe(q.text));
        for a in q.args {
            query = query.bind(a);
        }
        let rows = query.fetch_all(&mut *self.db.read().await?).await?;
        rows.iter().map(usage_row).collect()
    }

    pub(super) async fn rebuild_rollup(
        &self,
        domain: RollupDomain,
        since: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<RollupRebuilt> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let out = match domain {
            RollupDomain::Usage => rebuild_usage(&mut tx, in_scope, since, now).await?,
            RollupDomain::TaskFlow => {
                super::task_flow::rebuild_task_flow(&mut tx, in_scope, since, now).await?
            }
            RollupDomain::CiEpisodes => {
                super::ci_episodes::rebuild_ci_episodes(&mut tx, in_scope, since, now).await?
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
              WHERE scope_id = ?1 AND domain = ?2",
        )
        .bind(self.db.scope())
        .bind(domain.as_str())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(RollupState {
                domain: r.try_get("domain")?,
                version: r.try_get("version")?,
                cursor: r
                    .try_get::<Option<&str>, _>("cursor")?
                    .map(ts::dec)
                    .transpose()?,
                rebuilt_at: ts::dec(r.try_get("rebuilt_at")?)?,
            })
        })
        .transpose()
    }
}
