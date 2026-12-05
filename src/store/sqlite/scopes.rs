//! What `Storage` asks of the backend: reads of the unscoped `scopes` and `scope_keys`
//! tables, and the isolation. These are the only statements that run across scopes.

use async_trait::async_trait;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use super::SqliteStore;
use super::common::{parse_text, ts, uuid_of};
use crate::domain::{ScopeId, ScopeInfo};
use crate::store::scopes::ScopeBackend;
use crate::store::{Isolation, ScopeKeyKind, StoreResult};

pub(super) fn scope_from(row: &SqliteRow) -> StoreResult<ScopeInfo> {
    Ok(ScopeInfo {
        id: uuid_of(row.try_get("id")?)?,
        name: row.try_get("name")?,
        state: parse_text(row.try_get("state")?)?,
        created_at: ts::dec(row.try_get("created_at")?)?,
    })
}

#[async_trait]
impl ScopeBackend for SqliteStore {
    fn bound_scope(&self) -> ScopeId {
        self.db.scope_id()
    }

    async fn scope_rows(&self, after: Option<ScopeId>, limit: u32) -> StoreResult<Vec<ScopeInfo>> {
        sqlx::query(
            "SELECT id, name, state, created_at FROM scopes /* unscoped: the scopes */
             WHERE ?1 IS NULL OR id > ?1 ORDER BY id LIMIT ?2",
        )
        .bind(after.map(|a| a.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(scope_from)
        .collect()
    }

    async fn scope_named(&self, name: &str) -> StoreResult<Option<ScopeInfo>> {
        sqlx::query(
            "SELECT id, name, state, created_at FROM scopes /* unscoped: the scopes */
             WHERE name = ?1",
        )
        .bind(name)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(scope_from)
        .transpose()
    }

    async fn scope_row(&self, id: ScopeId) -> StoreResult<Option<ScopeInfo>> {
        sqlx::query(
            "SELECT id, name, state, created_at FROM scopes /* unscoped: the scopes */
             WHERE id = ?1",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(scope_from)
        .transpose()
    }

    async fn key_scope(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<Option<ScopeId>> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT k.scope_id FROM scope_keys k /* unscoped: pre-scope lookup */
               JOIN scopes s /* unscoped: the scopes */
                 ON s.id = k.scope_id AND s.state = 'active'
              WHERE k.kind = ?1 AND k.hash = ?2",
        )
        .bind(kind.as_str())
        .bind(hash)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        id.as_deref().map(uuid_of).transpose()
    }

    /// SQLite has no roles: the scope boundary is the statements' own filter.
    async fn isolation(&self) -> StoreResult<Isolation> {
        Ok(Isolation::Enforced)
    }
}
