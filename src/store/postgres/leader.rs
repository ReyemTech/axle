//! The dedicated PostgreSQL session that owns the background-work advisory lock.

use std::future::Future;
use std::io::{Error, ErrorKind};
use std::time::Duration;

use sqlx::{Connection, PgConnection};
use tokio::time::Instant;

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// The upper 32 bits of the one-key advisory lock, "AXLL". The schema OID is the lower
/// 32 bits. This is separate from the two-key locks for individual store operations.
const LEADER_LOCK: i64 = 0x4158_4c4c_0000_0000;

pub(crate) struct LeaderConnection(PgConnection);

impl LeaderConnection {
    pub(crate) async fn connect(url: &str) -> sqlx::Result<Self> {
        // Closing this connection must end the session and release the lock. It must
        // never return to a pool.
        round_trip(Instant::now() + IO_TIMEOUT, PgConnection::connect(url))
            .await
            .map(Self)
    }

    pub(crate) async fn try_acquire(&mut self) -> sqlx::Result<bool> {
        // The first existing search-path entry may be empty and the Axle tables may
        // resolve in a later schema. Every contender must lock the schema it queries.
        round_trip(
            Instant::now() + IO_TIMEOUT,
            sqlx::query_scalar(
                "SELECT pg_try_advisory_lock($1 + relnamespace::bigint)
                   FROM pg_catalog.pg_class
                  WHERE oid = 'scopes'::regclass",
            )
            .bind(LEADER_LOCK)
            .fetch_one(&mut self.0),
        )
        .await
    }

    /// Probes the lock session by stamping the leader heartbeat on it: one statement that
    /// succeeds only while the session lives, so the heartbeat is stored exactly when the
    /// probe renews the term. The table is unscoped (no row-level security) and resolves
    /// through the same search path as `scopes`.
    pub(crate) async fn beat_before(
        &mut self,
        deadline: Instant,
        holder: &str,
        beat_at: time::OffsetDateTime,
    ) -> sqlx::Result<()> {
        // Taking the advisory lock again would increment its hold count. Probe the
        // existing session instead.
        round_trip(
            deadline,
            sqlx::query(
                "INSERT INTO leader_heartbeat (id, holder, beat_at) VALUES (1, $1, $2)
                 ON CONFLICT (id) DO UPDATE
                    SET holder = excluded.holder, beat_at = excluded.beat_at",
            )
            .bind(holder)
            .bind(beat_at)
            .execute(&mut self.0),
        )
        .await
        .map(|_| ())
    }
}

async fn round_trip<T>(
    deadline: Instant,
    work: impl Future<Output = sqlx::Result<T>>,
) -> sqlx::Result<T> {
    // A late poll can see both the response and the deadline. Even a buffered
    // success cannot renew a session once its local liveness window is closed.
    match tokio::time::timeout_at(deadline, work).await {
        Ok(result) if Instant::now() < deadline => result,
        _ => Err(sqlx::Error::Io(Error::new(
            ErrorKind::TimedOut,
            "leader connection timed out",
        ))),
    }
}

impl super::PostgresStore {
    /// The heartbeat row is unscoped (no row-level security), so the handle's bound scope
    /// does not filter it.
    pub(super) async fn write_leader_heartbeat(
        &self,
        holder: &str,
        beat_at: time::OffsetDateTime,
    ) -> crate::store::StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO leader_heartbeat (id, holder, beat_at) VALUES (1, $1, $2)
             ON CONFLICT (id) DO UPDATE SET holder = excluded.holder, beat_at = excluded.beat_at",
        )
        .bind(holder)
        .bind(beat_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn leader_heartbeat(
        &self,
    ) -> crate::store::StoreResult<Option<crate::store::LeaderHeartbeat>> {
        use sqlx::Row;
        let row = sqlx::query("SELECT holder, beat_at FROM leader_heartbeat WHERE id = 1")
            .fetch_optional(&mut *self.db.read().await?)
            .await?;
        row.map(|r| {
            Ok(crate::store::LeaderHeartbeat {
                holder: r.try_get("holder")?,
                beat_at: r.try_get("beat_at")?,
            })
        })
        .transpose()
    }
}
