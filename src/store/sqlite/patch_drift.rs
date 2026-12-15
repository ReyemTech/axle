//! Webhook patch drift counters (see `store::patch_drift`).

use sqlx::Row;
use time::Date;
use time::macros::format_description;

use crate::store::{PatchDriftRow, PatchDriftWrite, StoreError, StoreResult};

use super::SqliteStore;

const DAY: &[time::format_description::BorrowedFormatItem<'static>] =
    format_description!("[year]-[month]-[day]");

fn day_enc(d: Date) -> String {
    d.format(DAY).expect("date formats")
}

impl SqliteStore {
    pub(super) async fn record_patch_drift(&self, rows: &[PatchDriftWrite<'_>]) -> StoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        for w in rows {
            sqlx::query(
                "INSERT INTO engine_patch_drift
                     (scope_id, day, field, event, patched, confirmed, corrected)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (scope_id, day, field, event) DO UPDATE SET
                     patched = engine_patch_drift.patched + excluded.patched,
                     confirmed = engine_patch_drift.confirmed + excluded.confirmed,
                     corrected = engine_patch_drift.corrected + excluded.corrected",
            )
            .bind(in_scope)
            .bind(day_enc(w.day))
            .bind(w.field)
            .bind(w.event)
            .bind(w.patched)
            .bind(w.confirmed)
            .bind(w.corrected)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn patch_drift(&self, since: Date) -> StoreResult<Vec<PatchDriftRow>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT day, field, event, patched, confirmed, corrected FROM engine_patch_drift
              WHERE scope_id = ?1 AND day >= ?2 ORDER BY day, field, event",
        )
        .bind(in_scope)
        .bind(day_enc(since))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                let day: String = r.try_get("day")?;
                Ok(PatchDriftRow {
                    day: Date::parse(&day, DAY)
                        .map_err(|e| StoreError::Corrupt(format!("{day}: {e}")))?,
                    field: r.try_get("field")?,
                    event: r.try_get("event")?,
                    patched: r.try_get("patched")?,
                    confirmed: r.try_get("confirmed")?,
                    corrected: r.try_get("corrected")?,
                })
            })
            .collect()
    }

    pub(super) async fn prune_patch_drift(&self, before: Date) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query("DELETE FROM engine_patch_drift WHERE scope_id = ?1 AND day < ?2")
            .bind(in_scope)
            .bind(day_enc(before))
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(n)
    }
}
