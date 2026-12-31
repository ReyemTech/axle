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
    SeqShift, Step, adjust_on_import, blocking_rows, check_order, count_delta, exported_tables,
    field_bool, field_f64, field_i64, field_json, field_str, field_ts, field_uuid, insert_fault,
    is_null, is_scoped, json_value, replace_values, setting_events_spec, token_in_export,
    token_select_list, ts_text, verify_counts,
};
use crate::store::{StoreError, StoreResult};

type Cols<'c> = &'c [(&'static str, Col)];

fn quoted(cols: Cols<'_>) -> String {
    cols.iter()
        .map(|(c, _)| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The filter that keeps a statement on `table` in the handle's scope, bound as `?1`. A
/// scope-free table (`tokens`) leaves `?1` unreferenced: its other binds are numbered from
/// `?2` all the same, so every statement here binds the scope first.
fn scope_pred(table: &str) -> &'static str {
    if is_scoped(table) {
        "scope_id = ?1"
    } else {
        "1 /* unscoped: server-level */"
    }
}

/// The rows of `table` that belong to the handle's scope (bound as `?1`), for an export and
/// its counts: a scoped table's own, and the tokens granted the scope or referenced by its
/// rows (`token_in_export`).
fn export_pred(table: &str) -> String {
    if is_scoped(table) {
        "scope_id = ?1".into()
    } else {
        token_in_export("\"tokens\".id", token_granted, token_referenced)
    }
}

/// The token whose id is `id` is granted the scope `?1`.
fn token_granted(id: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM token_grants g /* unscoped: the grants */
                  WHERE g.token_id = {id} AND g.scope_id = ?1)"
    )
}

/// A row of `table` in the scope `?1` references `id`.
fn token_referenced(table: &str, id: &str) -> String {
    format!("EXISTS (SELECT 1 FROM \"{table}\" r WHERE r.scope_id = ?1 AND r.token_id = {id})")
}

fn select_sql(table: &str, spec: &Exported) -> String {
    let list = quoted(spec.columns);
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
        let filter: Vec<String> = by
            .iter()
            .enumerate()
            .map(|(i, (c, _))| format!("\"{c}\" {op} ?{}", i + 2))
            .collect();
        let order = if order_by.is_empty() {
            String::new()
        } else {
            format!(" ORDER BY {order_by}")
        };
        let sql = format!(
            "SELECT {} FROM \"{table}\" WHERE {} AND {}{order} LIMIT 1",
            quoted(cols),
            scope_pred(table),
            filter.join(" AND ")
        );
        let mut q = sqlx::query(AssertSqlSafe(sql)).bind(self.1);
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
            .map(|(i, (c, _))| format!("\"{c}\" = ?{}", i + 2))
            .collect();
        let filter: Vec<String> = by
            .iter()
            .enumerate()
            .map(|(i, (c, _))| format!("\"{c}\" IS ?{}", set.len() + i + 2))
            .collect();
        let sql = format!(
            "UPDATE \"{table}\" SET {} WHERE {} AND {}",
            sets.join(", "),
            scope_pred(table),
            filter.join(" AND ")
        );
        let mut q = sqlx::query(AssertSqlSafe(sql)).bind(self.1);
        for (c, ty) in set.iter().chain(by) {
            q = bind(q, values, table, c, *ty)?;
        }
        if let Err(e) = q.execute(&mut *self.0).await {
            return Err(ArchiveFault::Invalid(format!("merging into {table}: {e}")).into());
        }
        Ok(())
    }

    async fn materialize_receipts(&mut self, agent: &str) -> StoreResult<u64> {
        let count = "SELECT COUNT(*) FROM message_recipients WHERE scope_id = ?1";
        let before: i64 = sqlx::query_scalar(count)
            .bind(self.1)
            .fetch_one(&mut *self.0)
            .await?;
        super::common::materialize_for(&mut *self.0, self.1, Some(agent)).await?;
        let after: i64 = sqlx::query_scalar(count)
            .bind(self.1)
            .fetch_one(&mut *self.0)
            .await?;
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
               FROM agents a JOIN sessions s ON s.scope_id = ?1 AND s.agent_id = a.id
              WHERE a.scope_id = ?1 AND s.token_id = ?2 AND a.host = ?3 AND a.merged_into IS NULL
              ORDER BY a.id",
        )
        .bind(self.1)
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
        let before = counts(&mut *self.0, self.1).await?;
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
        let after = counts(&mut *self.0, self.1).await?;
        Ok((into, count_delta(&before, &after)))
    }

    async fn tasks_asking_for(&mut self, host: &str) -> StoreResult<Vec<HostTask>> {
        let tasks = super::hosts::tasks_asking_for(&mut *self.0, self.1, host).await?;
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
            "SELECT host, to_host FROM host_aliases WHERE scope_id = ?1
             AND token_id = ?2 ORDER BY host",
        )
        .bind(self.1)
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
                sqlx::query(
                    "UPDATE host_aliases SET to_host = ?2 WHERE scope_id = ?1
                             AND token_id = ?3 AND host = ?4",
                )
                .bind(self.1)
                .bind(to)
                .bind(token)
                .bind(host)
                .execute(&mut *self.0)
                .await?;
            }
            None => {
                sqlx::query(
                    "DELETE FROM host_aliases WHERE scope_id = ?1 AND token_id = ?2 AND host = ?3",
                )
                .bind(self.1)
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
        super::hosts::retarget_eligible_host(&mut *self.0, self.1, from, to, scope).await
    }

    async fn agent_tokens(&mut self, agent: &str) -> StoreResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT token_id FROM sessions WHERE scope_id = ?1
             AND agent_id = ?2 ORDER BY token_id",
        )
        .bind(self.1)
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
        let receipts = "SELECT COUNT(*) FROM message_recipients WHERE scope_id = ?1";
        let cursors = "SELECT COUNT(*) FROM agent_cursors WHERE scope_id = ?1";
        let r0: i64 = sqlx::query_scalar(receipts)
            .bind(self.1)
            .fetch_one(&mut *self.0)
            .await?;
        let c0: i64 = sqlx::query_scalar(cursors)
            .bind(self.1)
            .fetch_one(&mut *self.0)
            .await?;
        // As a host rename: both agents' due mail becomes receipts, then the fold.
        super::common::materialize_for(&mut *self.0, self.1, Some(from)).await?;
        super::common::materialize_for(&mut *self.0, self.1, Some(into)).await?;
        super::hosts::fold_agent(&mut *self.0, self.1, from, into, now).await?;
        let r1: i64 = sqlx::query_scalar(receipts)
            .bind(self.1)
            .fetch_one(&mut *self.0)
            .await?;
        let c1: i64 = sqlx::query_scalar(cursors)
            .bind(self.1)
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
            "UPDATE \"{table}\" SET \"{col}\" = ?2 WHERE {} AND \"{col}\" = ?3",
            scope_pred(table)
        )))
        .bind(self.1);
        let q = bind(q, &values, table, "to", ty)?;
        let q = bind(q, &values, table, "from", ty)?;
        if let Err(e) = q.execute(&mut *self.0).await {
            return Err(ArchiveFault::Invalid(format!("relinking {table}.{col}: {e}")).into());
        }
        Ok(())
    }

    /// A SQLite database holds one scope (`create_scope` is refused), so this scope's
    /// maximum is the database's.
    async fn max_of(&mut self, table: &'static str, col: &'static str) -> StoreResult<i64> {
        Ok(sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COALESCE(MAX(\"{col}\"), 0) FROM \"{table}\" WHERE {}",
            scope_pred(table)
        )))
        .bind(self.1)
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

async fn counts(c: &mut SqliteConnection, in_scope: &str) -> StoreResult<BTreeMap<String, u64>> {
    let mut out = BTreeMap::new();
    for (table, _) in exported_tables() {
        let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM \"{table}\" WHERE {}",
            export_pred(table)
        )))
        .bind(in_scope)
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

    pub(super) async fn sqlite_backup_into(&self, dest: &std::path::Path) -> StoreResult<()> {
        let dest = dest.to_str().ok_or_else(|| {
            StoreError::Corrupt(format!("backup path {} is not UTF-8", dest.display()))
        })?;
        // Autocommit: VACUUM cannot run inside a transaction. It reads one snapshot (WAL), so
        // writers carry on while it copies.
        let mut c = self.db.read().await?;
        sqlx::query("VACUUM INTO ?1")
            .bind(dest)
            .execute(&mut *c)
            .await?;
        Ok(())
    }

    pub(super) async fn archive_counts(&self) -> StoreResult<BTreeMap<String, u64>> {
        let mut c = self.db.read().await?;
        counts(&mut c, self.db.scope()).await
    }

    pub(super) async fn archive_export(&self, sink: &mut dyn ArchiveSink) -> StoreResult<()> {
        // A deferred transaction: its first read fixes the snapshot (WAL), so the counts and
        // every row come from one point in time.
        let in_scope = self.db.scope();
        let mut tx = self.db.snapshot().await?;
        let snapshot = ArchiveSnapshot {
            counts: counts(&mut tx, in_scope).await?,
            migrations: migrations(&mut tx).await?,
            outbox_seq: sqlx::query_scalar(
                "SELECT COALESCE(MAX(seq), 0) FROM outbox WHERE scope_id = ?1",
            )
            .bind(in_scope)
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
            let mut rows = sqlx::query(AssertSqlSafe(select_sql(table, spec)))
                .bind(in_scope)
                .fetch(&mut *tx);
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
        let before = counts(&mut tx, in_scope).await?;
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
        // A plain import moves the sequence numbers past the target's too (a merge does it
        // in `Merger::row`); into an empty target the shift is zero.
        let plain_shift = match merger {
            Some(_) => SeqShift::default(),
            None => SeqShift::read(&mut MergeConn(&mut tx, in_scope)).await?,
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
                "UPDATE \"{table}\" SET \"{col}\" = ?2 WHERE {} AND \"{key}\" = ?3",
                scope_pred(table)
            )))
            .bind(in_scope)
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
        // Imported task-source effects are enqueued here, not by the legacy mirror trigger.
        sqlx::query("INSERT OR IGNORE INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) SELECT e.scope_id,e.id,'task_source.' || e.kind,e.effect_key,'task_source_effect:' || e.id,8,e.available_at,e.created_at,e.created_at FROM task_source_effects e WHERE e.scope_id = ?1 AND e.completed_at IS NULL")
            .bind(in_scope)
            .execute(&mut *tx)
            .await?;
        // `effects_queue` is local operational state and is deliberately not archived.
        // Recreate the scheduling rows for imported deferred wakes and reconnect the
        // domain rows before committing, so imported wakes remain dispatchable.
        sqlx::query("INSERT INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) SELECT p.scope_id,lower(hex(randomblob(4))) || '-' || lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(6))),'pending_wake','session:' || p.session_id || ':task:' || COALESCE(p.task_id,'inbox'),'pending_wakes:' || p.session_id || ':' || COALESCE(p.task_id,'inbox'),8,p.at,p.at,p.at FROM pending_wakes p WHERE p.scope_id = ?1 AND p.effect_id IS NULL ON CONFLICT(scope_id,kind,effect_key) DO UPDATE SET state='pending',attempts=0,max_attempts=excluded.max_attempts,next_attempt_at=excluded.next_attempt_at,lease_token=NULL,lease_until=NULL,last_error_class=NULL,updated_at=excluded.updated_at")
            .bind(in_scope)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE pending_wakes SET effect_id=(SELECT q.id FROM effects_queue q WHERE q.scope_id = ?1 AND q.scope_id=pending_wakes.scope_id AND q.kind='pending_wake' AND q.effect_key='session:' || pending_wakes.session_id || ':task:' || COALESCE(pending_wakes.task_id,'inbox')) WHERE scope_id = ?1 AND effect_id IS NULL")
            .bind(in_scope)
            .execute(&mut *tx)
            .await?;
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
        // The rollups are derived, never exported: recomputed from the rows as they now stand.
        super::rollup::rebuild_usage(&mut tx, in_scope, None, time::OffsetDateTime::now_utc())
            .await?;
        super::task_flow::rebuild_task_flow(
            &mut tx,
            in_scope,
            None,
            time::OffsetDateTime::now_utc(),
        )
        .await?;
        super::ci_episodes::rebuild_ci_episodes(
            &mut tx,
            in_scope,
            None,
            time::OffsetDateTime::now_utc(),
        )
        .await?;
        verify_counts(&before, &written, &counts(&mut tx, in_scope).await?)?;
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
