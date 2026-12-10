//! Forge webhook dedupe and health buckets (see `store::webhooks`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::{Date, OffsetDateTime};

use crate::store::{
    StoreResult, WEBHOOK_CLAIM_STALE, WebhookHealthRow, WebhookRecord, webhook_day,
};

use super::PostgresStore;
use super::common::begin;

fn health_from(r: &PgRow) -> StoreResult<WebhookHealthRow> {
    Ok(WebhookHealthRow {
        forge: r.try_get("forge")?,
        host: r.try_get("host")?,
        source: r.try_get("source")?,
        day: r.try_get("day")?,
        accepted: r.try_get("accepted")?,
        ignored: r.try_get("ignored")?,
        duplicate: r.try_get("duplicate")?,
        bad_signature: r.try_get("bad_signature")?,
        unbound: r.try_get("unbound")?,
        parse: r.try_get("parse")?,
        last_event: r.try_get("last_event")?,
        last_ok_at: r.try_get("last_ok_at")?,
        last_failure_at: r.try_get("last_failure_at")?,
        last_failure_reason: r.try_get("last_failure_reason")?,
        updated_at: r.try_get("updated_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn claim_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        // One upsert: a new id is claimed; an existing one only when its `processing` claim
        // has gone stale (the `WHERE` is the rule).
        let done = sqlx::query(
            "INSERT INTO forge_webhook_deliveries
                 (forge, host, delivery_id, received_at, claimed_at, state)
             VALUES ($1, $2, $3, $4, $4, 'processing')
             ON CONFLICT (scope_id, forge, host, delivery_id) DO UPDATE SET
                 claimed_at = excluded.claimed_at
             WHERE forge_webhook_deliveries.state = 'processing'
               AND forge_webhook_deliveries.claimed_at < $5",
        )
        .bind(forge)
        .bind(host)
        .bind(delivery_id)
        .bind(now)
        .bind(now - WEBHOOK_CLAIM_STALE)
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
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "UPDATE forge_webhook_deliveries SET state = 'done', claimed_at = $4
              WHERE forge = $1 AND host = $2 AND delivery_id = $3",
        )
        .bind(forge)
        .bind(host)
        .bind(delivery_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn record_webhook(&self, r: &WebhookRecord<'_>) -> StoreResult<()> {
        let verified = r.outcome.verified();
        let ok_at = verified.then_some(r.now);
        let failure_at = (!verified).then_some(r.now);
        let event = if verified { r.event } else { None };
        let reason = (!verified).then(|| r.outcome.as_str());
        let mut tx = begin(&self.db).await?;
        // One upsert: the `CASE`s pick the outcome's counter; the last-* columns move only
        // when this delivery sets them.
        sqlx::query(
            "INSERT INTO forge_webhook_health
                 (forge, host, source, day, accepted, ignored, duplicate, bad_signature,
                  unbound, parse, last_event, last_ok_at, last_failure_at, last_failure_reason,
                  updated_at)
             VALUES ($1, $2, $3, $4,
                     CASE WHEN $5 = 'accepted' THEN 1 ELSE 0 END,
                     CASE WHEN $5 = 'ignored' THEN 1 ELSE 0 END,
                     CASE WHEN $5 = 'duplicate' THEN 1 ELSE 0 END,
                     CASE WHEN $5 = 'bad_signature' THEN 1 ELSE 0 END,
                     CASE WHEN $5 = 'unbound' THEN 1 ELSE 0 END,
                     CASE WHEN $5 = 'parse' THEN 1 ELSE 0 END,
                     $6, $7, $8, $9, $10)
             ON CONFLICT (scope_id, forge, host, source, day) DO UPDATE SET
                 accepted = forge_webhook_health.accepted + excluded.accepted,
                 ignored = forge_webhook_health.ignored + excluded.ignored,
                 duplicate = forge_webhook_health.duplicate + excluded.duplicate,
                 bad_signature = forge_webhook_health.bad_signature + excluded.bad_signature,
                 unbound = forge_webhook_health.unbound + excluded.unbound,
                 parse = forge_webhook_health.parse + excluded.parse,
                 last_event = COALESCE(excluded.last_event, forge_webhook_health.last_event),
                 last_ok_at = COALESCE(excluded.last_ok_at, forge_webhook_health.last_ok_at),
                 last_failure_at =
                     COALESCE(excluded.last_failure_at, forge_webhook_health.last_failure_at),
                 last_failure_reason = COALESCE(excluded.last_failure_reason,
                                                forge_webhook_health.last_failure_reason),
                 updated_at = excluded.updated_at",
        )
        .bind(r.forge)
        .bind(r.host)
        .bind(r.source)
        .bind(webhook_day(r.now))
        .bind(r.outcome.as_str())
        .bind(event)
        .bind(ok_at)
        .bind(failure_at)
        .bind(reason)
        .bind(r.now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn webhook_health(
        &self,
        forge: &str,
        since: Date,
    ) -> StoreResult<Vec<WebhookHealthRow>> {
        let rows = sqlx::query(
            "SELECT forge, host, source, day, accepted, ignored, duplicate, bad_signature,
                    unbound, parse, last_event, last_ok_at, last_failure_at,
                    last_failure_reason, updated_at
               FROM forge_webhook_health
              WHERE forge = $1 AND day >= $2
              ORDER BY host, source, day",
        )
        .bind(forge)
        .bind(since)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(health_from).collect()
    }

    pub(super) async fn prune_webhook_log(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<u64> {
        let batch = i64::from(batch.max(1));
        let mut tx = begin(&self.db).await?;
        let deliveries = sqlx::query(
            "DELETE FROM forge_webhook_deliveries WHERE ctid IN (
                 SELECT ctid FROM forge_webhook_deliveries
                  WHERE scope_id = axl_current_scope() AND received_at < $1 LIMIT $2)",
        )
        .bind(before)
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let buckets = sqlx::query(
            "DELETE FROM forge_webhook_health WHERE ctid IN (
                 SELECT ctid FROM forge_webhook_health
                  WHERE scope_id = axl_current_scope() AND day < $1 LIMIT $2)",
        )
        .bind(webhook_day(before))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(deliveries + buckets)
    }
}
