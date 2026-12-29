//! Cluster locks on Postgres (see `store::locks`): transaction-level advisory locks, held by
//! a transaction on the store's lock pool (`ScopedPool::lock_tx`) for as long as the guard
//! lives. Dropping the guard drops the transaction; sqlx sends its `ROLLBACK` with the check
//! it runs when the connection goes back to the pool, and the rollback releases the locks.
//! So a request cancelled while it holds them leaks nothing, and a replica that dies loses
//! them with its session.
//!
//! Keys are hashed in SQL to the second key of the two-key form, `(class, hashtext(schema
//! ':' scope ':' key))` and tried all at once with `pg_try_advisory_xact_lock`: a caller
//! that misses one releases what it got and retries, so nobody waits while holding a lock
//! (no deadlock) or a pooled connection (no starvation). Two keys that hash alike are one
//! lock: at worst unrelated work serialises.
//!
//! The classes differ from every other two-key class (`TASK_LOCK` "axlw", `MERGE_LOCK`
//! "axlm", the settings, limits, rollup, forge, delivery-merges, findings-forget and import locks, and the
//! delegation lock "dlgs"). The leader lease uses the one-key form, which Postgres keeps
//! apart from two-key locks (`objsubid` 1 against 2), so it never meets these either.

use crate::store::{ClusterGuard, ClusterLock, StoreError, StoreResult};

use super::PostgresStore;

/// Connections in `kind`'s lock pool. Each kind has its own pool, apart from the runtime
/// pool (`AXL_DB_POOL_SIZE`) and from each other, so a holder never takes a connection the
/// queries it serialises need, and slow merges (GitHub calls under the lock) never hold the
/// connections wake routing needs. Each routing or merge in progress on a replica holds
/// one for its duration (a caller waiting for a lock holds one only for each short try);
/// the in-process locks in front (`WakeService`, `DeliveryService`) queue a second caller
/// for the same project or task inside the replica. The pools connect lazily and count
/// toward the database's `max_connections`: up to 8 per replica.
pub fn pool_size(kind: ClusterLock) -> u32 {
    match kind {
        ClusterLock::WakeRouting => 4,
        ClusterLock::UiMerge => 2,
        ClusterLock::FindingsEmbeddings => 2,
    }
}

/// How long `cluster_lock` keeps trying before it gives up with `StoreError::LockTimedOut`.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// The first pause between tries; it doubles up to [`MAX_PAUSE`].
const FIRST_PAUSE: std::time::Duration = std::time::Duration::from_millis(5);
const MAX_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

/// Wake routing per project ("axlq").
const WAKE_ROUTING_LOCK: i32 = 0x6178_6c71;
/// **Merge PR** from the UI per task ("axlu").
const UI_MERGE_LOCK: i32 = 0x6178_6c75;
/// A scope's findings embeddings pass ("axlh").
const FINDINGS_EMBEDDINGS_LOCK: i32 = 0x6178_6c68;

fn class(kind: ClusterLock) -> i32 {
    match kind {
        ClusterLock::WakeRouting => WAKE_ROUTING_LOCK,
        ClusterLock::UiMerge => UI_MERGE_LOCK,
        ClusterLock::FindingsEmbeddings => FINDINGS_EMBEDDINGS_LOCK,
    }
}

impl PostgresStore {
    /// Tries every key at once and keeps the transaction only when it got them all; else it
    /// rolls back (returning its connection and any lock it did get) and tries again after a
    /// short, growing pause, for up to [`LOCK_WAIT`]. No connection is held while waiting,
    /// so callers waiting on another replica never take the lock pool from callers whose
    /// locks are free, and with nobody waiting while holding, no two callers deadlock.
    pub(super) async fn cluster_lock(
        &self,
        kind: ClusterLock,
        keys: &[String],
    ) -> StoreResult<ClusterGuard> {
        let started = std::time::Instant::now();
        let mut pause = FIRST_PAUSE;
        loop {
            let mut tx = self.db.lock_tx(kind).await?;
            let missed: i64 = sqlx::query_scalar(
                "SELECT count(*) FILTER (WHERE NOT pg_try_advisory_xact_lock($1, h))
                   FROM (SELECT DISTINCT hashtext(current_schema() || ':'
                                                  || current_setting('axl.scope_id')
                                                  || ':' || k) AS h
                           FROM unnest($2::text[]) AS k) keys",
            )
            .bind(class(kind))
            .bind(keys)
            .fetch_one(&mut *tx)
            .await?;
            if missed == 0 {
                return Ok(ClusterGuard::holding(tx));
            }
            tx.rollback().await?;
            if started.elapsed() >= LOCK_WAIT {
                return Err(StoreError::LockTimedOut);
            }
            // A little jitter, so two replicas retrying in step do not keep colliding.
            let jitter = std::time::Duration::from_micros(getrandom::u64().unwrap_or(0) % 4096);
            tokio::time::sleep(pause + jitter).await;
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }
}
