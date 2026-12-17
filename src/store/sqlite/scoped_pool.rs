//! The only way a `SqliteStore` reaches the database.
//!
//! `ScopedPool` owns the pool and does not expose it: every statement runs on a connection
//! or in a transaction that `read()`, `snapshot()` or `write()` handed out. A SQLite database
//! holds one scope, and SQLite has no session settings, so statements bind it themselves:
//! by convention the scope is `?1` (`scope()` is its text), and an insert that leaves
//! `scope_id` empty is aborted by the table's trigger.
//!
//! Being the one place connections are checked out, it also times each checkout's wait for
//! `axl_db_pool_acquire_seconds` (`Store::observe_pool_acquire`): the timer stops once the
//! pool hands a connection over, before a transaction's `BEGIN` (so a write's wait for
//! SQLite's write lock is not counted as pool wait).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use sqlx::pool::PoolConnection;
use sqlx::{SqlSafeStr, Sqlite, SqlitePool, Transaction};

use crate::domain::ScopeId;
use crate::store::{AcquireObserver, AcquireSlot, StoreResult};

/// Write transactions take the write lock up front, so a read-then-update inside one is
/// serialised against every other writer (and waits on `busy_timeout` instead of failing
/// with a lock-upgrade error).
const BEGIN_WRITE: &str = "BEGIN IMMEDIATE";

pub(super) struct ScopedPool {
    pool: SqlitePool,
    /// The one scope a SQLite database holds.
    scope: ScopeId,
    /// `scope` as the hyphenated text the tables store.
    text: String,
    acquire: Arc<AcquireSlot>,
}

impl ScopedPool {
    pub(super) fn new(pool: SqlitePool, scope: ScopeId) -> Self {
        let text = scope.to_string();
        Self {
            pool,
            scope,
            text,
            acquire: Arc::default(),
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

    /// The directory of the cluster lock files of a file database, `<database>.locks`
    /// (`None` in memory).
    pub(super) fn lock_dir(&self) -> Option<PathBuf> {
        let opts = self.pool.connect_options();
        let file = opts.get_filename();
        let name = file.to_str()?;
        if name.is_empty() || name.contains(":memory:") || name.starts_with("file:") {
            return None;
        }
        let mut dir = file.as_os_str().to_owned();
        dir.push(".locks");
        Some(PathBuf::from(dir))
    }

    /// The write-ahead log file of a file database (`None` in memory).
    pub(super) fn wal_path(&self) -> Option<PathBuf> {
        let opts = self.pool.connect_options();
        let file = opts.get_filename();
        let name = file.to_str()?;
        if name.is_empty() || name.contains(":memory:") {
            return None;
        }
        let mut wal = file.as_os_str().to_owned();
        wal.push("-wal");
        Some(PathBuf::from(wal))
    }

    /// A pooled connection, its wait reported to the observer.
    async fn checkout(&self) -> StoreResult<PoolConnection<Sqlite>> {
        let started = Instant::now();
        let conn = self.pool.acquire().await;
        self.acquire.observe(started.elapsed());
        Ok(conn?)
    }

    pub(super) fn scope_id(&self) -> ScopeId {
        self.scope
    }

    /// The scope's text, bound as `?1`.
    pub(super) fn scope(&self) -> &str {
        &self.text
    }

    /// A connection for reads, in autocommit mode.
    pub(super) async fn read(&self) -> StoreResult<PoolConnection<Sqlite>> {
        self.checkout().await
    }

    /// A deferred read transaction: its first read fixes the snapshot (WAL), so every
    /// statement in it sees one point in time.
    pub(super) async fn snapshot(&self) -> StoreResult<Transaction<'static, Sqlite>> {
        // `Pool::begin`, with the checkout timed on its own.
        Ok(Transaction::begin(self.checkout().await?, None).await?)
    }

    /// A write transaction holding the database's write lock from its start. The caller
    /// commits it.
    pub(super) async fn write(&self) -> StoreResult<Transaction<'static, Sqlite>> {
        // `Pool::begin_with`, with the checkout timed on its own.
        Ok(Transaction::begin(self.checkout().await?, Some(BEGIN_WRITE.into_sql_str())).await?)
    }
}
