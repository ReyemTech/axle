//! Token usage: inserts, summaries and repricing.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{SessionId, UsageId};
use crate::store::{
    Priced, Pricer, RepriceRow, StoreResult, StoredUsage, TaskScope, UsageBatch, UsageCounts,
    UsageFilter, UsageGroup, UsageRow, UsageWritten,
};

use super::SqliteStore;
use super::common::{live_agent, live_project, opt_uuid, parse_text, ts, uuid_of};
use super::rollup;
use crate::store::rollup::merge_deltas;

/// The aggregate statement for `group` (binds: scope, from, to, project, agents, harnesses,
/// hosts (each a JSON array, or NULL for any), model, billing, task mode 0 none / 1 no task / 2 task / 3 task and subtasks, task id).
macro_rules! usage_sql {
    ($key:literal, $group_by:literal) => {
        concat!(
            "WITH RECURSIVE tree(id) AS (
                 SELECT ?11 UNION ALL SELECT t.id FROM tasks t JOIN tree ON t.parent_id = tree.id
                   WHERE t.scope_id = ?1)
             SELECT ", $key, " AS key,
                    COUNT(DISTINCT r.id) AS requests,
                    COUNT(DISTINCT r.session_id) AS sessions,
                    COALESCE(SUM(r.input_tokens * 1.0 / a.parts), 0.0) AS input,
                    COALESCE(SUM(r.output_tokens * 1.0 / a.parts), 0.0) AS output,
                    COALESCE(SUM((r.cache_write_5m_tokens + r.cache_write_1h_tokens) * 1.0
                                 / a.parts), 0.0) AS cache_write,
                    COALESCE(SUM(r.cache_read_tokens * 1.0 / a.parts), 0.0) AS cache_read,
                    COALESCE(SUM(r.cost_micros * 1.0 / a.parts), 0.0) AS cost_micros,
                    COUNT(DISTINCT CASE WHEN r.cost_micros IS NULL THEN r.id END) AS unpriced,
                    COUNT(DISTINCT CASE WHEN r.billing <> 'api' THEN r.id END) AS estimated,
                    COALESCE(SUM(CASE WHEN r.billing <> 'api'
                                      THEN r.cost_micros * 1.0 / a.parts END), 0.0)
                        AS estimated_cost_micros
             FROM usage_records r
             JOIN usage_allocations a ON a.scope_id = ?1 AND a.usage_id = r.id
             JOIN agents g ON g.scope_id = ?1 AND g.id = r.agent_id
             WHERE r.scope_id = ?1 AND (?2 IS NULL OR r.occurred_at >= ?2)
               AND (?3 IS NULL OR r.occurred_at < ?3)
               AND (?4 IS NULL OR COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1
                 AND id = r.project_id), r.project_id) = ?4)
               AND (?5 IS NULL OR COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1
                 AND id = r.agent_id), r.agent_id) IN (SELECT value FROM json_each(?5)))
               AND (?6 IS NULL OR r.harness IN (SELECT value FROM json_each(?6)))
               AND (?7 IS NULL OR g.host IN (SELECT value FROM json_each(?7)))
               AND (?8 IS NULL OR r.model = ?8)
               AND (?9 IS NULL OR r.billing = ?9)
               AND (?10 = 0
                    OR (?10 = 1 AND a.task_id IS NULL)
                    OR (?10 = 2 AND a.task_id = ?11)
                    OR (?10 = 3 AND a.task_id IN (SELECT id FROM tree)))",
            $group_by
        )
    };
}

fn usage_summary_sql(group: UsageGroup) -> &'static str {
    match group {
        UsageGroup::Total => usage_sql!("NULL", ""),
        UsageGroup::Project => usage_sql!(
            "COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1 AND id = r.project_id),
                      r.project_id)",
            " GROUP BY 1"
        ),
        UsageGroup::Task => usage_sql!("a.task_id", " GROUP BY 1"),
        UsageGroup::Agent => usage_sql!(
            "COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1 AND id = r.agent_id),
                      r.agent_id)",
            " GROUP BY 1"
        ),
        UsageGroup::Harness => usage_sql!("r.harness", " GROUP BY 1"),
        UsageGroup::Host => usage_sql!("g.host", " GROUP BY 1"),
        UsageGroup::Account => usage_sql!(
            "(SELECT s.account_name FROM sessions s WHERE s.scope_id = ?1 AND s.id = r.session_id)",
            " GROUP BY 1"
        ),
        UsageGroup::Model => usage_sql!("r.model", " GROUP BY 1"),
        UsageGroup::Day => usage_sql!("substr(r.occurred_at, 1, 10)", " GROUP BY 1"),
        UsageGroup::Hour => usage_sql!("substr(r.occurred_at, 1, 13)", " GROUP BY 1"),
    }
}

/// An "any of" filter as a JSON array for `json_each`; `None` (any) when empty.
fn any_of(values: impl Iterator<Item = String>) -> Option<String> {
    let values: Vec<String> = values.collect();
    (!values.is_empty()).then(|| serde_json::Value::from(values).to_string())
}

fn counts_from(row: &SqliteRow) -> StoreResult<UsageCounts> {
    Ok(UsageCounts {
        input: row.try_get("input_tokens")?,
        output: row.try_get("output_tokens")?,
        cache_write_5m: row.try_get("cache_write_5m_tokens")?,
        cache_write_1h: row.try_get("cache_write_1h_tokens")?,
        cache_read: row.try_get("cache_read_tokens")?,
        reasoning: row.try_get("reasoning_tokens")?,
    })
}

/// The tasks (id text) `session` held at `at`: claimed by it (a `claimed`, which covers a
/// resume and a same-agent takeover, or a `lease_expired_takeover`) at or before `at`, with
/// no release, finish or claim by another session after that claim and up to `at`. A
/// session that re-claimed a task it still held has two qualifying claims, hence `DISTINCT`.
async fn held_tasks(
    conn: &mut SqliteConnection,
    in_scope: &str,
    session: SessionId,
    at: OffsetDateTime,
) -> StoreResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT e.task_id FROM task_events e
         WHERE e.scope_id = ?1 AND e.kind IN ('claimed', 'lease_expired_takeover')
           AND e.actor_session_id = ?2 AND e.created_at <= ?3
           AND NOT EXISTS (SELECT 1 FROM task_events x
             WHERE x.scope_id = ?1 AND x.task_id = e.task_id AND x.created_at > e.created_at
               AND x.created_at <= ?3
               AND (x.kind IN ('released', 'done', 'cancelled', 'force_released')
                    OR (x.kind IN ('claimed', 'lease_expired_takeover')
                        AND x.actor_session_id IS NOT ?2)))",
    )
    .bind(in_scope)
    .bind(session.to_string())
    .bind(ts::enc(at))
    .fetch_all(conn)
    .await?)
}

impl SqliteStore {
    pub(super) async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten> {
        let in_scope = self.db.scope();
        let mut written = UsageWritten::default();
        let mut tx = self.db.write().await?;
        let agent = live_agent(&mut tx, in_scope, batch.agent.id).await?;
        let project = match batch.agent.project_id {
            Some(p) => Some(live_project(&mut tx, in_scope, p).await?),
            None => None,
        };
        let mut deltas = Vec::new();
        for r in batch.records {
            let id = UsageId::new();
            let priced = pricer.price(&r.model, r.speed.as_deref(), &r.counts);
            // The stored record this key may merge into, as the rollup counted it.
            let existing: Option<String> = sqlx::query_scalar(
                "SELECT id FROM usage_records WHERE scope_id = ?1 AND harness = ?2
                    AND dedupe_key = ?3",
            )
            .bind(in_scope)
            .bind(&batch.agent.harness)
            .bind(&r.key)
            .fetch_optional(&mut *tx)
            .await?;
            let old = match &existing {
                Some(e) => rollup::usage_facts(&mut tx, in_scope, e).await?,
                None => None,
            };
            let row = sqlx::query(
                "INSERT INTO usage_records (scope_id, id, harness, dedupe_key, session_id, agent_id,
                     project_id, token_id, model, input_tokens, output_tokens,
                     cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
                     reasoning_tokens, speed, billing, cost_micros, price_ref, parser,
                     harness_session_id, occurred_at, received_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                         ?17, ?18, ?19, ?20, ?21, ?22, ?23)
                 ON CONFLICT (scope_id, harness, dedupe_key) DO UPDATE SET
                     input_tokens = MAX(usage_records.input_tokens, excluded.input_tokens),
                     output_tokens = MAX(usage_records.output_tokens, excluded.output_tokens),
                     cache_write_5m_tokens = MAX(usage_records.cache_write_5m_tokens,
                                                 excluded.cache_write_5m_tokens),
                     cache_write_1h_tokens = MAX(usage_records.cache_write_1h_tokens,
                                                 excluded.cache_write_1h_tokens),
                     cache_read_tokens = MAX(usage_records.cache_read_tokens,
                                             excluded.cache_read_tokens),
                     reasoning_tokens = MAX(usage_records.reasoning_tokens,
                                            excluded.reasoning_tokens)
                 WHERE usage_records.token_id = excluded.token_id
                   AND usage_records.project_id IS excluded.project_id
                   AND (usage_records.input_tokens < excluded.input_tokens
                     OR usage_records.output_tokens < excluded.output_tokens
                     OR usage_records.cache_write_5m_tokens < excluded.cache_write_5m_tokens
                     OR usage_records.cache_write_1h_tokens < excluded.cache_write_1h_tokens
                     OR usage_records.cache_read_tokens < excluded.cache_read_tokens
                     OR usage_records.reasoning_tokens < excluded.reasoning_tokens)
                 RETURNING id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                           cache_write_1h_tokens, cache_read_tokens, reasoning_tokens",
            )
            .bind(in_scope)
            .bind(id.to_string())
            .bind(&batch.agent.harness)
            .bind(&r.key)
            .bind(batch.session.to_string())
            .bind(agent.to_string())
            .bind(project.map(|p| p.to_string()))
            .bind(batch.token.to_string())
            .bind(&r.model)
            .bind(r.counts.input)
            .bind(r.counts.output)
            .bind(r.counts.cache_write_5m)
            .bind(r.counts.cache_write_1h)
            .bind(r.counts.cache_read)
            .bind(r.counts.reasoning)
            .bind(&r.speed)
            .bind(r.billing.as_str())
            .bind(priced.as_ref().map(|p| p.cost_micros))
            .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
            .bind(batch.parser)
            .bind(batch.harness_session_id)
            .bind(ts::enc(r.occurred_at))
            .bind(ts::enc(batch.now))
            .fetch_optional(&mut *tx)
            .await?;
            // No row: another token/project owns this key or no counts grew.
            // A retry with the same counts must not silently reprice history.
            let Some(row) = row else {
                written.duplicate += 1;
                continue;
            };
            let stored: UsageId = uuid_of(row.try_get("id")?)?;
            if stored == id {
                written.inserted += 1;
                // The record's own task hint, else the tasks the session held then.
                let tasks = match r.task {
                    Some(t) => vec![t.to_string()],
                    None => held_tasks(&mut tx, in_scope, batch.session, r.occurred_at).await?,
                };
                let parts = tasks.len().max(1) as i64;
                let tasks: Vec<Option<String>> = if tasks.is_empty() {
                    vec![None]
                } else {
                    tasks.into_iter().map(Some).collect()
                };
                for task in tasks {
                    sqlx::query(
                        "INSERT INTO usage_allocations (scope_id, usage_id, task_id,
                                                        parts) VALUES (?1, ?2, ?3, ?4)",
                    )
                    .bind(in_scope)
                    .bind(id.to_string())
                    .bind(task)
                    .bind(parts)
                    .execute(&mut *tx)
                    .await?;
                }
                if let Some(new) = rollup::usage_facts(&mut tx, in_scope, &id.to_string()).await? {
                    deltas.extend(new.deltas());
                }
            } else {
                written.duplicate += 1;
                let model: String = row.try_get("model")?;
                let speed: Option<String> = row.try_get("speed")?;
                let priced = pricer.price(&model, speed.as_deref(), &counts_from(&row)?);
                sqlx::query(
                    "UPDATE usage_records SET cost_micros = ?2, price_ref = ?3
                             WHERE scope_id = ?1 AND id = ?4",
                )
                .bind(in_scope)
                .bind(priced.as_ref().map(|p| p.cost_micros))
                .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                .bind(stored.to_string())
                .execute(&mut *tx)
                .await?;
                let new = rollup::usage_facts(&mut tx, in_scope, &stored.to_string()).await?;
                if let (Some(old), Some(new)) = (&old, new) {
                    deltas.extend(new.change_from(old));
                }
            }
        }
        rollup::apply_usage_deltas(&mut tx, in_scope, &merge_deltas(deltas)).await?;
        tx.commit().await?;
        Ok(written)
    }

    pub(super) async fn get_usage(
        &self,
        harness: &str,
        key: &str,
    ) -> StoreResult<Option<StoredUsage>> {
        let in_scope = self.db.scope();
        let Some(row) = sqlx::query(
            "SELECT id, harness, session_id, agent_id, project_id, model, input_tokens,
                    output_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
                    cache_read_tokens, reasoning_tokens, speed, billing, cost_micros, price_ref,
                    parser, harness_session_id, occurred_at, received_at
             FROM usage_records WHERE scope_id = ?1 AND harness = ?2 AND dedupe_key = ?3",
        )
        .bind(in_scope)
        .bind(harness)
        .bind(key)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        else {
            return Ok(None);
        };
        let id: &str = row.try_get("id")?;
        let allocations = sqlx::query(
            "SELECT task_id, parts FROM usage_allocations
             WHERE scope_id = ?1 AND usage_id = ?2 ORDER BY COALESCE(task_id, '')",
        )
        .bind(in_scope)
        .bind(id)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|a| Ok((opt_uuid(a, "task_id")?, a.try_get("parts")?)))
        .collect::<StoreResult<Vec<_>>>()?;
        Ok(Some(StoredUsage {
            id: uuid_of(id)?,
            harness: row.try_get("harness")?,
            session: uuid_of(row.try_get("session_id")?)?,
            agent: uuid_of(row.try_get("agent_id")?)?,
            project: opt_uuid(&row, "project_id")?,
            model: row.try_get("model")?,
            counts: counts_from(&row)?,
            speed: row.try_get("speed")?,
            billing: parse_text(row.try_get("billing")?)?,
            cost_micros: row.try_get("cost_micros")?,
            price_ref: row.try_get("price_ref")?,
            parser: row.try_get("parser")?,
            harness_session_id: row.try_get("harness_session_id")?,
            occurred_at: ts::dec(row.try_get("occurred_at")?)?,
            received_at: ts::dec(row.try_get("received_at")?)?,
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
            None => (0, None),
            Some(TaskScope::NoTask) => (1, None),
            Some(TaskScope::Task { id, subtasks }) => (if subtasks { 3 } else { 2 }, Some(id)),
        };
        sqlx::query(usage_summary_sql(group))
            .bind(self.db.scope())
            .bind(filter.from.map(ts::enc))
            .bind(filter.to.map(ts::enc))
            .bind(filter.project.map(|p| p.to_string()))
            .bind(any_of(filter.agents.iter().map(|a| a.to_string())))
            .bind(any_of(filter.harnesses.iter().cloned()))
            .bind(any_of(filter.hosts.iter().cloned()))
            .bind(filter.model.as_deref())
            .bind(filter.billing.map(|b| b.as_str()))
            .bind(mode)
            .bind(task.map(|t| t.to_string()))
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
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT id, project_id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                    cache_write_1h_tokens, cache_read_tokens, reasoning_tokens
             FROM usage_records
             WHERE scope_id = ?1 AND (?2 IS NULL OR occurred_at >= ?2)
               AND (?3 = 0 OR cost_micros IS NULL)
               AND (?4 IS NULL OR id > ?4)
             ORDER BY id LIMIT ?5",
        )
        .bind(in_scope)
        .bind(since.map(ts::enc))
        .bind(unpriced_only)
        .bind(after.map(|a| a.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| {
            Ok(RepriceRow {
                project: opt_uuid(r,"project_id")?,
                id: uuid_of(r.try_get("id")?)?,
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let mut deltas = Vec::new();
        for (id, priced) in costs {
            let old = rollup::usage_facts(&mut tx, in_scope, &id.to_string()).await?;
            sqlx::query(
                "UPDATE usage_records SET cost_micros = ?2, price_ref = ?3
                         WHERE scope_id = ?1 AND id = ?4",
            )
            .bind(in_scope)
            .bind(priced.as_ref().map(|p| p.cost_micros))
            .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
            let new = rollup::usage_facts(&mut tx, in_scope, &id.to_string()).await?;
            if let (Some(old), Some(new)) = (&old, new) {
                deltas.extend(new.change_from(old));
            }
        }
        rollup::apply_usage_deltas(&mut tx, in_scope, &merge_deltas(deltas)).await?;
        tx.commit().await?;
        Ok(())
    }
}

impl SqliteStore {
    pub(super) async fn session_billing(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, crate::domain::Billing)>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            let billing: Option<String> = sqlx::query_scalar(
                "SELECT billing FROM usage_records WHERE scope_id = ?1 AND session_id = ?2
                  ORDER BY occurred_at DESC, id DESC LIMIT 1",
            )
            .bind(in_scope)
            .bind(s.to_string())
            .fetch_optional(&mut *c)
            .await?;
            if let Some(b) = billing {
                out.push((*s, parse_text(&b)?));
            }
        }
        Ok(out)
    }
}
