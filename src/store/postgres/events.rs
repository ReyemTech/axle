//! The readiness probe and the event outbox.

use time::OffsetDateTime;

use crate::domain::ProjectId;
use crate::store::StoreResult;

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
}
