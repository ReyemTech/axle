//! What `Storage` asks of the backend: the key lookup across scopes and the role check.

use async_trait::async_trait;

use super::PostgresStore;
use crate::store::scopes::ScopeBackend;
use crate::store::{Isolation, ScopeKeyKind, StoreResult};

#[async_trait]
impl ScopeBackend for PostgresStore {
    async fn has_key(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<bool> {
        let sql = match kind {
            ScopeKeyKind::Token => "SELECT EXISTS (SELECT 1 FROM tokens WHERE hash = $1)",
            ScopeKeyKind::EnrollSecret => {
                "SELECT EXISTS (SELECT 1 FROM enrollments WHERE secret_hash = $1)"
            }
            ScopeKeyKind::EnrollUserCode => {
                "SELECT EXISTS (SELECT 1 FROM enrollments WHERE user_code_hash = $1)"
            }
            ScopeKeyKind::Hook => "SELECT EXISTS (SELECT 1 FROM delivery_hooks WHERE hook_id = $1)",
        };
        Ok(sqlx::query_scalar(sql)
            .bind(hash)
            .fetch_one(&mut *self.db.read().await?)
            .await?)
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
