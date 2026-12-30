//! Forge webhook dedupe and health buckets (see `store::webhooks`).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::macros::format_description;
use time::{Date, OffsetDateTime};

use crate::store::{
    QueuedWebhook, StoreError, StoreResult, WEBHOOK_CLAIM_STALE, WEBHOOK_LEASE, WebhookEnqueue,
    WebhookHealthRow, WebhookSettle, webhook_day,
};

use super::SqliteStore;
use super::common::{opt_ts, ts, uuid_of};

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
               AND forge_webhook_deliveries.body IS NULL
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

    pub(super) async fn enqueue_webhook_delivery(
        &self,
        w: &WebhookEnqueue<'_>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // A queued or done id is a duplicate; only a stale legacy claim (no body) is taken
        // over (the `WHERE` is the rule).
        let done = sqlx::query(
            "INSERT INTO forge_webhook_deliveries
                 (scope_id, forge, host, delivery_id, received_at, claimed_at, state, event,
                  body, hook_project, attempts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'processing', ?6, ?7, ?8, 0)
             ON CONFLICT (scope_id, forge, host, delivery_id) DO UPDATE SET
                 claimed_at = excluded.claimed_at, event = excluded.event,
                 body = excluded.body, hook_project = excluded.hook_project, attempts = 0,
                 lease_until = NULL, last_error = NULL
             WHERE forge_webhook_deliveries.state = 'processing'
               AND forge_webhook_deliveries.body IS NULL
               AND forge_webhook_deliveries.claimed_at < ?9",
        )
        .bind(in_scope)
        .bind(w.forge)
        .bind(w.host)
        .bind(w.delivery_id)
        .bind(ts::enc(w.now))
        .bind(w.event)
        .bind(w.body)
        .bind(w.hook_project.map(|p| p.to_string()))
        .bind(ts::enc(w.now - WEBHOOK_CLAIM_STALE))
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // SQLite has one writer, so the select and update in this transaction cannot race.
        let rows = sqlx::query(
            "UPDATE forge_webhook_deliveries
                SET lease_until = ?3, claimed_at = ?2, attempts = attempts + 1
              WHERE scope_id = ?1 AND rowid IN (
                  SELECT rowid FROM forge_webhook_deliveries
                   WHERE scope_id = ?1 AND state = 'processing' AND body IS NOT NULL
                     AND (lease_until IS NULL OR lease_until <= ?2)
                   ORDER BY received_at, delivery_id LIMIT ?4)
              RETURNING forge, host, delivery_id, event, body, hook_project, attempts,
                        received_at, last_error",
        )
        .bind(in_scope)
        .bind(ts::enc(now))
        .bind(ts::enc(now + WEBHOOK_LEASE))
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
                        .try_get::<Option<&str>, _>("hook_project")?
                        .map(uuid_of)
                        .transpose()?,
                    attempts: r.try_get("attempts")?,
                    received_at: ts::dec(r.try_get("received_at")?)?,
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE forge_webhook_deliveries SET lease_until = ?7
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND delivery_id = ?4
                AND attempts = ?5 AND state = 'processing' AND body IS NOT NULL
                AND lease_until > ?6",
        )
        .bind(in_scope)
        .bind(forge)
        .bind(host)
        .bind(delivery_id)
        .bind(attempts)
        .bind(ts::enc(now))
        .bind(ts::enc(now + WEBHOOK_LEASE))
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
        let in_scope = self.db.scope();
        let (state, lease, error) = match settle {
            WebhookSettle::Done => ("done", None, None),
            WebhookSettle::Retry { at, error } => ("processing", Some(ts::enc(*at)), Some(error)),
            WebhookSettle::Dead { error } => ("done", None, Some(error)),
        };
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE forge_webhook_deliveries
                SET state = ?6, lease_until = ?7, last_error = COALESCE(?8, last_error),
                    claimed_at = ?9,
                    body = CASE WHEN ?6 = 'done' THEN NULL ELSE body END
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND delivery_id = ?4
                AND attempts = ?5 AND state = 'processing' AND body IS NOT NULL",
        )
        .bind(in_scope)
        .bind(forge)
        .bind(host)
        .bind(delivery_id)
        .bind(attempts)
        .bind(state)
        .bind(lease)
        .bind(error)
        .bind(ts::enc(now))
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
                  WHERE scope_id = ?1 AND received_at < ?2
                    AND (state = 'done' OR body IS NULL) LIMIT ?3)",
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
