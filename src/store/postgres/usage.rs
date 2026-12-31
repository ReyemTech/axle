//! Token usage: inserts, summaries and repricing.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{SessionId, UsageId};
use crate::store::{
    Priced, Pricer, RepriceRow, StoreResult, StoredUsage, TaskScope, UsageBatch, UsageCounts,
    UsageFilter, UsageGroup, UsageRow, UsageWritten,
};

use super::PostgresStore;
use super::common::{begin, live_agent, live_project, opt_id, parse_text};
use super::rollup;
use crate::store::rollup::{RollupDomain, merge_deltas};

/// The aggregate statement for `group` (binds: from, to, project, agents, harnesses, hosts
/// (each an array, empty for any), model, billing, task mode 0 none / 1 no task / 2 task / 3 task and subtasks, task id).
macro_rules! usage_sql {
    ($key:literal, $group_by:literal) => {
        concat!(
            "WITH RECURSIVE tree(id) AS (
                 SELECT $10::uuid UNION ALL
                 SELECT t.id FROM tasks t JOIN tree ON t.parent_id = tree.id)
             SELECT ",
            $key,
            " AS key,
                    COUNT(DISTINCT r.id) AS requests,
                    COUNT(DISTINCT r.session_id) AS sessions,
                    COALESCE(SUM(r.input_tokens::float8 / a.parts), 0)::float8 AS input,
                    COALESCE(SUM(r.output_tokens::float8 / a.parts), 0)::float8 AS output,
                    COALESCE(SUM((r.cache_write_5m_tokens + r.cache_write_1h_tokens)::float8
                                 / a.parts), 0)::float8 AS cache_write,
                    COALESCE(SUM(r.cache_read_tokens::float8 / a.parts), 0)::float8
                        AS cache_read,
                    COALESCE(SUM(r.cost_micros::float8 / a.parts), 0)::float8 AS cost_micros,
                    COUNT(DISTINCT CASE WHEN r.cost_micros IS NULL THEN r.id END) AS unpriced,
                    COUNT(DISTINCT CASE WHEN r.billing <> 'api' THEN r.id END) AS estimated,
                    COALESCE(SUM(CASE WHEN r.billing <> 'api'
                                      THEN r.cost_micros::float8 / a.parts END), 0)::float8
                        AS estimated_cost_micros
             FROM usage_records r
             JOIN usage_allocations a ON a.usage_id = r.id
             JOIN agents g ON g.id = r.agent_id
             WHERE ($1::timestamptz IS NULL OR r.occurred_at >= $1)
               AND ($2::timestamptz IS NULL OR r.occurred_at < $2)
               AND ($3::uuid IS NULL OR COALESCE((SELECT merged_into FROM projects WHERE id = r.project_id), r.project_id) = $3)
               AND (cardinality($4::uuid[]) = 0 OR COALESCE((SELECT merged_into FROM agents WHERE id = r.agent_id), r.agent_id) = ANY($4))
               AND (cardinality($5::text[]) = 0 OR r.harness = ANY($5))
               AND (cardinality($6::text[]) = 0 OR g.host = ANY($6))
               AND ($7::text IS NULL OR r.model = $7)
               AND ($8::text IS NULL OR r.billing = $8)
               AND ($9::int = 0
                    OR ($9 = 1 AND a.task_id IS NULL)
                    OR ($9 = 2 AND a.task_id = $10)
                    OR ($9 = 3 AND a.task_id IN (SELECT id FROM tree)))",
            $group_by
        )
    };
}

fn usage_summary_sql(group: UsageGroup) -> &'static str {
    match group {
        UsageGroup::Total => usage_sql!("NULL::text", ""),
        UsageGroup::Project => usage_sql!(
            "COALESCE((SELECT merged_into FROM projects WHERE id = r.project_id), r.project_id)::text",
            " GROUP BY 1"
        ),
        UsageGroup::Task => usage_sql!("a.task_id::text", " GROUP BY 1"),
        UsageGroup::Agent => usage_sql!(
            "COALESCE((SELECT merged_into FROM agents WHERE id = r.agent_id), r.agent_id)::text",
            " GROUP BY 1"
        ),
        UsageGroup::Harness => usage_sql!("r.harness", " GROUP BY 1"),
        UsageGroup::Host => usage_sql!("g.host", " GROUP BY 1"),
        UsageGroup::Account => usage_sql!(
            "(SELECT s.account_name FROM sessions s WHERE s.id = r.session_id)",
            " GROUP BY 1"
        ),
        UsageGroup::Model => usage_sql!("r.model", " GROUP BY 1"),
        UsageGroup::Day => usage_sql!(
            "to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')",
            " GROUP BY 1"
        ),
        UsageGroup::Hour => usage_sql!(
            "to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24')",
            " GROUP BY 1"
        ),
    }
}

fn counts_from(row: &PgRow) -> StoreResult<UsageCounts> {
    Ok(UsageCounts {
        input: row.try_get("input_tokens")?,
        output: row.try_get("output_tokens")?,
        cache_write_5m: row.try_get("cache_write_5m_tokens")?,
        cache_write_1h: row.try_get("cache_write_1h_tokens")?,
        cache_read: row.try_get("cache_read_tokens")?,
        reasoning: row.try_get("reasoning_tokens")?,
    })
}

/// The record insert, with `$conflict` as its `ON CONFLICT (scope_id, harness, dedupe_key)`
/// action (binds: `bind_record`).
macro_rules! insert_usage_sql {
    ($conflict:literal) => {
        concat!(
            "INSERT INTO usage_records (id, harness, dedupe_key, session_id, agent_id,
                 project_id, token_id, model, input_tokens, output_tokens,
                 cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
                 reasoning_tokens, speed, billing, cost_micros, price_ref, parser,
                 harness_session_id, occurred_at, received_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                     $17, $18, $19, $20, $21, $22)
             ON CONFLICT (scope_id, harness, dedupe_key) ",
            $conflict,
            " RETURNING id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                       cache_write_1h_tokens, cache_read_tokens, reasoning_tokens"
        )
    };
}

/// `insert_usage_sql!`'s binds for record `r` of `batch`.
fn bind_record<'q>(
    q: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    id: UsageId,
    batch: &'q UsageBatch<'_>,
    r: &'q crate::store::NewUsage,
    agent: crate::domain::AgentId,
    project: Option<crate::domain::ProjectId>,
    priced: Option<&'q Priced>,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    q.bind(id.as_uuid())
        .bind(&batch.agent.harness)
        .bind(&r.key)
        .bind(batch.session.as_uuid())
        .bind(agent.as_uuid())
        .bind(project.map(|p| p.as_uuid()))
        .bind(batch.token.as_uuid())
        .bind(&r.model)
        .bind(r.counts.input)
        .bind(r.counts.output)
        .bind(r.counts.cache_write_5m)
        .bind(r.counts.cache_write_1h)
        .bind(r.counts.cache_read)
        .bind(r.counts.reasoning)
        .bind(&r.speed)
        .bind(r.billing.as_str())
        .bind(priced.map(|p| p.cost_micros))
        .bind(priced.map(|p| p.price_ref.as_str()))
        .bind(batch.parser)
        .bind(batch.harness_session_id)
        .bind(r.occurred_at)
        .bind(batch.now)
}

/// The tasks `session` held at `at`: claimed by it (a `claimed`, which covers a resume and
/// a same-agent takeover, or a `lease_expired_takeover`) at or before `at`, with no release,
/// finish or claim by another session after that claim and up to `at`. A session that
/// re-claimed a task it still held has two qualifying claims, hence `DISTINCT`.
async fn held_tasks(
    conn: &mut PgConnection,
    session: SessionId,
    at: OffsetDateTime,
) -> StoreResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT e.task_id FROM task_events e
         WHERE e.kind IN ('claimed', 'lease_expired_takeover')
           AND e.actor_session_id = $1 AND e.created_at <= $2
           AND NOT EXISTS (SELECT 1 FROM task_events x
             WHERE x.task_id = e.task_id AND x.created_at > e.created_at
               AND x.created_at <= $2
               AND (x.kind IN ('released', 'done', 'cancelled', 'force_released')
                    OR (x.kind IN ('claimed', 'lease_expired_takeover')
                        AND x.actor_session_id IS DISTINCT FROM $1)))",
    )
    .bind(session.as_uuid())
    .bind(at)
    .fetch_all(conn)
    .await?)
}

impl PostgresStore {
    pub(super) async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten> {
        let mut written = UsageWritten::default();
        let mut tx = begin(&self.db).await?;
        rollup::lock_rollup_shared(&mut tx, RollupDomain::Usage).await?;
        let agent = live_agent(&mut tx, batch.agent.id).await?;
        let project = match batch.agent.project_id {
            Some(p) => Some(live_project(&mut tx, p).await?),
            None => None,
        };
        let mut deltas = Vec::new();
        for r in batch.records {
            let id = UsageId::new();
            let priced = pricer.price(&r.model, r.speed.as_deref(), &r.counts);
            // The stored record this key merges into, locked and read as the rollup counted
            // it; with none, a plain insert. An insert that loses a race to the same key
            // reads the winner's committed row and merges into it.
            let (row, old) = loop {
                let existing: Option<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM usage_records WHERE harness = $1 AND dedupe_key = $2
                        FOR UPDATE",
                )
                .bind(&batch.agent.harness)
                .bind(&r.key)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(existing) = existing else {
                    let row = bind_record(
                        sqlx::query(insert_usage_sql!("DO NOTHING")),
                        id,
                        batch,
                        r,
                        agent,
                        project,
                        priced.as_ref(),
                    )
                    .fetch_optional(&mut *tx)
                    .await?;
                    match row {
                        Some(row) => break (Some(row), None),
                        None => continue,
                    }
                };
                let old = rollup::usage_facts(&mut tx, existing).await?;
                let row = bind_record(
                    sqlx::query(insert_usage_sql!(
                        "DO UPDATE SET
                     input_tokens = GREATEST(usage_records.input_tokens, excluded.input_tokens),
                     output_tokens = GREATEST(usage_records.output_tokens,
                                              excluded.output_tokens),
                     cache_write_5m_tokens = GREATEST(usage_records.cache_write_5m_tokens,
                                                      excluded.cache_write_5m_tokens),
                     cache_write_1h_tokens = GREATEST(usage_records.cache_write_1h_tokens,
                                                      excluded.cache_write_1h_tokens),
                     cache_read_tokens = GREATEST(usage_records.cache_read_tokens,
                                                  excluded.cache_read_tokens),
                     reasoning_tokens = GREATEST(usage_records.reasoning_tokens,
                                                 excluded.reasoning_tokens)
                 WHERE usage_records.token_id = excluded.token_id
                   AND usage_records.project_id IS NOT DISTINCT FROM excluded.project_id
                   AND (usage_records.input_tokens < excluded.input_tokens
                     OR usage_records.output_tokens < excluded.output_tokens
                     OR usage_records.cache_write_5m_tokens < excluded.cache_write_5m_tokens
                     OR usage_records.cache_write_1h_tokens < excluded.cache_write_1h_tokens
                     OR usage_records.cache_read_tokens < excluded.cache_read_tokens
                     OR usage_records.reasoning_tokens < excluded.reasoning_tokens)"
                    )),
                    id,
                    batch,
                    r,
                    agent,
                    project,
                    priced.as_ref(),
                )
                .fetch_optional(&mut *tx)
                .await?;
                break (row, old);
            };
            // No row: another token/project owns this key or no counts grew.
            // A retry with the same counts must not silently reprice history.
            let Some(row) = row else {
                written.duplicate += 1;
                continue;
            };
            let stored: UsageId = row.try_get::<Uuid, _>("id")?.into();
            if stored == id {
                written.inserted += 1;
                // The record's own task hint, else the tasks the session held then.
                let tasks = match r.task {
                    Some(t) => vec![t.as_uuid()],
                    None => held_tasks(&mut tx, batch.session, r.occurred_at).await?,
                };
                let parts = tasks.len().max(1) as i64;
                let tasks: Vec<Option<Uuid>> = if tasks.is_empty() {
                    vec![None]
                } else {
                    tasks.into_iter().map(Some).collect()
                };
                for task in tasks {
                    sqlx::query(
                        "INSERT INTO usage_allocations (usage_id, task_id, parts)
                         VALUES ($1, $2, $3)",
                    )
                    .bind(id.as_uuid())
                    .bind(task)
                    .bind(parts)
                    .execute(&mut *tx)
                    .await?;
                }
                if let Some(new) = rollup::usage_facts(&mut tx, id.as_uuid()).await? {
                    deltas.extend(new.deltas());
                }
            } else {
                written.duplicate += 1;
                let model: String = row.try_get("model")?;
                let speed: Option<String> = row.try_get("speed")?;
                let priced = pricer.price(&model, speed.as_deref(), &counts_from(&row)?);
                sqlx::query(
                    "UPDATE usage_records SET cost_micros = $1, price_ref = $2 WHERE id = $3",
                )
                .bind(priced.as_ref().map(|p| p.cost_micros))
                .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                .bind(stored.as_uuid())
                .execute(&mut *tx)
                .await?;
                let new = rollup::usage_facts(&mut tx, stored.as_uuid()).await?;
                if let (Some(old), Some(new)) = (&old, new) {
                    deltas.extend(new.change_from(old));
                }
            }
        }
        rollup::apply_usage_deltas(&mut tx, &merge_deltas(deltas)).await?;
        tx.commit().await?;
        Ok(written)
    }

    pub(super) async fn get_usage(
        &self,
        harness: &str,
        key: &str,
    ) -> StoreResult<Option<StoredUsage>> {
        let Some(row) = sqlx::query(
            "SELECT id, harness, session_id, agent_id, project_id, model, input_tokens,
                    output_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
                    cache_read_tokens, reasoning_tokens, speed, billing, cost_micros, price_ref,
                    parser, harness_session_id, occurred_at, received_at
             FROM usage_records WHERE harness = $1 AND dedupe_key = $2",
        )
        .bind(harness)
        .bind(key)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        else {
            return Ok(None);
        };
        let id: Uuid = row.try_get("id")?;
        let allocations = sqlx::query(
            "SELECT task_id, parts FROM usage_allocations
             WHERE usage_id = $1 ORDER BY COALESCE(task_id::text, '')",
        )
        .bind(id)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|a| Ok((opt_id(a, "task_id")?, a.try_get("parts")?)))
        .collect::<StoreResult<Vec<_>>>()?;
        Ok(Some(StoredUsage {
            id: id.into(),
            harness: row.try_get("harness")?,
            session: row.try_get::<Uuid, _>("session_id")?.into(),
            agent: row.try_get::<Uuid, _>("agent_id")?.into(),
            project: opt_id(&row, "project_id")?,
            model: row.try_get("model")?,
            counts: counts_from(&row)?,
            speed: row.try_get("speed")?,
            billing: parse_text(row.try_get("billing")?)?,
            cost_micros: row.try_get("cost_micros")?,
            price_ref: row.try_get("price_ref")?,
            parser: row.try_get("parser")?,
            harness_session_id: row.try_get("harness_session_id")?,
            occurred_at: row.try_get("occurred_at")?,
            received_at: row.try_get("received_at")?,
            allocations,
        }))
    }

    /// Through the rollup (`rollup.rs`); `usage_summary_raw` is the reference it equals.
    pub(super) async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        self.usage_summary_rollup(filter, group).await
    }

    /// The summary straight from `usage_records` and `usage_allocations`.
    pub(super) async fn usage_summary_raw(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        let (mode, task) = match filter.task {
            None => (0_i32, None),
            Some(TaskScope::NoTask) => (1, None),
            Some(TaskScope::Task { id, subtasks }) => (if subtasks { 3 } else { 2 }, Some(id)),
        };
        sqlx::query(usage_summary_sql(group))
            .bind(filter.from)
            .bind(filter.to)
            .bind(filter.project.map(|p| p.as_uuid()))
            .bind(
                filter
                    .agents
                    .iter()
                    .map(|a| a.as_uuid())
                    .collect::<Vec<_>>(),
            )
            .bind(&filter.harnesses)
            .bind(&filter.hosts)
            .bind(filter.model.as_deref())
            .bind(filter.billing.map(|b| b.as_str()))
            .bind(mode)
            .bind(task.map(|t| t.as_uuid()))
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|r| {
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
            })
            .collect()
    }

    pub(super) async fn usage_to_reprice(
        &self,
        since: Option<OffsetDateTime>,
        unpriced_only: bool,
        after: Option<UsageId>,
        limit: u32,
    ) -> StoreResult<Vec<RepriceRow>> {
        sqlx::query(
            "SELECT id, project_id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                    cache_write_1h_tokens, cache_read_tokens, reasoning_tokens
             FROM usage_records
             WHERE ($1::timestamptz IS NULL OR occurred_at >= $1)
               AND (NOT $2 OR cost_micros IS NULL)
               AND ($3::uuid IS NULL OR id > $3)
             ORDER BY id LIMIT $4",
        )
        .bind(since)
        .bind(unpriced_only)
        .bind(after.map(|a| a.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| {
            Ok(RepriceRow {
                project: r.try_get::<Option<Uuid>,_>("project_id")?.map(Into::into),
                id: r.try_get::<Uuid, _>("id")?.into(),
                model: r.try_get("model")?,
                speed: r.try_get("speed")?,
                counts: counts_from(r)?,
            })
        })
        .collect()
    }

    pub(super) async fn set_usage_costs(
        &self,
        costs: &[(UsageId, Option<Priced>)],
    ) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        rollup::lock_rollup_shared(&mut tx, RollupDomain::Usage).await?;
        let mut deltas = Vec::new();
        for (id, priced) in costs {
            let old = rollup::usage_facts(&mut tx, id.as_uuid()).await?;
            sqlx::query("UPDATE usage_records SET cost_micros = $1, price_ref = $2 WHERE id = $3")
                .bind(priced.as_ref().map(|p| p.cost_micros))
                .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                .bind(id.as_uuid())
                .execute(&mut *tx)
                .await?;
            let new = rollup::usage_facts(&mut tx, id.as_uuid()).await?;
            if let (Some(old), Some(new)) = (&old, new) {
                deltas.extend(new.change_from(old));
            }
        }
        rollup::apply_usage_deltas(&mut tx, &merge_deltas(deltas)).await?;
        tx.commit().await?;
        Ok(())
    }
}

impl PostgresStore {
    pub(super) async fn session_billing(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, crate::domain::Billing)>> {
        let ids: Vec<Uuid> = sessions.iter().map(|s| s.as_uuid()).collect();
        let rows = sqlx::query(
            "SELECT DISTINCT ON (session_id) session_id, billing FROM usage_records
              WHERE session_id = ANY($1)
              ORDER BY session_id, occurred_at DESC, id DESC",
        )
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let mut found = std::collections::HashMap::new();
        for r in &rows {
            let id: Uuid = r.try_get("session_id")?;
            let billing: String = r.try_get("billing")?;
            found.insert(id, parse_text(&billing)?);
        }
        // In the order asked, like the SQLite backend.
        Ok(sessions
            .iter()
            .filter_map(|s| found.get(&s.as_uuid()).map(|b| (*s, *b)))
            .collect())
    }
}
