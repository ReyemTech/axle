//! The readiness probe and the event outbox.

use time::OffsetDateTime;

use crate::domain::ProjectId;
use crate::store::StoreResult;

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
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let now = ts::enc(now);
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO outbox (scope_id, kind, project_id, payload, created_at, published_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(in_scope)
        .bind(kind)
        .bind(project.map(|p| p.to_string()))
        .bind(payload.to_string())
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
