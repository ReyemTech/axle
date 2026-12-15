//! Cluster locks on Postgres (see `store::locks`): transaction-level advisory locks, held by
//! a transaction on the store's lock pool (`ScopedPool::lock_tx`) for as long as the guard
//! lives. Dropping the guard drops the transaction; sqlx sends its `ROLLBACK` with the check
//! it runs when the connection goes back to the pool, and the rollback releases the locks.
//! So a request cancelled while it holds them (or while it waits for them) leaks nothing,
//! and a replica that dies loses them with its session.
//!
//! Keys are hashed in SQL to the second key of the two-key form, `(class, hashtext(schema
//! ':' scope ':' key))`, and taken in ascending hash order, the order every caller uses, so
//! two callers that want overlapping sets never deadlock. Two keys that hash alike are one
//! lock (taken once): at worst unrelated work serialises.
//!
//! The classes differ from every other two-key class (`TASK_LOCK` "axlw", `MERGE_LOCK`
//! "axlm", the settings, limits, rollup, forge, delivery-merges and import locks, and the
//! delegation lock "dlgs"). The leader lease uses the one-key form, which Postgres keeps
//! apart from two-key locks (`objsubid` 1 against 2), so it never meets these either.

use crate::store::{ClusterGuard, ClusterLock, StoreResult};

use super::PostgresStore;

/// Connections in the lock pool, apart from the runtime pool (`AXL_DB_POOL_SIZE`), so a
/// holder or waiter never takes a connection the queries it serialises need. Each routing
/// or merge in progress on a replica holds one for its duration; the in-process locks in
/// front of it (`WakeService`, `DeliveryService`) queue a second caller for the same
/// project or task inside the replica, so only distinct projects or tasks use more. The
/// pool connects lazily and counts toward the database's `max_connections` per replica.
pub const LOCK_POOL_SIZE: u32 = 4;

/// Wake routing per project ("axlq").
const WAKE_ROUTING_LOCK: i32 = 0x6178_6c71;
/// **Merge PR** from the UI per task ("axlu").
const UI_MERGE_LOCK: i32 = 0x6178_6c75;

fn class(kind: ClusterLock) -> i32 {
    match kind {
        ClusterLock::WakeRouting => WAKE_ROUTING_LOCK,
        ClusterLock::UiMerge => UI_MERGE_LOCK,
    }
}

impl PostgresStore {
    pub(super) async fn cluster_lock(
        &self,
        kind: ClusterLock,
        keys: &[String],
    ) -> StoreResult<ClusterGuard> {
        let mut tx = self.db.lock_tx().await?;
        let hashes: Vec<i32> = sqlx::query_scalar(
            "SELECT DISTINCT hashtext(current_schema() || ':' || current_setting('axl.scope_id')
                                      || ':' || k) AS h
               FROM unnest($1::text[]) AS k
              ORDER BY h",
        )
        .bind(keys)
        .fetch_all(&mut *tx)
        .await?;
        for h in hashes {
            sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
                .bind(class(kind))
                .bind(h)
                .execute(&mut *tx)
                .await?;
        }
        Ok(ClusterGuard::holding(tx))
    }
}
