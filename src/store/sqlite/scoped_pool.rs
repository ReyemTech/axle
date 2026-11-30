//! The only way a `SqliteStore` reaches the database.
//!
//! `ScopedPool` owns the pool and does not expose it: every statement runs on a connection
//! or in a transaction that `read()`, `snapshot()` or `write()` handed out. A SQLite database
//! holds one scope, so nothing is bound yet; the statements filter on it explicitly once
//! rows carry a scope.

use sqlx::pool::PoolConnection;
use sqlx::{Sqlite, SqlitePool, Transaction};

use crate::domain::ScopeId;
use crate::store::StoreResult;

/// Write transactions take the write lock up front, so a read-then-update inside one is
/// serialised against every other writer (and waits on `busy_timeout` instead of failing
/// with a lock-upgrade error).
const BEGIN_WRITE: &str = "BEGIN IMMEDIATE";

pub(super) struct ScopedPool {
    pool: SqlitePool,
    /// The one scope a SQLite database holds; no statement reads it yet.
    #[allow(dead_code)]
    scope: ScopeId,
}

impl ScopedPool {
    pub(super) fn new(pool: SqlitePool, scope: ScopeId) -> Self {
        Self { pool, scope }
    }

    /// A connection for reads, in autocommit mode.
    pub(super) async fn read(&self) -> StoreResult<PoolConnection<Sqlite>> {
        Ok(self.pool.acquire().await?)
    }

    /// A deferred read transaction: its first read fixes the snapshot (WAL), so every
    /// statement in it sees one point in time.
    pub(super) async fn snapshot(&self) -> StoreResult<Transaction<'static, Sqlite>> {
        Ok(self.pool.begin().await?)
    }

    /// A write transaction holding the database's write lock from its start. The caller
    /// commits it.
    pub(super) async fn write(&self) -> StoreResult<Transaction<'static, Sqlite>> {
        Ok(self.pool.begin_with(BEGIN_WRITE).await?)
    }
}
