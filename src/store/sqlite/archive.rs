//! The `archive` area on SQLite: the schema report, counts, a snapshot export and a
//! one-transaction import (see `store::archive`).

use std::collections::{BTreeMap, HashMap};

use futures_util::TryStreamExt;
use sqlx::sqlite::SqliteRow;
use sqlx::{AssertSqlSafe, Row, SqliteConnection};

use super::SqliteStore;
use super::common::BEGIN_WRITE;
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
        .map(|(c, _)| format!("\"{c}\""))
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
    let marks = vec!["?"; spec.columns.len()].join(", ");
    format!(
        "INSERT INTO \"{table}\" ({}) VALUES ({marks})",
        cols.join(", ")
    )
}

fn row_to_record(table: &str, spec: &Exported, row: &SqliteRow) -> StoreResult<ArchiveRow> {
    use serde_json::Value;
    let mut out = ArchiveRow::new();
    for (i, (col, ty)) in spec.columns.iter().enumerate() {
        let v = match ty {
            Col::Uuid | Col::Text => row
                .try_get::<Option<String>, _>(i)?
                .map_or(Value::Null, Value::String),
            Col::Ts => match row.try_get::<Option<String>, _>(i)? {
                None => Value::Null,
                Some(s) => Value::String(ts_text(super::common::ts::dec(&s)?)),
            },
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

async fn counts(c: &mut SqliteConnection) -> StoreResult<BTreeMap<String, u64>> {
    let mut out = BTreeMap::new();
    for (table, _) in exported_tables() {
        let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT COUNT(*) FROM \"{table}\"")))
            .fetch_one(&mut *c)
            .await?;
        out.insert(table.to_string(), n.max(0) as u64);
    }
    Ok(out)
}

async fn migrations(c: &mut SqliteConnection) -> StoreResult<Vec<i64>> {
    Ok(
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
            .fetch_all(&mut *c)
            .await?,
    )
}

impl SqliteStore {
    pub(super) async fn archive_schema(&self) -> StoreResult<ArchiveSchema> {
        let mut c = self.pool.acquire().await?;
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .fetch_all(&mut *c)
                .await?;
        let mut tables = BTreeMap::new();
        for name in names {
            let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
                .bind(&name)
                .fetch_all(&mut *c)
                .await?;
            tables.insert(name, cols);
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
        // A deferred transaction: its first read fixes the snapshot (WAL), so the counts and
        // every row come from one point in time.
        let mut tx = self.pool.begin().await?;
        let snapshot = ArchiveSnapshot {
            counts: counts(&mut tx).await?,
            migrations: migrations(&mut tx).await?,
            outbox_seq: sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM outbox")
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
        // `BEGIN IMMEDIATE` takes the database's one write lock before the emptiness check, so
        // the check and every insert run with no other writer (or import) in between: a
        // racing write lands before the import (which is then refused) or after it.
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
                    q = q.bind(None::<String>);
                    continue;
                }
                q = match ty {
                    Col::Uuid => q.bind(field_uuid(&row, name, col)?.map(|u| u.to_string())),
                    Col::Text => q.bind(field_str(&row, name, col)?.map(str::to_string)),
                    Col::Ts => q.bind(field_ts(&row, name, col)?.map(ts_text)),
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
                "UPDATE \"{table}\" SET \"{col}\" = ? WHERE \"{key}\" = ?"
            )))
            .bind(target.to_string())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await;
            if let Err(e) = res {
                return Err(
                    ArchiveFault::Invalid(format!("{table} {key}={id}: {col}: {e}")).into(),
                );
            }
        }
        // Explicit `seq` inserts already moved the AUTOINCREMENT counters of `messages` and
        // `setting_events`; the outbox's moves past the source's highest seq.
        if plan.outbox_seq > 0 {
            let moved =
                sqlx::query("UPDATE sqlite_sequence SET seq = MAX(seq, ?) WHERE name = 'outbox'")
                    .bind(plan.outbox_seq)
                    .execute(&mut *tx)
                    .await?;
            if moved.rows_affected() == 0 {
                sqlx::query("INSERT INTO sqlite_sequence (name, seq) VALUES ('outbox', ?)")
                    .bind(plan.outbox_seq)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        // The counts are checked here, before COMMIT and under the import's locks, so what the
        // caller is told was imported is exactly what committed; anything the target writes
        // afterwards (its wake ticker, say) cannot make a finished move look failed.
        verify_counts(&before, &inserted, &counts(&mut tx).await?)?;
        tx.commit().await.map_err(StoreError::from)?;
        Ok(ImportOutcome::Imported(inserted))
    }
}
