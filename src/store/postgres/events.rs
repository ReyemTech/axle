//! The readiness probe and the event outbox.

use time::OffsetDateTime;

use crate::domain::{ProjectId, SessionId};
use crate::store::{OutboxEvent, StoreResult};
use sqlx::Row;

use super::PostgresStore;

impl PostgresStore {
    pub(super) async fn ping(&self) -> StoreResult<()> {
        sqlx::query("SELECT 1")
            .execute(&mut *self.db.read().await?)
            .await?;
        Ok(())
    }

    pub(super) async fn insert_outbox(
        &self,
        kind: &str,
        project: Option<ProjectId>,
        payload: &serde_json::Value,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO outbox (kind, project_id, payload, created_at, published_at)
             VALUES ($1, $2, $3::jsonb, $4, $4)",
        )
        .bind(kind)
        .bind(project.map(|p| p.as_uuid()))
        .bind(payload.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn prune_outbox(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<u64> {
        let batch = i64::from(batch.max(1));
        let mut deleted = 0;
        loop {
            let mut tx = self.db.write().await?;
            let n = sqlx::query(
                "DELETE FROM outbox WHERE ctid IN (
                     SELECT ctid FROM outbox
                      WHERE scope_id = axl_current_scope() AND created_at < $1 LIMIT $2)",
            )
            .bind(before)
            .bind(batch)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
            deleted += n;
            if n < batch as u64 {
                return Ok(deleted);
            }
        }
    }

    pub(super) async fn outbox_since(
        &self,
        session: SessionId,
        kinds: &[&str],
        since: OffsetDateTime,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<OutboxEvent>> {
        let kinds: Vec<String> = kinds.iter().map(|k| (*k).to_string()).collect();
        let rows = sqlx::query(
            "SELECT seq, kind, payload::text AS payload, created_at FROM outbox
              WHERE scope_id = axl_current_scope() AND created_at >= $1 AND kind = ANY($2)
                AND seq > $5
                AND payload->>'session' = $4
              ORDER BY seq LIMIT $3",
        )
        .bind(since)
        .bind(&kinds)
        .bind(i64::from(limit))
        .bind(session.to_string())
        .bind(after_seq)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                let payload: String = row.try_get("payload")?;
                Ok(OutboxEvent {
                    seq: row.try_get("seq")?,
                    kind: row.try_get("kind")?,
                    payload: serde_json::from_str(&payload)
                        .map_err(|e| crate::store::StoreError::Corrupt(e.to_string()))?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect()
    }
}
