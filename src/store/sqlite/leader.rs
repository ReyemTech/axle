//! The leader heartbeat (`store::leader`): one unscoped row for the whole database. SQLite
//! has no election, but both backends keep the same store behaviour.

use sqlx::Row;
use time::OffsetDateTime;

use super::SqliteStore;
use super::common::ts;
use crate::store::{LeaderHeartbeat, StoreResult};

impl SqliteStore {
    pub(super) async fn write_leader_heartbeat(
        &self,
        holder: &str,
        beat_at: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO leader_heartbeat /* unscoped: one leader per database */
                    (id, holder, beat_at) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET holder = excluded.holder, beat_at = excluded.beat_at",
        )
        .bind(holder)
        .bind(ts::enc(beat_at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn leader_heartbeat(&self) -> StoreResult<Option<LeaderHeartbeat>> {
        let row = sqlx::query(
            "SELECT holder, beat_at FROM leader_heartbeat /* unscoped: one leader per database */
              WHERE id = 1",
        )
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(LeaderHeartbeat {
                holder: r.try_get("holder")?,
                beat_at: ts::dec(r.try_get("beat_at")?)?,
            })
        })
        .transpose()
    }
}
