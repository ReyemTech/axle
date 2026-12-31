//! The `archive` area on Postgres: the schema report, counts, a repeatable-read snapshot
//! export and a one-transaction import, fresh or merging (see `store::archive`).

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use futures_util::TryStreamExt;
use sqlx::postgres::{PgArguments, PgRow};
use sqlx::query::Query;
use sqlx::{AssertSqlSafe, PgConnection, Postgres, Row};
use time::OffsetDateTime;

use super::PostgresStore;
use crate::store::archive::{
    AgentMove, ArchiveFault, ArchiveRow, ArchiveSchema, ArchiveScope, ArchiveSink, ArchiveSnapshot,
    ArchiveSource, Col, Deferred, Exported, HostTask, ImportOutcome, ImportPlan, MergeDb, Merger,
    SeqShift, Step, adjust_on_import, blocking_rows, check_order, count_delta, exported_tables,
    field_bool, field_f64, field_i64, field_json, field_str, field_ts, field_uuid, insert_fault,
    is_null, is_scoped, json_value, replace_values, setting_events_spec, token_in_export,
    token_select_list, ts_text, verify_counts,
};
use crate::store::{StoreError, StoreResult};

type Cols<'c> = &'c [(&'static str, Col)];

/// The select list for `cols`, cast so every type decodes the same way.
fn select_list(cols: Cols<'_>) -> String {
    cols.iter()
        .map(|(c, ty)| match ty {
            Col::Int => format!("\"{c}\"::int8 AS \"{c}\""),
            Col::Float => format!("\"{c}\"::float8 AS \"{c}\""),
            Col::Json => format!("\"{c}\"::text AS \"{c}\""),
            _ => format!("\"{c}\""),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The rows of `table` that belong to the transaction's scope, for an export and its counts:
/// row-level security keeps a scoped table's to its own; `tokens` is server-level, so the
/// ones granted the scope or referenced by its rows (`token_in_export`).
fn export_pred(table: &str) -> String {
    if is_scoped(table) {
        "true".into()
    } else {
        token_in_export("\"tokens\".id", token_granted, token_referenced)
    }
}

/// The token whose id is `id` is granted the transaction's scope.
fn token_granted(id: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM token_grants g
                  WHERE g.token_id = {id} AND g.scope_id = axl_current_scope())"
    )
}

/// A row of `table` in the transaction's scope (row-level security) references `id`.
fn token_referenced(table: &str, id: &str) -> String {
    format!("EXISTS (SELECT 1 FROM \"{table}\" r WHERE r.token_id = {id})")
}

fn select_sql(table: &str, spec: &Exported) -> String {
    let list = select_list(spec.columns);
    let list = if is_scoped(table) {
        list
    } else {
        token_select_list(
            &list,
            &token_granted("\"tokens\".id"),
            &token_in_export("\"tokens\".replaced_by", token_granted, token_referenced),
        )
    };
    format!(
        "SELECT {list} FROM \"{table}\" WHERE {} ORDER BY {}",
        export_pred(table),
        spec.order_by
    )
}

fn cast(ty: Col) -> &'static str {
    match ty {
        Col::Uuid => "uuid",
        Col::Text => "text",
        Col::Ts => "timestamptz",
        Col::Int => "int8",
        Col::Float => "float8",
        Col::Bool => "bool",
        Col::Json => "jsonb",
    }
}

fn insert_sql(table: &str, spec: &Exported) -> String {
    let cols: Vec<String> = spec
        .columns
        .iter()
        .map(|(c, _)| format!("\"{c}\""))
        .collect();
    let marks: Vec<String> = spec
        .columns
        .iter()
        .enumerate()
        .map(|(i, (_, ty))| format!("${}::{}", i + 1, cast(*ty)))
        .collect();
    // Identity columns are GENERATED ALWAYS: keep the archive's values.
    let overriding = if spec.identity.is_some() {
        " OVERRIDING SYSTEM VALUE"
    } else {
        ""
    };
    format!(
        "INSERT INTO \"{table}\" ({}){overriding} VALUES ({})",
        cols.join(", "),
        marks.join(", ")
    )
}

fn row_to_record(table: &str, cols: Cols<'_>, row: &PgRow) -> StoreResult<ArchiveRow> {
    use serde_json::Value;
    let mut out = ArchiveRow::new();
    for (i, (col, ty)) in cols.iter().enumerate() {
        let v = match ty {
            Col::Uuid => row
                .try_get::<Option<uuid::Uuid>, _>(i)?
                .map_or(Value::Null, |u| Value::String(u.to_string())),
            Col::Text => row
                .try_get::<Option<String>, _>(i)?
                .map_or(Value::Null, Value::String),
            Col::Ts => row
                .try_get::<Option<OffsetDateTime>, _>(i)?
                .map_or(Value::Null, |t| Value::String(ts_text(t))),
            Col::Int => row
                .try_get::<Option<i64>, _>(i)?
                .map_or(Value::Null, Value::from),
            Col::Float => row
                .try_get::<Option<f64>, _>(i)?
                .map_or(Value::Null, Value::from),
            Col::Bool => row
                .try_get::<Option<bool>, _>(i)?
                .map_or(Value::Null, Value::Bool),
            Col::Json => match row.try_get::<Option<String>, _>(i)? {
                None => Value::Null,
                Some(s) => json_value(table, col, &s)?,
            },
        };
        out.insert((*col).to_string(), v);
    }
    Ok(out)
}

/// Binds `row[col]` as a `ty` value (the SQL casts the parameter to the column's type).
fn bind<'q>(
    q: Query<'q, Postgres, PgArguments>,
    row: &ArchiveRow,
    table: &str,
    col: &str,
    ty: Col,
) -> Result<Query<'q, Postgres, PgArguments>, ArchiveFault> {
    Ok(match ty {
        Col::Uuid => q.bind(field_uuid(row, table, col)?),
        Col::Text => q.bind(field_str(row, table, col)?.map(str::to_string)),
        Col::Ts => q.bind(field_ts(row, table, col)?),
        Col::Int => q.bind(field_i64(row, table, col)?),
        Col::Float => q.bind(field_f64(row, table, col)?),
        Col::Bool => q.bind(field_bool(row, table, col)?),
        Col::Json => q.bind(field_json(row, col)),
    })
}

/// A merge's queries, on the import's transaction (which holds the import locks).
struct MergeConn<'a>(&'a mut PgConnection);

#[async_trait]
impl MergeDb for MergeConn<'_> {
    async fn find(
        &mut self,
        table: &'static str,
        cols: &[(&'static str, Col)],
        by: &[(&'static str, Col)],
        values: &ArchiveRow,
        nulls_match: bool,
        order_by: &'static str,
    ) -> StoreResult<Option<ArchiveRow>> {
        if !nulls_match && by.iter().any(|(c, _)| is_null(values, c)) {
            return Ok(None);
        }
        let op = if nulls_match {
            "IS NOT DISTINCT FROM"
        } else {
            "="
        };
        let filter: Vec<String> = by
            .iter()
            .enumerate()
            .map(|(i, (c, ty))| format!("\"{c}\" {op} ${}::{}", i + 1, cast(*ty)))
            .collect();
        let order = if order_by.is_empty() {
            String::new()
        } else {
            format!(" ORDER BY {order_by}")
        };
        let sql = format!(
            "SELECT {} FROM \"{table}\" WHERE {}{order} LIMIT 1",
            select_list(cols),
            filter.join(" AND ")
        );
        let mut q = sqlx::query(AssertSqlSafe(sql));
        for (c, ty) in by {
            q = bind(q, values, table, c, *ty)?;
        }
        match q.fetch_optional(&mut *self.0).await? {
            None => Ok(None),
            Some(r) => row_to_record(table, cols, &r).map(Some),
        }
    }

    async fn update(
        &mut self,
        table: &'static str,
        set: &[(&'static str, Col)],
        by: &[(&'static str, Col)],
        values: &ArchiveRow,
    ) -> StoreResult<()> {
        let sets: Vec<String> = set
            .iter()
            .enumerate()
            .map(|(i, (c, ty))| format!("\"{c}\" = ${}::{}", i + 1, cast(*ty)))
            .collect();
        let filter: Vec<String> = by
            .iter()
            .enumerate()
            .map(|(i, (c, ty))| {
                format!(
                    "\"{c}\" IS NOT DISTINCT FROM ${}::{}",
                    set.len() + i + 1,
                    cast(*ty)
                )
            })
            .collect();
        let sql = format!(
            "UPDATE \"{table}\" SET {} WHERE {}",
            sets.join(", "),
            filter.join(" AND ")
        );
        let mut q = sqlx::query(AssertSqlSafe(sql));
        for (c, ty) in set.iter().chain(by) {
            q = bind(q, values, table, c, *ty)?;
        }
        if let Err(e) = q.execute(&mut *self.0).await {
            return Err(ArchiveFault::Invalid(format!("merging into {table}: {e}")).into());
        }
        Ok(())
    }

    async fn materialize_receipts(&mut self, agent: &str) -> StoreResult<u64> {
        let agent = uuid::Uuid::parse_str(agent)
            .map_err(|e| ArchiveFault::Invalid(format!("agent_cursors.agent_id {agent:?}: {e}")))?;
        let count = "SELECT COUNT(*)::int8 FROM message_recipients";
        let before: i64 = sqlx::query_scalar(count).fetch_one(&mut *self.0).await?;
        super::common::materialize_for(&mut *self.0, Some(agent)).await?;
        let after: i64 = sqlx::query_scalar(count).fetch_one(&mut *self.0).await?;
        Ok((after - before).max(0) as u64)
    }

    async fn live_agents_of(&mut self, token: &str, host: &str) -> StoreResult<Vec<ArchiveRow>> {
        let token = uuid::Uuid::parse_str(token)
            .map_err(|e| ArchiveFault::Invalid(format!("token {token:?}: {e}")))?;
        let cols: &[(&str, Col)] = &[
            ("id", Col::Uuid),
            ("project_id", Col::Uuid),
            ("host", Col::Text),
            ("harness", Col::Text),
        ];
        let rows = sqlx::query(
            "SELECT DISTINCT a.id, a.project_id, a.host, a.harness
               FROM agents a JOIN sessions s ON s.agent_id = a.id
              WHERE s.token_id = $1 AND a.host = $2 AND a.merged_into IS NULL
              ORDER BY a.id",
        )
        .bind(token)
        .bind(host)
        .fetch_all(&mut *self.0)
        .await?;
        rows.iter()
            .map(|r| row_to_record("agents", cols, r))
            .collect()
    }

    async fn rename_agent(
        &mut self,
        a: &AgentMove,
        now: OffsetDateTime,
    ) -> StoreResult<(String, BTreeMap<String, i64>)> {
        let id = |s: &str| {
            uuid::Uuid::parse_str(s)
                .map_err(|e| StoreError::from(ArchiveFault::Invalid(format!("id {s:?}: {e}"))))
        };
        let tokens = a
            .tokens
            .iter()
            .map(|t| id(t))
            .collect::<StoreResult<Vec<_>>>()?;
        let project = a.project.as_deref().map(id).transpose()?;
        let before = counts(&mut *self.0).await?;
        let into = super::hosts::rename_agent(
            &mut *self.0,
            super::hosts::RenameAgent {
                from: id(&a.from)?,
                project,
                host: &a.host,
                harness: &a.harness,
                to: &a.to,
                tokens: &tokens,
                shared: a.shared,
                retarget: false,
                free_slot: true,
            },
            now,
        )
        .await?;
        let after = counts(&mut *self.0).await?;
        Ok((into.to_string(), count_delta(&before, &after)))
    }

    async fn tasks_asking_for(&mut self, host: &str) -> StoreResult<Vec<HostTask>> {
        let tasks = super::hosts::tasks_asking_for(&mut *self.0, host).await?;
        Ok(tasks
            .into_iter()
            .map(|(id, harness, projects)| HostTask {
                id: id.to_string(),
                harness,
                projects: projects.iter().map(uuid::Uuid::to_string).collect(),
            })
            .collect())
    }

    async fn token_aliases(&mut self, token: &str) -> StoreResult<Vec<(String, String)>> {
        let token = uuid::Uuid::parse_str(token)
            .map_err(|e| ArchiveFault::Invalid(format!("token {token:?}: {e}")))?;
        Ok(sqlx::query_as(
            "SELECT host, to_host FROM host_aliases WHERE token_id = $1 ORDER BY host",
        )
        .bind(token)
        .fetch_all(&mut *self.0)
        .await?)
    }

    async fn set_token_alias(
        &mut self,
        token: &str,
        host: &str,
        to: Option<&str>,
    ) -> StoreResult<()> {
        let token = uuid::Uuid::parse_str(token)
            .map_err(|e| ArchiveFault::Invalid(format!("token {token:?}: {e}")))?;
        match to {
            Some(to) => {
                sqlx::query(
                    "UPDATE host_aliases SET to_host = $1 WHERE token_id = $2 AND host = $3",
                )
                .bind(to)
                .bind(token)
                .bind(host)
                .execute(&mut *self.0)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM host_aliases WHERE token_id = $1 AND host = $2")
                    .bind(token)
                    .bind(host)
                    .execute(&mut *self.0)
                    .await?;
            }
        }
        Ok(())
    }

    async fn retarget_task_host(&mut self, task: &str, from: &str, to: &str) -> StoreResult<()> {
        let task = uuid::Uuid::parse_str(task)
            .map_err(|e| ArchiveFault::Invalid(format!("task {task:?}: {e}")))?;
        let scope = super::hosts::EligibleScope::Task(task);
        super::hosts::retarget_eligible_host(&mut *self.0, from, to, scope).await
    }

    async fn agent_tokens(&mut self, agent: &str) -> StoreResult<Vec<String>> {
        let agent = uuid::Uuid::parse_str(agent)
            .map_err(|e| ArchiveFault::Invalid(format!("agents.id {agent:?}: {e}")))?;
        let tokens: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT token_id FROM sessions WHERE agent_id = $1 ORDER BY token_id",
        )
        .bind(agent)
        .fetch_all(&mut *self.0)
        .await?;
        Ok(tokens.iter().map(uuid::Uuid::to_string).collect())
    }

    async fn fold_agent(
        &mut self,
        from: &str,
        into: &str,
        now: OffsetDateTime,
    ) -> StoreResult<(u64, u64)> {
        let id = |s: &str| {
            uuid::Uuid::parse_str(s)
                .map_err(|e| StoreError::from(ArchiveFault::Invalid(format!("agent {s:?}: {e}"))))
        };
        let (from, into) = (id(from)?, id(into)?);
        let receipts = "SELECT COUNT(*)::int8 FROM message_recipients";
        let cursors = "SELECT COUNT(*)::int8 FROM agent_cursors";
        let r0: i64 = sqlx::query_scalar(receipts).fetch_one(&mut *self.0).await?;
        let c0: i64 = sqlx::query_scalar(cursors).fetch_one(&mut *self.0).await?;
        // As a host rename: both agents' due mail becomes receipts, then the fold.
        super::common::materialize_for(&mut *self.0, Some(from)).await?;
        super::common::materialize_for(&mut *self.0, Some(into)).await?;
        super::hosts::fold_agent(&mut *self.0, from, into, now).await?;
        let r1: i64 = sqlx::query_scalar(receipts).fetch_one(&mut *self.0).await?;
        let c1: i64 = sqlx::query_scalar(cursors).fetch_one(&mut *self.0).await?;
        Ok(((r1 - r0).max(0) as u64, (c0 - c1).max(0) as u64))
    }

    async fn replace(
        &mut self,
        table: &'static str,
        col: &'static str,
        ty: Col,
        from: &str,
        to: &str,
    ) -> StoreResult<()> {
        let values = replace_values(from, to);
        let c = cast(ty);
        let q = sqlx::query(AssertSqlSafe(format!(
            "UPDATE \"{table}\" SET \"{col}\" = $1::{c} WHERE \"{col}\" = $2::{c}"
        )));
        let q = bind(q, &values, table, "to", ty)?;
        let q = bind(q, &values, table, "from", ty)?;
        if let Err(e) = q.execute(&mut *self.0).await {
            return Err(ArchiveFault::Invalid(format!("relinking {table}.{col}: {e}")).into());
        }
        Ok(())
    }

    async fn max_of(&mut self, table: &'static str, col: &'static str) -> StoreResult<i64> {
        // Row-level security shows only this scope's rows, but the identity sequence is
        // database-wide: its last value covers every scope's numbers. `lock_for_import` holds
        // every exported table, so no scope can draw a number while this reads it.
        Ok(sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT GREATEST(COALESCE(MAX(\"{col}\"), 0),
                             COALESCE(pg_sequence_last_value(
                                 pg_get_serial_sequence('{table}', '{col}')::regclass), 0))::int8
               FROM \"{table}\""
        )))
        .fetch_one(&mut *self.0)
        .await?)
    }
}

/// Inserts one row as it stands; deferred self-references go in as NULL and are collected.
async fn insert_row(
    c: &mut PgConnection,
    sql: &mut HashMap<&'static str, String>,
    deferred: &mut Deferred,
    name: &'static str,
    spec: &'static Exported,
    row: &ArchiveRow,
) -> StoreResult<()> {
    let text = sql.entry(name).or_insert_with(|| insert_sql(name, spec));
    let mut q = sqlx::query(AssertSqlSafe(text.clone()));
    for (col, ty) in spec.columns {
        if spec.deferred.contains(col) {
            if let Some(target) = field_uuid(row, name, col)? {
                let id = field_uuid(row, name, spec.key[0])?.ok_or_else(|| {
                    ArchiveFault::Invalid(format!("{name}: a row without {}", spec.key[0]))
                })?;
                deferred.updates.push((name, spec.key[0], id, col, target));
            }
            q = q.bind(None::<uuid::Uuid>);
            continue;
        }
        q = bind(q, row, name, col, *ty)?;
    }
    if let Err(e) = q.execute(&mut *c).await {
        return Err(insert_fault(name, spec, row, &e).into());
    }
    // Rows carry no `scope_id`: scoped tables take the transaction's (the column default).
    // `tokens` is server-level: an imported token gets its key and a grant of this scope.
    if name == "tokens" {
        let id = field_uuid(row, name, "id")?
            .ok_or_else(|| ArchiveFault::Invalid("tokens: a row without id".into()))?;
        let hash = field_str(row, name, "hash")?
            .ok_or_else(|| ArchiveFault::Invalid("tokens: a row without hash".into()))?;
        let created = field_ts(row, name, "created_at")?
            .ok_or_else(|| ArchiveFault::Invalid("tokens: a row without created_at".into()))?;
        super::common::write_token_scope(c, id, hash, is_null(row, "revoked_at"), created).await?;
    }
    Ok(())
}

async fn counts(c: &mut PgConnection) -> StoreResult<BTreeMap<String, u64>> {
    let mut out = BTreeMap::new();
    for (table, _) in exported_tables() {
        let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COUNT(*)::int8 FROM \"{table}\" WHERE {}",
            export_pred(table)
        )))
        .fetch_one(&mut *c)
        .await?;
        out.insert(table.to_string(), n.max(0) as u64);
    }
    Ok(out)
}

/// The archive-import lock, a two-key advisory lock whose class differs from the per-scope
/// classes (`MERGE_LOCK`, `TASK_LOCK`, the settings lock): concurrent imports queue behind
/// each other, whatever their scope.
const IMPORT_LOCK: (i32, i32) = (0x6178_6c5f, 0x696d_7074); // "axl_", "impt"

/// Serialises an import with every other write, before its emptiness check:
/// 1. `IMPORT_LOCK`, so a second import waits for the first to commit, then finds the target
///    not empty;
/// 2. `MERGE_LOCK` exclusive, which waits out (and then blocks) every write transaction, as
///    they all take it shared first;
/// 3. every exported table and the outbox `IN EXCLUSIVE MODE`, which also blocks the
///    single-statement writes that take no advisory lock, while reads go on.
///
/// The check that follows runs in the same transaction under READ COMMITTED, so it sees every
/// write that committed before the locks, and no write can commit after it until the import
/// does: a racing write lands either before the import (which is then refused) or after it.
/// A merge holds the same locks, so the target rows it matches cannot change under it.
async fn lock_for_import(c: &mut PgConnection) -> StoreResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(IMPORT_LOCK.0)
        .bind(IMPORT_LOCK.1)
        .execute(&mut *c)
        .await?;
    super::common::scope_lock(c, super::common::MERGE_LOCK).await?;
    let tables: Vec<String> = exported_tables()
        .map(|(t, _)| format!("\"{t}\""))
        .chain(std::iter::once("outbox".to_string()))
        .collect();
    sqlx::query(AssertSqlSafe(format!(
        "LOCK TABLE {} IN EXCLUSIVE MODE",
        tables.join(", ")
    )))
    .execute(&mut *c)
    .await?;
    Ok(())
}

async fn migrations(c: &mut PgConnection) -> StoreResult<Vec<i64>> {
    Ok(
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
            .fetch_all(&mut *c)
            .await?,
    )
}

impl PostgresStore {
    pub(super) async fn sqlite_backup_into(&self, _dest: &std::path::Path) -> StoreResult<()> {
        Err(StoreError::Unsupported(crate::store::BACKUP_USE_PG_DUMP))
    }

    pub(super) async fn archive_schema(&self) -> StoreResult<ArchiveSchema> {
        let mut c = self.db.read().await?;
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT c.table_name::text, c.column_name::text
               FROM information_schema.columns c
               JOIN information_schema.tables t
                 ON t.table_schema = c.table_schema AND t.table_name = c.table_name
              WHERE c.table_schema = current_schema() AND t.table_type = 'BASE TABLE'
              ORDER BY c.table_name, c.ordinal_position",
        )
        .fetch_all(&mut *c)
        .await?;
        let mut tables: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (table, col) in rows {
            tables.entry(table).or_default().push(col);
        }
        Ok(ArchiveSchema {
            migrations: migrations(&mut c).await?,
            tables,
        })
    }

    pub(super) async fn archive_counts(&self) -> StoreResult<BTreeMap<String, u64>> {
        let mut c = self.db.read().await?;
        counts(&mut c).await
    }

    pub(super) async fn archive_export(&self, sink: &mut dyn ArchiveSink) -> StoreResult<()> {
        // One snapshot for the counts and every row.
        let mut tx = self.db.snapshot().await?;
        let snapshot = ArchiveSnapshot {
            counts: counts(&mut tx).await?,
            migrations: migrations(&mut tx).await?,
            outbox_seq: sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0)::int8 FROM outbox")
                .fetch_one(&mut *tx)
                .await?,
            scope: sqlx::query_as::<_, (String, String)>(
                "SELECT id::text, name FROM scopes WHERE id = axl_current_scope()",
            )
            .fetch_optional(&mut *tx)
            .await?
            .map(|(id, name)| ArchiveScope { id, name }),
        };
        sink.begin(&snapshot).await?;
        for (table, spec) in exported_tables() {
            let mut rows = sqlx::query(AssertSqlSafe(select_sql(table, spec))).fetch(&mut *tx);
            while let Some(row) = rows.try_next().await? {
                sink.row(table, row_to_record(table, spec.columns, &row)?)
                    .await?;
            }
        }
        tx.rollback().await?;
        Ok(())
    }

    pub(super) async fn archive_import(
        &self,
        plan: &ImportPlan,
        source: &mut dyn ArchiveSource,
    ) -> StoreResult<ImportOutcome> {
        let mut tx = self.db.write().await?;
        lock_for_import(&mut tx).await?;
        let before = counts(&mut tx).await?;
        if plan.require_empty && plan.merge.is_none() {
            let blocking = blocking_rows(&before);
            if !blocking.is_empty() {
                tx.rollback().await?;
                return Ok(ImportOutcome::NotEmpty(blocking));
            }
        }
        let mut merger = match plan.merge {
            Some(opts) => Some(Merger::start(&mut MergeConn(&mut tx), opts).await?),
            None => None,
        };
        // A plain import moves the sequence numbers past every scope's too (a merge does it
        // in `Merger::row`): the identities are database-wide.
        let plain_shift = match merger {
            Some(_) => SeqShift::default(),
            None => SeqShift::read(&mut MergeConn(&mut tx)).await?,
        };
        let mut inserted: BTreeMap<String, u64> =
            exported_tables().map(|(t, _)| (t.to_string(), 0)).collect();
        let mut sql: HashMap<&'static str, String> = HashMap::new();
        let mut deferred = Deferred::default();
        let mut position = None;
        while let Some((table, mut row)) = source.next_row().await? {
            let (pos, name, spec) = check_order(&table, position)?;
            position = Some(pos);
            adjust_on_import(name, &mut row);
            if let Some(extra) = row
                .keys()
                .find(|k| !spec.columns.iter().any(|(c, _)| c == k))
            {
                return Err(
                    ArchiveFault::Invalid(format!("{name}: unknown column {extra:?}")).into(),
                );
            }
            if plain_shift != SeqShift::default() {
                plain_shift.apply(name, &mut row)?;
            }
            if let Some(m) = merger.as_mut()
                && m.row(&mut MergeConn(&mut tx), name, spec, &mut row).await? == Step::Skip
            {
                continue;
            }
            insert_row(&mut tx, &mut sql, &mut deferred, name, spec, &row).await?;
            *inserted.entry(name.to_string()).or_default() += 1;
        }
        for (table, key, id, col, target) in &deferred.updates {
            // A reference to a row that folded points at the target's row.
            let target = merger.as_ref().map_or(*target, |m| m.resolve(*target));
            let res = sqlx::query(AssertSqlSafe(format!(
                "UPDATE \"{table}\" SET \"{col}\" = $1 WHERE \"{key}\" = $2"
            )))
            .bind(target)
            .bind(*id)
            .execute(&mut *tx)
            .await;
            if let Err(e) = res {
                return Err(
                    ArchiveFault::Invalid(format!("{table} {key}={id}: {col}: {e}")).into(),
                );
            }
        }
        // Remaps decided after a referencing row went in (`task_stages.signal_id`) reach it.
        if let Some(m) = merger.as_mut() {
            m.relink(&mut MergeConn(&mut tx)).await?;
            // Collapsed cursors deliver every contributor's pending mail, now that it is all in.
            m.settle_cursors(&mut MergeConn(&mut tx)).await?;
            // Imported agents the target knows under its machine's current name take that name.
            m.settle_hosts(&mut MergeConn(&mut tx)).await?;
        }
        // Imported task-source effects are enqueued here, not by the legacy mirror trigger.
        sqlx::query("INSERT INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) SELECT e.scope_id,e.id,'task_source.' || e.kind,e.effect_key,'task_source_effect:' || e.id::text,8,e.available_at,e.created_at,e.created_at FROM task_source_effects e WHERE e.scope_id = axl_current_scope() AND e.completed_at IS NULL ON CONFLICT DO NOTHING")
            .execute(&mut *tx)
            .await?;
        // `effects_queue` is local operational state and is deliberately not archived.
        // Recreate the scheduling rows for imported deferred wakes and reconnect the
        // domain rows before committing, so imported wakes remain dispatchable.
        sqlx::query("INSERT INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) SELECT p.scope_id,gen_random_uuid(),'pending_wake','session:' || p.session_id::text || ':task:' || COALESCE(p.task_id::text,'inbox'),'pending_wakes:' || p.session_id::text || ':' || COALESCE(p.task_id::text,'inbox'),8,p.at,p.at,p.at FROM pending_wakes p WHERE p.effect_id IS NULL ON CONFLICT (scope_id,kind,effect_key) DO UPDATE SET state='pending',attempts=0,max_attempts=EXCLUDED.max_attempts,next_attempt_at=EXCLUDED.next_attempt_at,lease_token=NULL,lease_until=NULL,last_error_class=NULL,updated_at=EXCLUDED.updated_at")
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE pending_wakes p SET effect_id=q.id FROM effects_queue q WHERE p.effect_id IS NULL AND q.scope_id=p.scope_id AND q.kind='pending_wake' AND q.effect_key='session:' || p.session_id::text || ':task:' || COALESCE(p.task_id::text,'inbox')")
            .execute(&mut *tx)
            .await?;
        // A merge's own rows (its settings decisions) go in last, numbered after every event,
        // before the identity counters move past them.
        let mut added: BTreeMap<String, u64> =
            exported_tables().map(|(t, _)| (t.to_string(), 0)).collect();
        let mut removed: BTreeMap<String, u64> = BTreeMap::new();
        let report = match merger {
            None => None,
            Some(m) => {
                let (events, report) = m.finish();
                // The receipts the merge materialised, plus its settings decisions below.
                added = report.added.clone();
                removed = report.removed.clone();
                let (name, spec) = setting_events_spec();
                for e in &events {
                    insert_row(&mut tx, &mut sql, &mut deferred, name, spec, e).await?;
                    *added.entry(name.to_string()).or_default() += 1;
                }
                Some(report)
            }
        };
        // Identity and serial counters move past the imported maximum, so new rows never
        // collide: `messages.seq`, `setting_events.seq`, and the outbox past the source's.
        // The sequences are database-wide but row-level security shows only this scope's
        // rows, so a counter never moves back: it keeps the higher of its own last value
        // (other scopes' rows) and this scope's maximum.
        // `setval` is not transactional, so a dry run (which rolls back) leaves them alone.
        if !plan.merge.is_some_and(|m| m.dry_run) {
            for (table, spec) in exported_tables() {
                if let Some(col) = spec.identity {
                    sqlx::query(AssertSqlSafe(format!(
                        "SELECT setval(s.seq, GREATEST(m.max, COALESCE(pg_sequence_last_value(s.seq), 0)))
                           FROM (SELECT pg_get_serial_sequence('{table}', '{col}')::regclass AS seq) s,
                                (SELECT MAX(\"{col}\") AS max FROM \"{table}\") m
                          WHERE m.max IS NOT NULL"
                    )))
                    .execute(&mut *tx)
                    .await?;
                }
            }
            sqlx::query(
                "SELECT setval(s.seq, m)
                   FROM (SELECT pg_get_serial_sequence('outbox', 'seq')::regclass AS seq) s,
                        LATERAL (SELECT GREATEST($1::int8, COALESCE(MAX(seq), 0),
                                                 COALESCE(pg_sequence_last_value(s.seq), 0)) AS m
                                   FROM outbox) x
                  WHERE m > 0",
            )
            .bind(plan.outbox_seq)
            .execute(&mut *tx)
            .await?;
        }
        // The counts are checked here, before COMMIT and under the import's locks, so what the
        // caller is told was imported is exactly what committed; anything the target writes
        // afterwards (its wake ticker, say) cannot make a finished move look failed.
        let written: BTreeMap<String, u64> = inserted
            .iter()
            .map(|(t, n)| {
                let (plus, minus) = (added.get(t).copied(), removed.get(t).copied());
                (
                    t.clone(),
                    (n + plus.unwrap_or(0)).saturating_sub(minus.unwrap_or(0)),
                )
            })
            .collect();
        // The rollups are derived, never exported: recomputed from the rows as they now stand
        // (the import already holds `MERGE_LOCK` exclusively, so no writer holds a rollup lock).
        super::rollup::lock_rollup(&mut tx, crate::store::rollup::RollupDomain::Usage).await?;
        super::rollup::rebuild_usage(&mut tx, None, time::OffsetDateTime::now_utc()).await?;
        super::rollup::lock_rollup(&mut tx, crate::store::rollup::RollupDomain::TaskFlow).await?;
        super::task_flow::rebuild_task_flow(&mut tx, None, time::OffsetDateTime::now_utc()).await?;
        super::rollup::lock_rollup(&mut tx, crate::store::rollup::RollupDomain::CiEpisodes).await?;
        super::ci_episodes::rebuild_ci_episodes(&mut tx, None, time::OffsetDateTime::now_utc())
            .await?;
        verify_counts(&before, &written, &counts(&mut tx).await?)?;
        let Some(mut report) = report else {
            tx.commit().await.map_err(StoreError::from)?;
            return Ok(ImportOutcome::Imported(inserted));
        };
        report.imported = inserted;
        report.added = added;
        if report.dry_run {
            tx.rollback().await?;
        } else {
            tx.commit().await.map_err(StoreError::from)?;
        }
        Ok(ImportOutcome::Merged(report))
    }
}
