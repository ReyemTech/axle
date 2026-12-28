//! Forge webhook dedupe and health buckets (see `store::webhooks`).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::macros::format_description;
use time::{Date, OffsetDateTime};

use crate::store::{StoreError, StoreResult, WEBHOOK_CLAIM_STALE, WebhookHealthRow, webhook_day};

use super::SqliteStore;
use super::common::{opt_ts, ts};

const DAY: &[time::format_description::BorrowedFormatItem<'static>] =
    format_description!("[year]-[month]-[day]");

fn day_enc(d: Date) -> String {
    d.format(DAY).expect("date formats")
}

fn day_dec(s: &str) -> StoreResult<Date> {
    Date::parse(s, DAY).map_err(|e| StoreError::Corrupt(format!("{s}: {e}")))
}

fn health_from(r: &SqliteRow) -> StoreResult<WebhookHealthRow> {
    Ok(WebhookHealthRow {
        forge: r.try_get("forge")?,
        host: r.try_get("host")?,
        source: r.try_get("source")?,
        day: day_dec(r.try_get("day")?)?,
        accepted: r.try_get("accepted")?,
        ignored: r.try_get("ignored")?,
        duplicate: r.try_get("duplicate")?,
        bad_signature: r.try_get("bad_signature")?,
        unbound: r.try_get("unbound")?,
        parse: r.try_get("parse")?,
        last_event: r.try_get("last_event")?,
        last_ok_at: opt_ts(r, "last_ok_at")?,
        last_failure_at: opt_ts(r, "last_failure_at")?,
        last_failure_reason: r.try_get("last_failure_reason")?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

impl SqliteStore {
    pub(super) async fn claim_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One upsert: a new id is claimed; an existing one only when its `processing` claim
        // has gone stale (the `WHERE` is the rule).
        let done = sqlx::query(
            "INSERT INTO forge_webhook_deliveries
                 (scope_id, forge, host, delivery_id, received_at, claimed_at, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'processing')
             ON CONFLICT (scope_id, forge, host, delivery_id) DO UPDATE SET
                 claimed_at = excluded.claimed_at
             WHERE forge_webhook_deliveries.state = 'processing'
               AND forge_webhook_deliveries.claimed_at < ?6",
        )
        .bind(in_scope)
        .bind(forge)
        .bind(host)
        .bind(delivery_id)
        .bind(ts::enc(now))
        .bind(ts::enc(now - WEBHOOK_CLAIM_STALE))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn finish_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE forge_webhook_deliveries SET state = 'done', claimed_at = ?5
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND delivery_id = ?4",
        )
        .bind(in_scope)
        .bind(forge)
        .bind(host)
        .bind(delivery_id)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn add_webhook_health(&self, rows: &[WebhookHealthRow]) -> StoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One upsert per bucket: the counters add; each last-* time (and the event or reason
        // paired with it) moves only to a later one, so a batch from another replica that
        // lands after a newer one cannot turn it back.
        for r in rows {
            sqlx::query(
                "INSERT INTO forge_webhook_health
                     (scope_id, forge, host, source, day, accepted, ignored, duplicate,
                      bad_signature, unbound, parse, last_event, last_ok_at, last_failure_at,
                      last_failure_reason, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                 ON CONFLICT (scope_id, forge, host, source, day) DO UPDATE SET
                     accepted = forge_webhook_health.accepted + excluded.accepted,
                     ignored = forge_webhook_health.ignored + excluded.ignored,
                     duplicate = forge_webhook_health.duplicate + excluded.duplicate,
                     bad_signature = forge_webhook_health.bad_signature + excluded.bad_signature,
                     unbound = forge_webhook_health.unbound + excluded.unbound,
                     parse = forge_webhook_health.parse + excluded.parse,
                     last_event = CASE WHEN (excluded.last_ok_at IS NOT NULL AND (forge_webhook_health.last_ok_at IS NULL OR excluded.last_ok_at >= forge_webhook_health.last_ok_at))
                         THEN COALESCE(excluded.last_event, forge_webhook_health.last_event)
                         ELSE forge_webhook_health.last_event END,
                     last_ok_at = CASE WHEN (excluded.last_ok_at IS NOT NULL AND (forge_webhook_health.last_ok_at IS NULL OR excluded.last_ok_at >= forge_webhook_health.last_ok_at))
                         THEN excluded.last_ok_at ELSE forge_webhook_health.last_ok_at END,
                     last_failure_reason = CASE WHEN (excluded.last_failure_at IS NOT NULL AND (forge_webhook_health.last_failure_at IS NULL OR excluded.last_failure_at >= forge_webhook_health.last_failure_at))
                         THEN COALESCE(excluded.last_failure_reason, forge_webhook_health.last_failure_reason)
                         ELSE forge_webhook_health.last_failure_reason END,
                     last_failure_at = CASE WHEN (excluded.last_failure_at IS NOT NULL AND (forge_webhook_health.last_failure_at IS NULL OR excluded.last_failure_at >= forge_webhook_health.last_failure_at))
                         THEN excluded.last_failure_at ELSE forge_webhook_health.last_failure_at END,
                     updated_at = CASE WHEN (excluded.updated_at IS NOT NULL AND (forge_webhook_health.updated_at IS NULL OR excluded.updated_at >= forge_webhook_health.updated_at))
                         THEN excluded.updated_at ELSE forge_webhook_health.updated_at END",
            )
            .bind(in_scope)
            .bind(&r.forge)
            .bind(&r.host)
            .bind(&r.source)
            .bind(day_enc(r.day))
            .bind(r.accepted)
            .bind(r.ignored)
            .bind(r.duplicate)
            .bind(r.bad_signature)
            .bind(r.unbound)
            .bind(r.parse)
            .bind(&r.last_event)
            .bind(r.last_ok_at.map(ts::enc))
            .bind(r.last_failure_at.map(ts::enc))
            .bind(&r.last_failure_reason)
            .bind(ts::enc(r.updated_at))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn webhook_health(
        &self,
        forge: &str,
        since: Date,
    ) -> StoreResult<Vec<WebhookHealthRow>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT forge, host, source, day, accepted, ignored, duplicate, bad_signature,
                    unbound, parse, last_event, last_ok_at, last_failure_at,
                    last_failure_reason, updated_at
               FROM forge_webhook_health
              WHERE scope_id = ?1 AND forge = ?2 AND day >= ?3
              ORDER BY host, source, day",
        )
        .bind(in_scope)
        .bind(forge)
        .bind(day_enc(since))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(health_from).collect()
    }

    pub(super) async fn prune_webhook_log(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let batch = i64::from(batch.max(1));
        let mut tx = self.db.write().await?;
        let deliveries = sqlx::query(
            "DELETE FROM forge_webhook_deliveries WHERE scope_id = ?1 AND rowid IN (
                 SELECT rowid FROM forge_webhook_deliveries
                  WHERE scope_id = ?1 AND received_at < ?2 LIMIT ?3)",
        )
        .bind(in_scope)
        .bind(ts::enc(before))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let buckets = sqlx::query(
            "DELETE FROM forge_webhook_health WHERE scope_id = ?1 AND rowid IN (
                 SELECT rowid FROM forge_webhook_health
                  WHERE scope_id = ?1 AND day < ?2 LIMIT ?3)",
        )
        .bind(in_scope)
        .bind(day_enc(webhook_day(before)))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(deliveries + buckets)
    }
}
