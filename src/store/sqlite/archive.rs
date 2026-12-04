//! The `archive` area on SQLite: the schema report, counts, a snapshot export and a
//! one-transaction import, fresh or merging (see `store::archive`).

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use futures_util::TryStreamExt;
use sqlx::query::Query;
use sqlx::sqlite::{SqliteArguments, SqliteRow};
use sqlx::{AssertSqlSafe, Row, Sqlite, SqliteConnection};

use super::SqliteStore;
use crate::store::archive::{
    AgentMove, ArchiveFault, ArchiveRow, ArchiveSchema, ArchiveScope, ArchiveSink, ArchiveSnapshot,
    ArchiveSource, Col, Deferred, Exported, HostTask, ImportOutcome, ImportPlan, MergeDb, Merger,
    Step, adjust_on_import, blocking_rows, check_order, count_delta, exported_tables, field_bool,
    field_f64, field_i64, field_json, field_str, field_ts, field_uuid, insert_fault, is_null,
    is_scoped, json_value, replace_values, setting_events_spec, ts_text, verify_counts,
};
use crate::store::{StoreError, StoreResult};

type Cols<'c> = &'c [(&'static str, Col)];

fn quoted(cols: Cols<'_>) -> String {
    cols.iter()
        .map(|(c, _)| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

fn select_sql(table: &str, spec: &Exported) -> String {
    format!(
        "SELECT {} FROM \"{table}\" ORDER BY {}",
        quoted(spec.columns),
        spec.order_by
    )
}

/// The insert of one exported row. Rows carry no `scope_id`: a scoped table's takes the
/// target handle's scope, bound as `?1`; `tokens` is server-level.
fn insert_sql(table: &str, spec: &Exported) -> String {
    let first = if is_scoped(table) { 2 } else { 1 };
    let marks = (first..first + spec.columns.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    if is_scoped(table) {
        format!(
            "INSERT INTO \"{table}\" (scope_id, {}) VALUES (?1, {marks})",
            quoted(spec.columns)
        )
    } else {
        format!(
            "INSERT INTO \"{table}\" ({}) VALUES ({marks})",
            quoted(spec.columns)
        )
    }
}

fn row_to_record(table: &str, cols: Cols<'_>, row: &SqliteRow) -> StoreResult<ArchiveRow> {
    use serde_json::Value;
    let mut out = ArchiveRow::new();
    for (i, (col, ty)) in cols.iter().enumerate() {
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

/// Binds `row[col]` as a `ty` value, the way SQLite stores it.
fn bind<'q>(
    q: Query<'q, Sqlite, SqliteArguments>,
    row: &ArchiveRow,
    table: &str,
    col: &str,
    ty: Col,
) -> Result<Query<'q, Sqlite, SqliteArguments>, ArchiveFault> {
    Ok(match ty {
        Col::Uuid => q.bind(field_uuid(row, table, col)?.map(|u| u.to_string())),
        Col::Text => q.bind(field_str(row, table, col)?.map(str::to_string)),
        Col::Ts => q.bind(field_ts(row, table, col)?.map(ts_text)),
        Col::Int => q.bind(field_i64(row, table, col)?),
        Col::Float => q.bind(field_f64(row, table, col)?),
        Col::Bool => q.bind(field_bool(row, table, col)?),
        Col::Json => q.bind(field_json(row, col)),
    })
}

/// A merge's queries, on the import's transaction.
struct MergeConn<'a>(&'a mut SqliteConnection, &'a str);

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
        let op = if nulls_match { "IS" } else { "=" };
        let filter: Vec<String> = by.iter().map(|(c, _)| format!("\"{c}\" {op} ?")).collect();
        let order = if order_by.is_empty() {
            String::new()
        } else {
            format!(" ORDER BY {order_by}")
        };
        let sql = format!(
            "SELECT {} FROM \"{table}\" WHERE {}{order} LIMIT 1",
            quoted(cols),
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
        let sets: Vec<String> = set.iter().map(|(c, _)| format!("\"{c}\" = ?")).collect();
        let filter: Vec<String> = by.iter().map(|(c, _)| format!("\"{c}\" IS ?")).collect();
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
        let count = "SELECT COUNT(*) FROM message_recipients";
        let before: i64 = sqlx::query_scalar(count).fetch_one(&mut *self.0).await?;
        super::common::materialize_for(&mut *self.0, Some(agent)).await?;
        let after: i64 = sqlx::query_scalar(count).fetch_one(&mut *self.0).await?;
        Ok((after - before).max(0) as u64)
    }

    async fn live_agents_of(&mut self, token: &str, host: &str) -> StoreResult<Vec<ArchiveRow>> {
        let cols: &[(&str, Col)] = &[
            ("id", Col::Uuid),
            ("project_id", Col::Uuid),
            ("host", Col::Text),
            ("harness", Col::Text),
        ];
        let rows = sqlx::query(
            "SELECT DISTINCT a.id, a.project_id, a.host, a.harness
               FROM agents a JOIN sessions s ON s.agent_id = a.id
              WHERE s.token_id = ? AND a.host = ? AND a.merged_into IS NULL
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
        now: time::OffsetDateTime,
    ) -> StoreResult<(String, BTreeMap<String, i64>)> {
        let tokens = serde_json::to_string(&a.tokens)
            .map_err(|e| StoreError::Corrupt(format!("token list: {e}")))?;
        let before = counts(&mut *self.0).await?;
        let into = super::hosts::rename_agent(
            &mut *self.0,
            self.1,
            super::hosts::RenameAgent {
                from: &a.from,
                project: a.project.as_deref(),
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
        Ok((into, count_delta(&before, &after)))
    }

    async fn tasks_asking_for(&mut self, host: &str) -> StoreResult<Vec<HostTask>> {
        let tasks = super::hosts::tasks_asking_for(&mut *self.0, host).await?;
        Ok(tasks
            .into_iter()
            .map(|(id, harness, projects)| HostTask {
                id,
                harness,
                projects,
            })
            .collect())
    }

    async fn token_aliases(&mut self, token: &str) -> StoreResult<Vec<(String, String)>> {
        Ok(sqlx::query_as(
            "SELECT host, to_host FROM host_aliases WHERE token_id = ? ORDER BY host",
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
        match to {
            Some(to) => {
                sqlx::query("UPDATE host_aliases SET to_host = ? WHERE token_id = ? AND host = ?")
                    .bind(to)
                    .bind(token)
                    .bind(host)
                    .execute(&mut *self.0)
                    .await?;
            }
            None => {
                sqlx::query("DELETE FROM host_aliases WHERE token_id = ? AND host = ?")
                    .bind(token)
                    .bind(host)
                    .execute(&mut *self.0)
                    .await?;
            }
        }
        Ok(())
    }

    async fn retarget_task_host(&mut self, task: &str, from: &str, to: &str) -> StoreResult<()> {
        let scope = super::hosts::EligibleScope::Task(task);
        super::hosts::retarget_eligible_host(&mut *self.0, from, to, scope).await
    }

    async fn agent_tokens(&mut self, agent: &str) -> StoreResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT token_id FROM sessions WHERE agent_id = ? ORDER BY token_id",
        )
        .bind(agent)
        .fetch_all(&mut *self.0)
        .await?)
    }

    async fn fold_agent(
        &mut self,
        from: &str,
        into: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<(u64, u64)> {
        let count = |t: &'static str| format!("SELECT COUNT(*) FROM \"{t}\"");
        let receipts = count("message_recipients");
        let cursors = count("agent_cursors");
        let r0: i64 = sqlx::query_scalar(AssertSqlSafe(receipts.clone()))
            .fetch_one(&mut *self.0)
            .await?;
        let c0: i64 = sqlx::query_scalar(AssertSqlSafe(cursors.clone()))
            .fetch_one(&mut *self.0)
            .await?;
        // As a host rename: both agents' due mail becomes receipts, then the fold.
        super::common::materialize_for(&mut *self.0, Some(from)).await?;
        super::common::materialize_for(&mut *self.0, Some(into)).await?;
        super::hosts::fold_agent(&mut *self.0, from, into, now).await?;
        let r1: i64 = sqlx::query_scalar(AssertSqlSafe(receipts))
            .fetch_one(&mut *self.0)
            .await?;
        let c1: i64 = sqlx::query_scalar(AssertSqlSafe(cursors))
            .fetch_one(&mut *self.0)
            .await?;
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
        let q = sqlx::query(AssertSqlSafe(format!(
            "UPDATE \"{table}\" SET \"{col}\" = ? WHERE \"{col}\" = ?"
        )));
        let q = bind(q, &values, table, "to", ty)?;
        let q = bind(q, &values, table, "from", ty)?;
        if let Err(e) = q.execute(&mut *self.0).await {
            return Err(ArchiveFault::Invalid(format!("relinking {table}.{col}: {e}")).into());
        }
        Ok(())
    }

    async fn max_of(&mut self, table: &'static str, col: &'static str) -> StoreResult<i64> {
        Ok(sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COALESCE(MAX(\"{col}\"), 0) FROM \"{table}\""
        )))
        .fetch_one(&mut *self.0)
        .await?)
    }
}

/// Inserts one row as it stands; deferred self-references go in as NULL and are collected.
/// An imported token gets its key and a grant of the target scope.
async fn insert_row(
    c: &mut SqliteConnection,
    in_scope: &str,
    sql: &mut HashMap<&'static str, String>,
    deferred: &mut Deferred,
    name: &'static str,
    spec: &'static Exported,
    row: &ArchiveRow,
) -> StoreResult<()> {
    let text = sql.entry(name).or_insert_with(|| insert_sql(name, spec));
    let mut q = sqlx::query(AssertSqlSafe(text.clone()));
    if is_scoped(name) {
        q = q.bind(in_scope.to_string());
    }
    for (col, ty) in spec.columns {
        if spec.deferred.contains(col) {
            if let Some(target) = field_uuid(row, name, col)? {
                let id = field_uuid(row, name, spec.key[0])?.ok_or_else(|| {
                    ArchiveFault::Invalid(format!("{name}: a row without {}", spec.key[0]))
                })?;
                deferred.updates.push((name, spec.key[0], id, col, target));
            }
            q = q.bind(None::<String>);
            continue;
        }
        q = bind(q, row, name, col, *ty)?;
    }
    if let Err(e) = q.execute(&mut *c).await {
        return Err(insert_fault(name, spec, row, &e).into());
    }
    if name == "tokens" {
        let id = field_uuid(row, name, "id")?
            .ok_or_else(|| ArchiveFault::Invalid("tokens: a row without id".into()))?;
        let hash = field_str(row, name, "hash")?
            .ok_or_else(|| ArchiveFault::Invalid("tokens: a row without hash".into()))?;
        let revoked = !is_null(row, "revoked_at");
        let created = field_ts(row, name, "created_at")?
            .ok_or_else(|| ArchiveFault::Invalid("tokens: a row without created_at".into()))?;
        super::common::write_token_scope(
            c,
            in_scope,
            &id.to_string(),
            hash,
            !revoked,
            &ts_text(created),
        )
        .await?;
    }
    Ok(())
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
        let mut c = self.db.read().await?;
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
        let mut c = self.db.read().await?;
        counts(&mut c).await
    }

    pub(super) async fn archive_export(&self, sink: &mut dyn ArchiveSink) -> StoreResult<()> {
        // A deferred transaction: its first read fixes the snapshot (WAL), so the counts and
        // every row come from one point in time.
        let mut tx = self.db.snapshot().await?;
        let snapshot = ArchiveSnapshot {
            counts: counts(&mut tx).await?,
            migrations: migrations(&mut tx).await?,
            outbox_seq: sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM outbox")
                .fetch_one(&mut *tx)
                .await?,
            scope: sqlx::query_as::<_, (String, String)>(
                "SELECT id, name FROM scopes /* unscoped: the scopes */ WHERE id = ?1",
            )
            .bind(self.db.scope())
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
        // `BEGIN IMMEDIATE` takes the database's one write lock before the emptiness check, so
        // the check and every insert run with no other writer (or import) in between: a
        // racing write lands before the import (which is then refused) or after it. A merge
        // (and its dry run) holds it too, so what it reads of the target cannot change under it.
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let before = counts(&mut tx).await?;
        if plan.require_empty && plan.merge.is_none() {
            let blocking = blocking_rows(&before);
            if !blocking.is_empty() {
                tx.rollback().await?;
                return Ok(ImportOutcome::NotEmpty(blocking));
            }
        }
        let mut merger = match plan.merge {
            Some(opts) => Some(Merger::start(&mut MergeConn(&mut tx, in_scope), opts).await?),
            None => None,
        };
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
            if let Some(m) = merger.as_mut()
                && m.row(&mut MergeConn(&mut tx, in_scope), name, spec, &mut row)
                    .await?
                    == Step::Skip
            {
                continue;
            }
            insert_row(&mut tx, in_scope, &mut sql, &mut deferred, name, spec, &row).await?;
            *inserted.entry(name.to_string()).or_default() += 1;
        }
        for (table, key, id, col, target) in &deferred.updates {
            // A reference to a row that folded points at the target's row.
            let target = merger.as_ref().map_or(*target, |m| m.resolve(*target));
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
        // Remaps decided after a referencing row went in (`task_stages.signal_id`) reach it.
        if let Some(m) = merger.as_mut() {
            m.relink(&mut MergeConn(&mut tx, in_scope)).await?;
            // Collapsed cursors deliver every contributor's pending mail, now that it is all in.
            m.settle_cursors(&mut MergeConn(&mut tx, in_scope)).await?;
            // Imported agents the target knows under its machine's current name take that name.
            m.settle_hosts(&mut MergeConn(&mut tx, in_scope)).await?;
        }
        // A merge's own rows (its settings decisions) go in last, numbered after every event.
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
                    insert_row(&mut tx, in_scope, &mut sql, &mut deferred, name, spec, e).await?;
                    *added.entry(name.to_string()).or_default() += 1;
                }
                Some(report)
            }
        };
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
