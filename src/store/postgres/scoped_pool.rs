//! The only way a `PostgresStore` reaches the database.
//!
//! `ScopedPool` owns the pool and does not expose it: every statement runs in a transaction
//! that `read()`, `snapshot()` or `write()` began, and each binds the handle's scope first with
//! `set_config('axl.scope_id', <scope>, true)`. `true` makes the setting transaction-local,
//! so a pooled connection never carries a scope into its next checkout.
//!
//! The `BEGIN` and the `set_config` go out as one simple-protocol batch, so binding the scope
//! costs no round trip of its own.

use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};

use crate::domain::ScopeId;
use crate::store::StoreResult;

pub(super) struct ScopedPool {
    pool: PgPool,
    scope: ScopeId,
}

impl ScopedPool {
    pub(super) fn new(pool: PgPool, scope: ScopeId) -> Self {
        Self { pool, scope }
    }

    /// The same pool, bound to `scope`.
    pub(super) fn rebound(&self, scope: ScopeId) -> Self {
        Self::new(self.pool.clone(), scope)
    }

    pub(super) fn scope_id(&self) -> ScopeId {
        self.scope
    }

    /// A read-only transaction bound to the scope. A read needs no commit: dropping it
    /// rolls back, and sqlx sends that `ROLLBACK` with the check it runs when the
    /// connection goes back to the pool, so a read costs one round trip more than a bare
    /// query. `READ ONLY` makes a write routed here by mistake fail instead of being
    /// silently rolled back.
    pub(super) async fn read(&self) -> StoreResult<Transaction<'static, Postgres>> {
        self.begin("BEGIN READ ONLY").await
    }

    /// `read()` under REPEATABLE READ: every statement sees one snapshot (an archive
    /// export's counts and rows agree).
    pub(super) async fn snapshot(&self) -> StoreResult<Transaction<'static, Postgres>> {
        self.begin("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await
    }

    /// A read-write transaction bound to the scope. The caller commits it. It takes no
    /// lock: `common::begin` adds the shared `MERGE_LOCK` that ordinary writes hold.
    pub(super) async fn write(&self) -> StoreResult<Transaction<'static, Postgres>> {
        self.begin("BEGIN").await
    }

    async fn begin(&self, begin: &str) -> StoreResult<Transaction<'static, Postgres>> {
        // `set_config` takes no bind parameter in a simple-protocol batch, so the scope is
        // formatted in. It comes from the typed `ScopeId` (a UUID, hex and dashes only),
        // never from caller text.
        let batch = format!(
            "{begin}; SELECT set_config('axl.scope_id', '{}', true)",
            self.scope.as_uuid().hyphenated()
        );
        Ok(self.pool.begin_with(AssertSqlSafe(batch)).await?)
    }
}

#[cfg(all(test, feature = "pg-tests"))]
mod tests {
    use sqlx::postgres::PgPoolOptions;

    use super::*;

    async fn setting(c: &mut sqlx::PgConnection) -> Option<String> {
        sqlx::query_scalar("SELECT current_setting('axl.scope_id', true)")
            .fetch_one(c)
            .await
            .unwrap()
    }

    /// `read()` and `write()` bind the handle's scope, and the binding ends with the
    /// transaction: the next checkout of the same connection sees none.
    #[tokio::test]
    async fn pg_read_sets_scope() {
        let url = std::env::var("AXL_TEST_PG_URL")
            .expect("AXL_TEST_PG_URL must be set when running with --features pg-tests");
        // One connection, so every checkout below is the same one.
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let a = ScopedPool::new(pool.clone(), ScopeId::new());
        let b = ScopedPool::new(pool.clone(), ScopeId::new());
        let unset = |v: Option<String>| v.is_none_or(|s| s.is_empty());

        for db in [&a, &b] {
            let want = Some(db.scope.to_string());
            let mut tx = db.read().await.unwrap();
            assert_eq!(setting(&mut tx).await, want);
            drop(tx);
            assert!(unset(setting(&mut pool.acquire().await.unwrap()).await));

            let mut tx = db.snapshot().await.unwrap();
            assert_eq!(setting(&mut tx).await, want);
            tx.rollback().await.unwrap();
            assert!(unset(setting(&mut pool.acquire().await.unwrap()).await));

            let mut tx = db.write().await.unwrap();
            assert_eq!(setting(&mut tx).await, want);
            tx.commit().await.unwrap();
            assert!(unset(setting(&mut pool.acquire().await.unwrap()).await));
        }

        // A read refuses to write: a write routed there by mistake fails loudly.
        let mut tx = a.read().await.unwrap();
        let err = sqlx::query("CREATE TEMP TABLE scoped_pool_probe (x int)")
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert_eq!(
            err.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("25006"),
            "read_only_sql_transaction"
        );
        drop(tx);
        pool.close().await;
    }
}
