//! The dedicated PostgreSQL session that owns the background-work advisory lock.

use std::future::Future;
use std::io::{Error, ErrorKind};
use std::time::Duration;

use sqlx::{Connection, PgConnection};

const TIMEOUT: Duration = Duration::from_secs(2);
/// The upper 32 bits of the one-key advisory lock, "AXLL". The schema OID is the lower
/// 32 bits. This is separate from the two-key locks for individual store operations.
const LEADER_LOCK: i64 = 0x4158_4c4c_0000_0000;

pub(crate) struct LeaderConnection(PgConnection);

impl LeaderConnection {
    pub(crate) async fn connect(url: &str) -> sqlx::Result<Self> {
        // Closing this connection must end the session and release the lock. It must
        // never return to a pool.
        round_trip(PgConnection::connect(url)).await.map(Self)
    }

    pub(crate) async fn try_acquire(&mut self) -> sqlx::Result<bool> {
        round_trip(
            sqlx::query_scalar(
                "SELECT pg_try_advisory_lock($1 + oid::bigint)
                   FROM pg_catalog.pg_namespace
                  WHERE nspname = current_schema()",
            )
            .bind(LEADER_LOCK)
            .fetch_one(&mut self.0),
        )
        .await
    }

    pub(crate) async fn ping(&mut self) -> sqlx::Result<()> {
        // Taking the advisory lock again would increment its hold count. Probe the
        // existing session instead.
        round_trip(self.0.ping()).await
    }
}

async fn round_trip<T>(work: impl Future<Output = sqlx::Result<T>>) -> sqlx::Result<T> {
    tokio::time::timeout(TIMEOUT, work).await.map_err(|_| {
        sqlx::Error::Io(Error::new(
            ErrorKind::TimedOut,
            "leader connection timed out",
        ))
    })?
}
