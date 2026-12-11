//! Needs you: the cards the human snoozed or dismissed (`needs_you_hides`).

use sqlx::Row;

use crate::domain::{TaskEvent, TaskId};
use crate::store::{NeedsYouHide, StoreResult};

use super::SqliteStore;
use super::common::{insert_event, opt_ts, ts, uuid_of};

impl SqliteStore {
    pub(super) async fn set_needs_you_hide(
        &self,
        hide: &NeedsYouHide,
        event: Option<&TaskEvent>,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO needs_you_hides (scope_id, card_key, fingerprint, until, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (scope_id, card_key) DO UPDATE SET fingerprint = excluded.fingerprint,
                 until = excluded.until, created_at = excluded.created_at",
        )
        .bind(in_scope)
        .bind(&hide.card_key)
        .bind(&hide.fingerprint)
        .bind(hide.until.map(ts::enc))
        .bind(ts::enc(hide.created_at))
        .execute(&mut *tx)
        .await?;
        if let Some(e) = event {
            insert_event(&mut tx, in_scope, e, None).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn clear_needs_you_hide(
        &self,
        card_key: &str,
        event: Option<&TaskEvent>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let gone = sqlx::query("DELETE FROM needs_you_hides WHERE scope_id = ?1 AND card_key = ?2")
            .bind(in_scope)
            .bind(card_key)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        if gone && let Some(e) = event {
            insert_event(&mut tx, in_scope, e, None).await?;
        }
        tx.commit().await?;
        Ok(gone)
    }

    pub(super) async fn needs_you_hides(&self) -> StoreResult<Vec<NeedsYouHide>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT card_key, fingerprint, until, created_at FROM needs_you_hides
             WHERE scope_id = ?1
              ORDER BY card_key",
        )
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                let created: String = r.try_get("created_at")?;
                Ok(NeedsYouHide {
                    card_key: r.try_get("card_key")?,
                    fingerprint: r.try_get("fingerprint")?,
                    until: opt_ts(r, "until")?,
                    created_at: ts::dec(&created)?,
                })
            })
            .collect()
    }

    pub(super) async fn prune_needs_you_hides(&self, stale: &[NeedsYouHide]) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        if stale.is_empty() {
            return Ok(0);
        }
        let mut tx = self.db.write().await?;
        let mut n = 0;
        for h in stale {
            n += sqlx::query(
                "DELETE FROM needs_you_hides WHERE scope_id = ?1 AND card_key = ?2
                              AND created_at = ?3",
            )
            .bind(in_scope)
            .bind(&h.card_key)
            .bind(ts::enc(h.created_at))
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
        let listed = serde_json::to_string(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>())
            .expect("strings serialize");
        sqlx::query(
            "SELECT id, title FROM tasks
              WHERE scope_id = ?1 AND id IN (SELECT value FROM json_each(?2))",
        )
        .bind(self.db.scope())
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| {
            Ok((
                uuid_of(&r.try_get::<String, _>("id")?)?,
                r.try_get("title")?,
            ))
        })
        .collect()
    }
}
