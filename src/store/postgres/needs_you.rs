//! Needs you: the cards the human snoozed or dismissed (`needs_you_hides`).

use sqlx::Row;

use crate::domain::{TaskEvent, TaskId};
use crate::store::{NeedsYouHide, StoreResult};

use super::PostgresStore;
use super::common::insert_event;

impl PostgresStore {
    pub(super) async fn set_needs_you_hide(
        &self,
        hide: &NeedsYouHide,
        event: Option<&TaskEvent>,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO needs_you_hides (card_key, fingerprint, until, created_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (scope_id, card_key) DO UPDATE SET fingerprint = excluded.fingerprint,
                 until = excluded.until, created_at = excluded.created_at",
        )
        .bind(&hide.card_key)
        .bind(&hide.fingerprint)
        .bind(hide.until)
        .bind(hide.created_at)
        .execute(&mut *tx)
        .await?;
        if let Some(e) = event {
            insert_event(&mut tx, e, None).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn clear_needs_you_hide(
        &self,
        card_key: &str,
        event: Option<&TaskEvent>,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let gone = sqlx::query("DELETE FROM needs_you_hides WHERE card_key = $1")
            .bind(card_key)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        if gone && let Some(e) = event {
            insert_event(&mut tx, e, None).await?;
        }
        tx.commit().await?;
        Ok(gone)
    }

    pub(super) async fn needs_you_hides(&self) -> StoreResult<Vec<NeedsYouHide>> {
        let rows = sqlx::query(
            "SELECT card_key, fingerprint, until, created_at FROM needs_you_hides
              ORDER BY card_key",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(NeedsYouHide {
                    card_key: r.try_get("card_key")?,
                    fingerprint: r.try_get("fingerprint")?,
                    until: r.try_get("until")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn prune_needs_you_hides(&self, stale: &[NeedsYouHide]) -> StoreResult<u64> {
        if stale.is_empty() {
            return Ok(0);
        }
        let mut tx = self.db.write().await?;
        let mut n = 0;
        for h in stale {
            n += sqlx::query("DELETE FROM needs_you_hides WHERE card_key = $1 AND created_at = $2")
                .bind(&h.card_key)
                .bind(h.created_at)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }
        tx.commit().await?;
        Ok(n)
    }

    pub(super) async fn task_titles(&self, ids: &[TaskId]) -> StoreResult<Vec<(TaskId, String)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<uuid::Uuid> = ids.iter().map(|t| t.as_uuid()).collect();
        sqlx::query("SELECT id, title FROM tasks WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|r| {
                Ok((
                    r.try_get::<uuid::Uuid, _>("id")?.into(),
                    r.try_get("title")?,
                ))
            })
            .collect()
    }
}
