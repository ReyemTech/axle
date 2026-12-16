//! Webhook patch drift counters (see `store::patch_drift`).

use sqlx::Row;
use time::Date;

use crate::store::{PatchDriftRow, PatchDriftWrite, StoreResult};

use super::PostgresStore;
use super::common::begin;

impl PostgresStore {
    pub(super) async fn record_patch_drift(&self, rows: &[PatchDriftWrite<'_>]) -> StoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut tx = begin(&self.db).await?;
        for w in rows {
            sqlx::query(
                "INSERT INTO engine_patch_drift (day, field, event, patched, confirmed, corrected)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (scope_id, day, field, event) DO UPDATE SET
                     patched = engine_patch_drift.patched + excluded.patched,
                     confirmed = engine_patch_drift.confirmed + excluded.confirmed,
                     corrected = engine_patch_drift.corrected + excluded.corrected",
            )
            .bind(w.day)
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
        let rows = sqlx::query(
            "SELECT day, field, event, patched, confirmed, corrected FROM engine_patch_drift
              WHERE day >= $1 ORDER BY day, field, event",
        )
        .bind(since)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(PatchDriftRow {
                    day: r.try_get("day")?,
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
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query("DELETE FROM engine_patch_drift WHERE day < $1")
            .bind(before)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(n)
    }
}
