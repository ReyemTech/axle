//! The readiness probe and the event outbox.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{ProjectId, SessionId};
use crate::store::{OutboxCursor, OutboxEvent, OutboxRow, StoreResult};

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
    ) -> StoreResult<i64> {
        let mut tx = self.db.write().await?;
        // Sequences are allocated before commit, so concurrent inserts can become visible
        // out of sequence order. Serialize outbox commits per scope before allocating the
        // sequence; the relay can then advance its cursor without losing a late commit.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(axl_current_scope()::text, 0))")
            .execute(&mut *tx)
            .await?;
        let seq: i64 = sqlx::query_scalar(
            "INSERT INTO outbox (kind, project_id, payload, created_at, published_at)
             VALUES ($1, $2, $3::jsonb, $4, $4) RETURNING seq",
        )
        .bind(kind)
        .bind(project.map(|p| p.as_uuid()))
        .bind(payload.to_string())
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        let channel = format!(
            "axl_events_{}",
            self.db.scope_id().to_string().replace('-', "")
        );
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(channel)
            .bind(seq.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(seq)
    }

    pub(super) async fn outbox_high_watermark(&self) -> StoreResult<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) FROM outbox WHERE scope_id = axl_current_scope()",
        )
        .fetch_one(&mut *self.db.read().await?)
        .await?)
    }

    pub(super) async fn outbox_start_cursor(&self, lookback: i64) -> StoreResult<OutboxCursor> {
        let rows = sqlx::query(
            "WITH high AS (
                 SELECT COALESCE(MAX(seq), 0) AS seq FROM outbox
                  WHERE scope_id = axl_current_scope()
             ), recent AS (
                 SELECT outbox.seq FROM outbox, high
                  WHERE outbox.scope_id = axl_current_scope()
                    AND outbox.seq > high.seq - $1 AND outbox.seq <= high.seq
             )
             SELECT high.seq AS high, recent.seq AS recent
               FROM high LEFT JOIN recent ON true ORDER BY recent.seq",
        )
        .bind(lookback.max(0))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let high_watermark = rows
            .first()
            .map(|row| row.try_get::<i64, _>("high"))
            .transpose()?
            .unwrap_or(0);
        let recent = rows
            .iter()
            .filter_map(|row| row.try_get::<Option<i64>, _>("recent").transpose())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(OutboxCursor {
            high_watermark,
            recent,
        })
    }

    pub(super) async fn relay_outbox_since(
        &self,
        after: i64,
        limit: u32,
    ) -> StoreResult<Vec<OutboxRow>> {
        let rows = sqlx::query(
            "SELECT seq, kind, payload, created_at FROM outbox
              WHERE scope_id = axl_current_scope() AND seq > $1
              ORDER BY seq LIMIT $2",
        )
        .bind(after)
        .bind(i64::from(limit.max(1)))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(OutboxRow {
                    seq: row.try_get("seq")?,
                    kind: row.try_get("kind")?,
                    payload: row.try_get("payload")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn outbox_listener(&self) -> StoreResult<Option<sqlx::postgres::PgListener>> {
        let channel = format!(
            "axl_events_{}",
            self.db.scope_id().to_string().replace('-', "")
        );
        let mut listener = self.db.listener().await?;
        listener.listen(&channel).await?;
        Ok(Some(listener))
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
