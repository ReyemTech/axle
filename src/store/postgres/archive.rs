//! The `archive` area on Postgres: the schema report, counts, a repeatable-read snapshot
//! export and a one-transaction import (see `store::archive`).

use std::collections::{BTreeMap, HashMap};

use futures_util::TryStreamExt;
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, PgConnection, Row};
use time::OffsetDateTime;

use super::PostgresStore;
use crate::store::archive::{
    ArchiveFault, ArchiveRow, ArchiveSchema, ArchiveSink, ArchiveSnapshot, ArchiveSource, Col,
    Deferred, Exported, ImportOutcome, ImportPlan, adjust_on_import, blocking_rows, check_order,
    exported_tables, field_bool, field_f64, field_i64, field_json, field_str, field_ts, field_uuid,
    insert_fault, json_value, ts_text, verify_counts,
};
use crate::store::{StoreError, StoreResult};

fn select_sql(table: &str, spec: &Exported) -> String {
    let cols: Vec<String> = spec
        .columns
        .iter()
        .map(|(c, ty)| match ty {
            Col::Int => format!("\"{c}\"::int8 AS \"{c}\""),
            Col::Float => format!("\"{c}\"::float8 AS \"{c}\""),
            Col::Json => format!("\"{c}\"::text AS \"{c}\""),
            _ => format!("\"{c}\""),
        })
        .collect();
    format!(
        "SELECT {} FROM \"{table}\" ORDER BY {}",
        cols.join(", "),
        spec.order_by
    )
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
        .map(|(i, (_, ty))| {
            let cast = match ty {
                Col::Uuid => "uuid",
                Col::Text => "text",
                Col::Ts => "timestamptz",
                Col::Int => "int8",
                Col::Float => "float8",
                Col::Bool => "bool",
                Col::Json => "jsonb",
            };
            format!("${}::{cast}", i + 1)
        })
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

fn row_to_record(table: &str, spec: &Exported, row: &PgRow) -> StoreResult<ArchiveRow> {
    use serde_json::Value;
    let mut out = ArchiveRow::new();
    for (i, (col, ty)) in spec.columns.iter().enumerate() {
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

async fn counts(c: &mut PgConnection) -> StoreResult<BTreeMap<String, u64>> {
    let mut out = BTreeMap::new();
    for (table, _) in exported_tables() {
        let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COUNT(*)::int8 FROM \"{table}\""
        )))
        .fetch_one(&mut *c)
        .await?;
        out.insert(table.to_string(), n.max(0) as u64);
    }
    Ok(out)
}

/// The archive-import lock, a two-key advisory lock (its own class, apart from the one-key
/// `MERGE_LOCK` / `TASK_LOCK` space): concurrent imports queue behind each other.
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
async fn lock_for_import(c: &mut PgConnection) -> StoreResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(IMPORT_LOCK.0)
        .bind(IMPORT_LOCK.1)
        .execute(&mut *c)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(super::common::MERGE_LOCK)
        .execute(&mut *c)
        .await?;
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
    pub(super) async fn archive_schema(&self) -> StoreResult<ArchiveSchema> {
        let mut c = self.pool.acquire().await?;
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
        let mut c = self.pool.acquire().await?;
        counts(&mut c).await
    }

    pub(super) async fn archive_export(&self, sink: &mut dyn ArchiveSink) -> StoreResult<()> {
        // One snapshot for the counts and every row.
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await?;
        let snapshot = ArchiveSnapshot {
            counts: counts(&mut tx).await?,
            migrations: migrations(&mut tx).await?,
            outbox_seq: sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0)::int8 FROM outbox")
                .fetch_one(&mut *tx)
                .await?,
        };
        sink.begin(&snapshot).await?;
        for (table, spec) in exported_tables() {
            let mut rows = sqlx::query(AssertSqlSafe(select_sql(table, spec))).fetch(&mut *tx);
            while let Some(row) = rows.try_next().await? {
                sink.row(table, row_to_record(table, spec, &row)?).await?;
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
        let mut tx = self.pool.begin().await?;
        lock_for_import(&mut tx).await?;
        let before = counts(&mut tx).await?;
        if plan.require_empty {
            let blocking = blocking_rows(&before);
            if !blocking.is_empty() {
                tx.rollback().await?;
                return Ok(ImportOutcome::NotEmpty(blocking));
            }
        }
        let mut inserted: BTreeMap<String, u64> =
            exported_tables().map(|(t, _)| (t.to_string(), 0)).collect();
        let mut sql: HashMap<&'static str, String> = HashMap::new();
        let mut deferred = Deferred::default();
        let mut position = None;
        while let Some((table, mut row)) = source.next_row().await? {
            let (pos, name, spec) = check_order(&table, position)?;
            position = Some(pos);
            if let Some(extra) = row
                .keys()
                .find(|k| !spec.columns.iter().any(|(c, _)| c == k))
            {
                return Err(
                    ArchiveFault::Invalid(format!("{name}: unknown column {extra:?}")).into(),
                );
            }
            adjust_on_import(name, &mut row);
            let text = sql.entry(name).or_insert_with(|| insert_sql(name, spec));
            let mut q = sqlx::query(AssertSqlSafe(text.clone()));
            for (col, ty) in spec.columns {
                if spec.deferred.contains(col) {
                    if let Some(target) = field_uuid(&row, name, col)? {
                        let id = field_uuid(&row, name, spec.key[0])?.ok_or_else(|| {
                            ArchiveFault::Invalid(format!("{name}: a row without {}", spec.key[0]))
                        })?;
                        deferred.updates.push((name, spec.key[0], id, col, target));
                    }
                    q = q.bind(None::<uuid::Uuid>);
                    continue;
                }
                q = match ty {
                    Col::Uuid => q.bind(field_uuid(&row, name, col)?),
                    Col::Text => q.bind(field_str(&row, name, col)?.map(str::to_string)),
                    Col::Ts => q.bind(field_ts(&row, name, col)?),
                    Col::Int => q.bind(field_i64(&row, name, col)?),
                    Col::Float => q.bind(field_f64(&row, name, col)?),
                    Col::Bool => q.bind(field_bool(&row, name, col)?),
                    Col::Json => q.bind(field_json(&row, col)),
                };
            }
            if let Err(e) = q.execute(&mut *tx).await {
                return Err(insert_fault(name, spec, &row, &e).into());
            }
            *inserted.entry(name.to_string()).or_default() += 1;
        }
        for (table, key, id, col, target) in &deferred.updates {
            let res = sqlx::query(AssertSqlSafe(format!(
                "UPDATE \"{table}\" SET \"{col}\" = $1 WHERE \"{key}\" = $2"
            )))
            .bind(*target)
            .bind(*id)
            .execute(&mut *tx)
            .await;
            if let Err(e) = res {
                return Err(
                    ArchiveFault::Invalid(format!("{table} {key}={id}: {col}: {e}")).into(),
                );
            }
        }
        // Identity and serial counters move past the imported maximum, so new rows never
        // collide: `messages.seq`, `setting_events.seq`, and the outbox past the source's.
        for (table, spec) in exported_tables() {
            if let Some(col) = spec.identity {
                sqlx::query(AssertSqlSafe(format!(
                    "SELECT setval(pg_get_serial_sequence('{table}', '{col}'), MAX(\"{col}\"))
                       FROM \"{table}\" HAVING MAX(\"{col}\") IS NOT NULL"
                )))
                .execute(&mut *tx)
                .await?;
            }
        }
        sqlx::query(
            "SELECT setval(pg_get_serial_sequence('outbox', 'seq'), m)
               FROM (SELECT GREATEST($1::int8, COALESCE(MAX(seq), 0)) AS m FROM outbox) x
              WHERE m > 0",
        )
        .bind(plan.outbox_seq)
        .execute(&mut *tx)
        .await?;
        // The counts are checked here, before COMMIT and under the import's locks, so what the
        // caller is told was imported is exactly what committed; anything the target writes
        // afterwards (its wake ticker, say) cannot make a finished move look failed.
        verify_counts(&before, &inserted, &counts(&mut tx).await?)?;
        tx.commit().await.map_err(StoreError::from)?;
        Ok(ImportOutcome::Imported(inserted))
    }
}
