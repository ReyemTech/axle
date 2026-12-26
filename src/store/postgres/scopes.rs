//! What `Storage` asks of the backend: the unscoped `scopes` and `scope_keys` tables (no
//! row-level security), handles bound to other scopes, and the role check.

use async_trait::async_trait;
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::PostgresStore;
use super::common::parse_text;
use crate::domain::{ScopeId, ScopeInfo, ScopeState};
use crate::store::scopes::ScopeBackend;
use crate::store::{
    DEFAULT_SCOPE_NAME, Isolation, PURGE_ORDER, PURGE_SELF_REFS, PurgeProgress, ScopeKeyKind,
    StoreError, StoreResult,
};

pub(super) fn scope_from(row: &PgRow) -> StoreResult<ScopeInfo> {
    Ok(ScopeInfo {
        id: row.try_get::<Uuid, _>("id")?.into(),
        name: row.try_get("name")?,
        state: parse_text(row.try_get("state")?)?,
        created_at: row.try_get("created_at")?,
    })
}

/// Runs one purge statement (`$1` the scope, `$2` the row limit) until it touches no row or
/// `left` is spent, taking what it touched from `left`.
async fn purge_step(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    sql: &str,
    scope: ScopeId,
    left: &mut u64,
) -> StoreResult<()> {
    while *left > 0 {
        let n = sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(scope.as_uuid())
            .bind(i64::try_from(*left).unwrap_or(i64::MAX))
            .execute(&mut **tx)
            .await?
            .rows_affected();
        *left = left.saturating_sub(n);
        if n == 0 {
            break;
        }
    }
    Ok(())
}

#[async_trait]
impl ScopeBackend for PostgresStore {
    fn bound_scope(&self) -> ScopeId {
        self.db.scope_id()
    }

    async fn scope_rows(&self, after: Option<ScopeId>, limit: u32) -> StoreResult<Vec<ScopeInfo>> {
        sqlx::query(
            "SELECT id, name, state, created_at FROM scopes
             WHERE $1::uuid IS NULL OR id > $1 ORDER BY id LIMIT $2",
        )
        .bind(after.map(|a| a.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(scope_from)
        .collect()
    }

    async fn scope_named(&self, name: &str) -> StoreResult<Option<ScopeInfo>> {
        sqlx::query("SELECT id, name, state, created_at FROM scopes WHERE name = $1")
            .bind(name)
            .fetch_optional(&mut *self.db.read().await?)
            .await?
            .as_ref()
            .map(scope_from)
            .transpose()
    }

    async fn scope_row(&self, id: ScopeId) -> StoreResult<Option<ScopeInfo>> {
        sqlx::query("SELECT id, name, state, created_at FROM scopes WHERE id = $1")
            .bind(id.as_uuid())
            .fetch_optional(&mut *self.db.read().await?)
            .await?
            .as_ref()
            .map(scope_from)
            .transpose()
    }

    async fn key_scope(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<Option<ScopeId>> {
        // A disabled scope resolves nothing.
        let id: Option<Uuid> = sqlx::query_scalar(
            "SELECT k.scope_id FROM scope_keys k
               JOIN scopes s ON s.id = k.scope_id AND s.state = 'active'
              WHERE k.kind = $1 AND k.hash = $2",
        )
        .bind(kind.as_str())
        .bind(hash)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        Ok(id.map(Into::into))
    }

    fn rebound(&self, scope: ScopeId) -> Option<Self> {
        Some(PostgresStore::rebound(self, scope))
    }

    async fn insert_scope(&self, name: &str, now: OffsetDateTime) -> StoreResult<ScopeInfo> {
        let mut tx = self.db.write().await?;
        let row = sqlx::query(
            "INSERT INTO scopes (id, name, state, created_at) VALUES ($1, $2, $3, $4)
             RETURNING id, name, state, created_at",
        )
        .bind(ScopeId::new().as_uuid())
        .bind(name)
        .bind(ScopeState::Active.as_str())
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        let info = scope_from(&row)?;
        tx.commit().await?;
        Ok(info)
    }

    /// One transaction: every active scope's row is locked in id order first, so two
    /// concurrent disables serialise and the second sees the first's change: they cannot
    /// leave no scope active.
    async fn disable_scope_row(&self, scope: ScopeId, now: OffsetDateTime) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let active: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM scopes WHERE state = 'active' ORDER BY id FOR UPDATE",
        )
        .fetch_all(&mut *tx)
        .await?;
        if !active.contains(&scope.as_uuid()) {
            let known: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM scopes WHERE id = $1)")
                    .bind(scope.as_uuid())
                    .fetch_one(&mut *tx)
                    .await?;
            tx.rollback().await?;
            // Already disabled: nothing to do.
            return if known {
                Ok(())
            } else {
                Err(StoreError::NotFound("scope"))
            };
        }
        // Every storage binds `default` when it opens (`bind_default`): purging it would
        // leave the database unopenable, so it is never disabled.
        let name: String = sqlx::query_scalar("SELECT name FROM scopes WHERE id = $1")
            .bind(scope.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
        if name == DEFAULT_SCOPE_NAME {
            tx.rollback().await?;
            return Err(StoreError::DefaultScope);
        }
        if active.len() == 1 {
            tx.rollback().await?;
            return Err(StoreError::LastActiveScope);
        }
        sqlx::query(
            "UPDATE scopes SET state = 'disabled', disabled_at = $2
              WHERE id = $1 AND state = 'active'",
        )
        .bind(scope.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Waits for a purge batch in flight (the row lock), so a scope a purge is emptying is
    /// either re-enabled before the batch or after it.
    async fn enable_scope_row(&self, scope: ScopeId) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM scopes WHERE id = $1 FOR UPDATE")
                .bind(scope.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        if state.is_none() {
            tx.rollback().await?;
            return Err(StoreError::NotFound("scope"));
        }
        sqlx::query("UPDATE scopes SET state = 'active', disabled_at = NULL WHERE id = $1")
            .bind(scope.as_uuid())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Runs on a handle bound to `scope`, so row-level security shows (and lets the runtime
    /// role delete) exactly its rows; every statement also names `scope_id = $1`, the only
    /// wall for a role that bypasses row-level security. Foreign-key checks ignore row-level
    /// security, which is why children go first.
    async fn purge_batch(
        &self,
        scope: ScopeId,
        batch: u32,
        now: OffsetDateTime,
    ) -> StoreResult<PurgeProgress> {
        let bound = PostgresStore::rebound(self, scope);
        let mut tx = bound.db.write().await?;
        // Contention (a long writer still in the scope) fails with 55P03; the caller retries.
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *tx)
            .await?;
        // Serialises purge calls with each other and with `enable_scope`.
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM scopes WHERE id = $1 FOR UPDATE")
                .bind(scope.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        match state.as_deref() {
            None => {
                tx.rollback().await?;
                return Ok(PurgeProgress {
                    deleted: 0,
                    done: true,
                });
            }
            Some("disabled") => {}
            Some(_) => {
                tx.rollback().await?;
                return Err(StoreError::ScopeActive);
            }
        }
        // Credential audit history is immutable during ordinary use, but a full scope purge
        // must remove it with the rest of that scope. The trigger accepts DELETE only when
        // this transaction-local scope marker matches the audit row's scope.
        sqlx::query("SELECT set_config('axl.purge_scope', $1, true)")
            .bind(scope.to_string())
            .execute(&mut *tx)
            .await?;
        let batch = u64::from(batch.max(1));
        let mut left = batch;
        for table in PURGE_ORDER {
            if let Some((_, cols)) = PURGE_SELF_REFS.iter().find(|(t, _)| *t == table) {
                let set = cols
                    .iter()
                    .map(|c| format!("\"{c}\" = NULL"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let any = cols
                    .iter()
                    .map(|c| format!("\"{c}\" IS NOT NULL"))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                let sql = format!(
                    "UPDATE \"{table}\" SET {set} WHERE ctid IN (
                         SELECT ctid FROM \"{table}\" WHERE scope_id = $1 AND ({any}) LIMIT $2)"
                );
                purge_step(&mut tx, &sql, scope, &mut left).await?;
            }
            let sql = format!(
                "DELETE FROM \"{table}\" WHERE ctid IN (
                     SELECT ctid FROM \"{table}\" WHERE scope_id = $1 LIMIT $2)"
            );
            purge_step(&mut tx, &sql, scope, &mut left).await?;
            if left == 0 {
                // The budget ran out, possibly with rows left: the next call goes on.
                tx.commit().await?;
                return Ok(PurgeProgress {
                    deleted: batch,
                    done: false,
                });
            }
        }
        // Every scoped table is empty: the scope's keys, grants and row go.
        let deleted = batch - left;
        // Lock the scope's tokens first, in id order, as `grant_token_scope` and
        // `revoke_token_scope` do: a grant in flight commits before the statements below
        // (each a fresh snapshot) decide which tokens are left with no grant.
        sqlx::query(
            "SELECT t.id FROM tokens t
              WHERE t.id IN (SELECT g.token_id FROM token_grants g WHERE g.scope_id = $1)
              ORDER BY t.id FOR UPDATE OF t",
        )
        .bind(scope.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query(
            "WITH taken AS (DELETE FROM token_grants WHERE scope_id = $1 RETURNING token_id)
             UPDATE tokens t SET revoked_at = COALESCE(t.revoked_at, $2)
               FROM taken
              WHERE t.id = taken.token_id
                AND NOT EXISTS (SELECT 1 FROM token_grants g
                                 WHERE g.token_id = t.id AND g.scope_id <> $1)",
        )
        .bind(scope.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        // A token still granted elsewhere keeps resolving: its key moves to its oldest other
        // grant, an active scope first.
        sqlx::query(
            "UPDATE scope_keys k SET scope_id = o.scope_id
               FROM (SELECT DISTINCT ON (t.hash) t.hash, g.scope_id
                       FROM tokens t
                       JOIN token_grants g ON g.token_id = t.id AND g.scope_id <> $1
                       JOIN scopes s ON s.id = g.scope_id
                      WHERE t.revoked_at IS NULL
                      ORDER BY t.hash, s.state = 'active' DESC, g.granted_at, g.scope_id) o
              WHERE k.kind = 'token' AND k.scope_id = $1 AND k.hash = o.hash",
        )
        .bind(scope.as_uuid())
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM scope_keys WHERE scope_id = $1")
            .bind(scope.as_uuid())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM scopes WHERE id = $1")
            .bind(scope.as_uuid())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(PurgeProgress {
            deleted,
            done: true,
        })
    }

    /// Superusers and `BYPASSRLS` roles ignore row-level security, even when it is forced;
    /// a table's owner (or a member of its owning role) ignores it unless it is forced, and
    /// nobody is filtered on a table where it is not enabled. The scoped tables are the
    /// current schema's tables with a `scope_id` column, but for the two key tables.
    async fn isolation(&self) -> StoreResult<Isolation> {
        let (role, bypass): (String, bool) = sqlx::query_as(
            "SELECT rolname::text, rolsuper OR rolbypassrls OR EXISTS (
                    SELECT 1 FROM pg_class c
                      JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = 'scope_id'
                                         AND NOT a.attisdropped
                     WHERE c.relnamespace = current_schema()::regnamespace
                       AND c.relkind = 'r'
                       AND c.relname NOT IN ('scope_keys', 'token_grants')
                       AND (NOT c.relrowsecurity
                            OR (NOT c.relforcerowsecurity
                                AND pg_has_role(current_user, c.relowner, 'USAGE'))))
               FROM pg_roles WHERE rolname = current_user",
        )
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(if bypass {
            Isolation::Bypassed { role }
        } else {
            Isolation::Enforced
        })
    }
}
