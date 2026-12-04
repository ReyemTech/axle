//! What `Storage` asks of the backend: reads of the unscoped `scopes` and `scope_keys`
//! tables (no row-level security), and the role check.

use async_trait::async_trait;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use super::PostgresStore;
use super::common::parse_text;
use crate::domain::{ScopeId, ScopeInfo};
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

    /// Superusers and `BYPASSRLS` roles ignore row-level security, even when it is forced.
    async fn isolation(&self) -> StoreResult<Isolation> {
        let (role, bypass): (String, bool) = sqlx::query_as(
            "SELECT rolname::text, rolsuper OR rolbypassrls FROM pg_roles
              WHERE rolname = current_user",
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
