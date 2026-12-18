//! The only way a `PostgresStore` reaches the database.
//!
//! `ScopedPool` owns the pool and does not expose it: every statement runs in a transaction
//! that `read()`, `snapshot()` or `write()` began, and each binds the handle's scope first with
//! `set_config('axl.scope_id', <scope>, true)`. `true` makes the setting transaction-local,
//! so a pooled connection never carries a scope into its next checkout.
//!
//! The `BEGIN` and the `set_config` go out as one simple-protocol batch, so binding the scope
//! costs no round trip of its own.
//!
//! Being the one place connections are checked out, it also times each checkout's wait for
//! `axl_db_pool_acquire_seconds` (`Store::observe_pool_acquire`): the timer stops once the
//! pool hands a connection over, before the `BEGIN` batch goes out.

use std::sync::Arc;
use std::time::Instant;

use sqlx::postgres::{PgListener, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool, Postgres, SqlSafeStr, Transaction};

use crate::domain::ScopeId;
use crate::store::{AcquireObserver, AcquireSlot, ClusterLock, StoreResult};

pub(super) struct ScopedPool {
    pool: PgPool,
    /// The cluster-lock pools, one per `ClusterLock` kind so slow merges never hold the
    /// connections wake routing needs (`locks::pool_size`, opened lazily with the runtime
    /// pool's connect options), shared by every handle on this pool.
    routing_locks: PgPool,
    merge_locks: PgPool,
    embedding_locks: PgPool,
    scope: ScopeId,
    /// Shared by every handle on this pool (`rebound`).
    acquire: Arc<AcquireSlot>,
}

impl ScopedPool {
    pub(super) fn new(pool: PgPool, scope: ScopeId) -> Self {
        let lock_pool = |kind| {
            PgPoolOptions::new()
                .max_connections(super::locks::pool_size(kind))
                .connect_lazy_with((*pool.connect_options()).clone())
        };
        Self {
            routing_locks: lock_pool(ClusterLock::WakeRouting),
            merge_locks: lock_pool(ClusterLock::UiMerge),
            embedding_locks: lock_pool(ClusterLock::FindingsEmbeddings),
            pool,
            scope,
            acquire: Arc::default(),
        }
    }

    /// The same pool, bound to `scope`.
    pub(super) fn rebound(&self, scope: ScopeId) -> Self {
        Self {
            pool: self.pool.clone(),
            routing_locks: self.routing_locks.clone(),
            merge_locks: self.merge_locks.clone(),
            embedding_locks: self.embedding_locks.clone(),
            scope,
            acquire: self.acquire.clone(),
        }
    }

    /// Reports each checkout's wait to `observer` from now on.
    pub(super) fn observe_acquire(&self, observer: AcquireObserver) {
        self.acquire.set(observer);
    }

    /// Connections the pool holds, and how many of them are idle.
    pub(super) fn pool_counts(&self) -> (u32, u32) {
        let idle = u32::try_from(self.pool.num_idle()).unwrap_or(u32::MAX);
        (self.pool.size(), idle)
    }

    /// The most connections the pool opens.
    pub(super) fn pool_max(&self) -> u32 {
        self.pool.options().get_max_connections()
    }

    pub(super) fn scope_id(&self) -> ScopeId {
        self.scope
    }

    /// Opens the dedicated connection used to receive this scope's notifications. Outbox
    /// rows are still read through `read()` so row-level security is bound per transaction.
    /// LISTEN retains one connection for its lifetime, so it cannot use the runtime pool:
    /// with `AXL_DB_POOL_SIZE=1` it would starve every scoped query. Each listener gets a
    /// one-connection pool of its own (the runtime pool's current connect options): listeners
    /// sharing one slot (two event buses, or two scopes, on this pool) would wait on each
    /// other until the acquire timed out, and that relay would hear nothing meanwhile. The
    /// pool closes when the listener drops.
    pub(super) async fn listener(&self) -> Result<PgListener, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with((*self.pool.connect_options()).clone());
        PgListener::connect_with(&pool).await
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

    /// A read-write transaction on `kind`'s lock pool, bound to the scope, that holds cluster
    /// locks (`locks.rs`) while the work they serialise runs in other transactions. Locks are
    /// only tried, never waited for (`lock_timeout` 30 s bounds anything else that would
    /// wait). A holder has no idle timeout, even where the server or role sets
    /// `idle_in_transaction_session_timeout` (turned off for this transaction): the locks
    /// must last as long as the work they protect, however long it runs; they end with the
    /// guard, or with the session if the replica dies.
    pub(super) async fn lock_tx(
        &self,
        kind: ClusterLock,
    ) -> StoreResult<Transaction<'static, Postgres>> {
        let pool = match kind {
            ClusterLock::WakeRouting => &self.routing_locks,
            ClusterLock::UiMerge => &self.merge_locks,
            ClusterLock::FindingsEmbeddings => &self.embedding_locks,
        };
        Self::begin_on(
            pool,
            self.scope,
            None,
            "BEGIN; SET LOCAL lock_timeout = '30s'; \
             SET LOCAL idle_in_transaction_session_timeout = 0",
        )
        .await
    }

    async fn begin(&self, begin: &str) -> StoreResult<Transaction<'static, Postgres>> {
        // `set_config` takes no bind parameter in a simple-protocol batch, so the scope is
        // formatted in. It comes from the typed `ScopeId` (a UUID, hex and dashes only),
        // never from caller text.
        Self::begin_on(&self.pool, self.scope, Some(&self.acquire), begin).await
    }

    async fn begin_on(
        pool: &PgPool,
        scope: ScopeId,
        acquire: Option<&AcquireSlot>,
        begin: &str,
    ) -> StoreResult<Transaction<'static, Postgres>> {
        let batch = format!(
            "{begin}; SELECT set_config('axl.scope_id', '{}', true)",
            scope.as_uuid().hyphenated()
        );
        // `Pool::begin_with`, with the checkout timed on its own.
        let started = Instant::now();
        let conn = pool.acquire().await;
        if let Some(acquire) = acquire {
            acquire.observe(started.elapsed());
        }
        Ok(Transaction::begin(conn?, Some(AssertSqlSafe(batch).into_sql_str())).await?)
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
