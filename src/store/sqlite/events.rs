//! The readiness probe and the event outbox.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{ProjectId, SessionId};
use crate::store::{OutboxCursor, OutboxEvent, OutboxRow, StoreError, StoreResult};

use super::SqliteStore;
use super::common::ts;

impl SqliteStore {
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
        let in_scope = self.db.scope();
        let now = ts::enc(now);
        let mut tx = self.db.write().await?;
        let seq = sqlx::query_scalar(
            "INSERT INTO outbox (scope_id, kind, project_id, payload, created_at, published_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING seq",
        )
        .bind(in_scope)
        .bind(kind)
        .bind(project.map(|p| p.to_string()))
        .bind(payload.to_string())
        .bind(&now)
        .bind(&now)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(seq)
    }

    pub(super) async fn outbox_high_watermark(&self) -> StoreResult<i64> {
        let in_scope = self.db.scope();
        Ok(
            sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM outbox WHERE scope_id = ?1")
                .bind(in_scope)
                .fetch_one(&mut *self.db.read().await?)
                .await?,
        )
    }

    pub(super) async fn outbox_start_cursor(&self, lookback: i64) -> StoreResult<OutboxCursor> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "WITH high AS (
                 SELECT COALESCE(MAX(seq), 0) AS seq FROM outbox WHERE scope_id = ?1
             ), recent AS (
                 SELECT outbox.seq FROM outbox, high
                  WHERE outbox.scope_id = ?1
                    AND outbox.seq > high.seq - ?2 AND outbox.seq <= high.seq
             )
             SELECT high.seq AS high, recent.seq AS recent
               FROM high LEFT JOIN recent ON true ORDER BY recent.seq",
        )
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT seq, kind, payload, created_at FROM outbox
              WHERE scope_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )
        .bind(in_scope)
        .bind(after)
        .bind(i64::from(limit.max(1)))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                let payload: String = row.try_get("payload")?;
                Ok(OutboxRow {
                    seq: row.try_get("seq")?,
                    kind: row.try_get("kind")?,
                    payload: serde_json::from_str(&payload)
                        .map_err(|e| crate::store::StoreError::Corrupt(e.to_string()))?,
                    created_at: ts::dec(row.try_get("created_at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn outbox_listener(&self) -> StoreResult<Option<sqlx::postgres::PgListener>> {
        Ok(None)
    }

    pub(super) async fn prune_outbox(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let batch = i64::from(batch.max(1));
        let mut deleted = 0;
        loop {
            let mut tx = self.db.write().await?;
            let n = sqlx::query(
                "DELETE FROM outbox WHERE scope_id = ?1 AND rowid IN (
                     SELECT rowid FROM outbox
                      WHERE scope_id = ?1 AND created_at < ?2 LIMIT ?3)",
            )
            .bind(in_scope)
            .bind(ts::enc(before))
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
        let kinds = serde_json::to_string(kinds).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        let q = sqlx::query(
            "SELECT seq, kind, payload, created_at FROM outbox
              WHERE scope_id = ?1 AND created_at >= ?2 AND seq > ?6
                AND kind IN (SELECT value FROM json_each(?3))
                AND json_extract(payload, '$.session') = ?5
              ORDER BY seq LIMIT ?4",
        )
        .bind(self.db.scope())
        .bind(ts::enc(since))
        .bind(kinds)
        .bind(i64::from(limit))
        .bind(session.to_string())
        .bind(after_seq);
        let rows = q.fetch_all(&mut *self.db.read().await?).await?;
        rows.iter()
            .map(|row| {
                let payload: String = row.try_get("payload")?;
                Ok(OutboxEvent {
                    seq: row.try_get("seq")?,
                    kind: row.try_get("kind")?,
                    payload: serde_json::from_str(&payload)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                    created_at: ts::dec(&row.try_get::<String, _>("created_at")?)?,
                })
            })
            .collect()
    }
}
