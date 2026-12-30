//! Forge webhook dedupe and health buckets (see `store::webhooks`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::{Date, OffsetDateTime};

use uuid::Uuid;

use crate::store::{
    QueuedWebhook, StoreResult, WEBHOOK_CLAIM_STALE, WEBHOOK_LEASE, WebhookEnqueue,
    WebhookHealthRow, WebhookSettle, webhook_day,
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
               AND forge_webhook_deliveries.body IS NULL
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

    pub(super) async fn enqueue_webhook_delivery(
        &self,
        w: &WebhookEnqueue<'_>,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        // A queued or done id is a duplicate; only a stale legacy claim (no body) is taken
        // over (the `WHERE` is the rule).
        let done = sqlx::query(
            "INSERT INTO forge_webhook_deliveries
                 (forge, host, delivery_id, received_at, claimed_at, state, event, body,
                  hook_project, attempts)
             VALUES ($1, $2, $3, $4, $4, 'processing', $5, $6, $7, 0)
             ON CONFLICT (scope_id, forge, host, delivery_id) DO UPDATE SET
                 claimed_at = excluded.claimed_at, event = excluded.event,
                 body = excluded.body, hook_project = excluded.hook_project, attempts = 0,
                 lease_until = NULL, last_error = NULL
             WHERE forge_webhook_deliveries.state = 'processing'
               AND forge_webhook_deliveries.body IS NULL
               AND forge_webhook_deliveries.claimed_at < $8",
        )
        .bind(w.forge)
        .bind(w.host)
        .bind(w.delivery_id)
        .bind(w.now)
        .bind(w.event)
        .bind(w.body)
        .bind(w.hook_project.map(|p| p.as_uuid()))
        .bind(w.now - WEBHOOK_CLAIM_STALE)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn claim_webhook_deliveries(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<QueuedWebhook>> {
        let mut tx = begin(&self.db).await?;
        // `SKIP LOCKED`: concurrent workers take disjoint rows instead of waiting. The pick
        // is a CTE so it runs once (an `IN (SELECT ... LIMIT)` may be rescanned past it).
        let rows = sqlx::query(
            "WITH picked AS (
                 SELECT scope_id, forge, host, delivery_id FROM forge_webhook_deliveries
                  WHERE scope_id = axl_current_scope() AND state = 'processing'
                    AND body IS NOT NULL AND (lease_until IS NULL OR lease_until <= $1)
                  ORDER BY received_at, delivery_id LIMIT $3
                  FOR UPDATE SKIP LOCKED)
             UPDATE forge_webhook_deliveries d
                SET lease_until = $2, claimed_at = $1, attempts = d.attempts + 1
               FROM picked p
              WHERE d.scope_id = p.scope_id AND d.forge = p.forge AND d.host = p.host
                AND d.delivery_id = p.delivery_id
              RETURNING d.forge, d.host, d.delivery_id, d.event, d.body, d.hook_project,
                        d.attempts, d.received_at, d.last_error",
        )
        .bind(now)
        .bind(now + WEBHOOK_LEASE)
        .bind(i64::from(limit.max(1)))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut out = rows
            .iter()
            .map(|r| {
                Ok(QueuedWebhook {
                    forge: r.try_get("forge")?,
                    host: r.try_get("host")?,
                    delivery_id: r.try_get("delivery_id")?,
                    event: r.try_get::<Option<String>, _>("event")?.unwrap_or_default(),
                    body: r.try_get("body")?,
                    hook_project: r
                        .try_get::<Option<Uuid>, _>("hook_project")?
                        .map(Into::into),
                    attempts: i64::from(r.try_get::<i32, _>("attempts")?),
                    received_at: r.try_get("received_at")?,
                    last_error: r.try_get("last_error")?,
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;
        // `RETURNING` keeps no order.
        out.sort_by(|a, b| (a.received_at, &a.delivery_id).cmp(&(b.received_at, &b.delivery_id)));
        Ok(out)
    }

    pub(super) async fn renew_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let attempts = i32::try_from(attempts).unwrap_or(i32::MAX);
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE forge_webhook_deliveries SET lease_until = $6
              WHERE forge = $1 AND host = $2 AND delivery_id = $3
                AND attempts = $4 AND state = 'processing' AND body IS NOT NULL
                AND lease_until > $5",
        )
        .bind(forge)
        .bind(host)
        .bind(delivery_id)
        .bind(attempts)
        .bind(now)
        .bind(now + WEBHOOK_LEASE)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn settle_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        settle: &WebhookSettle,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let (state, lease, error) = match settle {
            WebhookSettle::Done => ("done", None, None),
            WebhookSettle::Retry { at, error } => ("processing", Some(*at), Some(error)),
            WebhookSettle::Dead { error } => ("done", None, Some(error)),
        };
        let attempts = i32::try_from(attempts).unwrap_or(i32::MAX);
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE forge_webhook_deliveries
                SET state = $5, lease_until = $6, last_error = COALESCE($7, last_error),
                    claimed_at = $8,
                    body = CASE WHEN $5 = 'done' THEN NULL ELSE body END
              WHERE forge = $1 AND host = $2 AND delivery_id = $3
                AND attempts = $4 AND state = 'processing' AND body IS NOT NULL",
        )
        .bind(forge)
        .bind(host)
        .bind(delivery_id)
        .bind(attempts)
        .bind(state)
        .bind(lease)
        .bind(error)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn add_webhook_health(&self, rows: &[WebhookHealthRow]) -> StoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut tx = begin(&self.db).await?;
        // One upsert per bucket: the counters add; each last-* time (and the event or reason
        // paired with it) moves only to a later one, so a batch from another replica that
        // lands after a newer one cannot turn it back.
        for r in rows {
            sqlx::query(
                "INSERT INTO forge_webhook_health
                     (forge, host, source, day, accepted, ignored, duplicate, bad_signature,
                      unbound, parse, last_event, last_ok_at, last_failure_at, last_failure_reason,
                      updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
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
            .bind(&r.forge)
            .bind(&r.host)
            .bind(&r.source)
            .bind(r.day)
            .bind(r.accepted)
            .bind(r.ignored)
            .bind(r.duplicate)
            .bind(r.bad_signature)
            .bind(r.unbound)
            .bind(r.parse)
            .bind(&r.last_event)
            .bind(r.last_ok_at)
            .bind(r.last_failure_at)
            .bind(&r.last_failure_reason)
            .bind(r.updated_at)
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
                  WHERE scope_id = axl_current_scope() AND received_at < $1
                    AND (state = 'done' OR body IS NULL) LIMIT $2)",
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
