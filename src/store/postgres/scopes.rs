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
use crate::store::{Isolation, ScopeKeyKind, StoreResult};

pub(super) fn scope_from(row: &PgRow) -> StoreResult<ScopeInfo> {
    Ok(ScopeInfo {
        id: row.try_get::<Uuid, _>("id")?.into(),
        name: row.try_get("name")?,
        state: parse_text(row.try_get("state")?)?,
        created_at: row.try_get("created_at")?,
    })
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
        let id: Option<Uuid> =
            sqlx::query_scalar("SELECT scope_id FROM scope_keys WHERE kind = $1 AND hash = $2")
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
