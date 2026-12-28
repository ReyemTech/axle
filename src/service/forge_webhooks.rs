//! Forge webhook health: the summary the UI shows and the engine schedules by, the
//! reconcile interval it picks, and the hourly prune of the webhook log.
//!
//! **Healthy** (per scope and forge): a verified delivery (accepted, ignored, duplicate or
//! unbound) arrived within `WEBHOOK_HEALTHY_WINDOW`, and no `bad_signature` or `parse`
//! failure is newer than the latest verified one. While webhooks are healthy the engine
//! reconciles every `AXL_ENGINE_RECONCILE_SECS`; otherwise at most every
//! `AXL_GITHUB_POLL_SECS`, the old poller's own interval.

use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;

use crate::clock::Clock;
use crate::http::Shutdown;
use crate::store::{
    Store, StoreResult, WEBHOOK_PRUNE_BATCH, WebhookHealthRow, WebhookRecord, webhook_day,
};

/// How recent the last verified delivery must be for webhooks to count as healthy.
pub const WEBHOOK_HEALTHY_WINDOW: time::Duration = time::Duration::hours(24);
/// How often the webhook log is pruned.
pub const WEBHOOK_PRUNE_EVERY: Duration = Duration::from_secs(3600);

/// How often a replica writes its buffered webhook health counts (`WebhookHealthBuffer`).
pub const WEBHOOK_HEALTH_FLUSH_EVERY: Duration = Duration::from_secs(5);
/// The most buckets a buffer holds; changes to further buckets are dropped (and counted in
/// the next flush's log line) until a write empties it.
const HEALTH_BUFFER_MAX: usize = 10_000;

type BucketKey = (String, String, String, time::Date);

fn bucket_key(r: &WebhookHealthRow) -> BucketKey {
    (r.forge.clone(), r.host.clone(), r.source.clone(), r.day)
}

/// A replica's webhook health counts between writes: the forge webhook counts each delivery
/// here, in memory, and the `webhook-health-flush` job writes every bucket's change in one
/// transaction (`Store::add_webhook_health`) every `WEBHOOK_HEALTH_FLUSH_EVERY` and once more
/// at a graceful shutdown. So a webhook request makes no write of its own. The owner's
/// views (`/ui/admin`, `GET /v1/admin/github/status`) flush their replica's buffer before
/// they read; other readers, and other replicas' deliveries, lag by up to one interval
/// (nothing that reads them decides on less than the 24-hour healthy window).
///
/// A failed write keeps its batch for the next one (folded with what came since, up to
/// `HEALTH_BUFFER_MAX` buckets). Counts are not durable: a crash loses up to one interval of
/// them, and a write that committed but reported an error is counted again.
#[derive(Default)]
pub struct WebhookHealthBuffer {
    rows: std::sync::Mutex<std::collections::HashMap<BucketKey, WebhookHealthRow>>,
    /// Held across a flush, so two flushes never write the same bucket out of order.
    flushing: tokio::sync::Mutex<()>,
    /// Changes dropped because the buffer was full, since the last flush reported them.
    dropped: std::sync::atomic::AtomicU64,
}

impl WebhookHealthBuffer {
    /// Counts one delivery (see `WebhookHealthRow::of`).
    pub fn record(&self, r: &WebhookRecord<'_>) {
        let row = WebhookHealthRow::of(r);
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let full = rows.len() >= HEALTH_BUFFER_MAX;
        match rows.entry(bucket_key(&row)) {
            std::collections::hash_map::Entry::Occupied(mut e) => e.get_mut().absorb(row),
            std::collections::hash_map::Entry::Vacant(_) if full => {
                self.dropped
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(row);
            }
        }
    }

    /// Writes every buffered change. On an error the batch goes back into the buffer, under
    /// what arrived meanwhile, and the error is returned.
    pub async fn flush(&self, store: &dyn Store) -> StoreResult<()> {
        let _one_at_a_time = self.flushing.lock().await;
        let full = self.dropped.swap(0, std::sync::atomic::Ordering::Relaxed);
        if full > 0 {
            eprintln!("axl: webhook health: {full} change(s) dropped, the buffer was full");
        }
        let batch: Vec<WebhookHealthRow> =
            std::mem::take(&mut *self.rows.lock().unwrap_or_else(|e| e.into_inner()))
                .into_values()
                .collect();
        if batch.is_empty() {
            return Ok(());
        }
        let Err(e) = store.add_webhook_health(&batch).await else {
            return Ok(());
        };
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let mut dropped = 0;
        for mut older in batch {
            let key = bucket_key(&older);
            if let Some(later) = rows.remove(&key) {
                older.absorb(later);
            } else if rows.len() >= HEALTH_BUFFER_MAX {
                dropped += 1;
                continue;
            }
            rows.insert(key, older);
        }
        if dropped > 0 {
            eprintln!("axl: webhook health: {dropped} bucket(s) dropped, the buffer is full");
        }
        Err(e)
    }
}

/// Deliveries per outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutcomeCounts {
    pub accepted: i64,
    pub ignored: i64,
    pub duplicate: i64,
    pub bad_signature: i64,
    pub unbound: i64,
    pub parse: i64,
}

impl OutcomeCounts {
    pub fn add(&mut self, r: &WebhookHealthRow) {
        self.accepted += r.accepted;
        self.ignored += r.ignored;
        self.duplicate += r.duplicate;
        self.bad_signature += r.bad_signature;
        self.unbound += r.unbound;
        self.parse += r.parse;
    }

    pub fn total(&self) -> i64 {
        self.accepted
            + self.ignored
            + self.duplicate
            + self.bad_signature
            + self.unbound
            + self.parse
    }
}

/// Webhook health over some buckets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WebhookSummary {
    pub healthy: bool,
    pub last_ok_at: Option<OffsetDateTime>,
    pub last_event: Option<String>,
    /// The latest `bad_signature` or `parse` failure.
    pub last_failure_at: Option<OffsetDateTime>,
    pub last_failure_reason: Option<String>,
    pub counts: OutcomeCounts,
}

/// Sums `rows` (any sources and days) and decides health at `now`.
pub fn summarize(rows: &[WebhookHealthRow], now: OffsetDateTime) -> WebhookSummary {
    let mut s = WebhookSummary::default();
    for r in rows {
        s.counts.add(r);
        if r.last_ok_at
            .is_some_and(|t| s.last_ok_at.is_none_or(|l| t > l))
        {
            s.last_ok_at = r.last_ok_at;
            s.last_event = r.last_event.clone();
        }
        if r.last_failure_at
            .is_some_and(|t| s.last_failure_at.is_none_or(|l| t > l))
        {
            s.last_failure_at = r.last_failure_at;
            s.last_failure_reason = r.last_failure_reason.clone();
        }
    }
    s.healthy = s.last_ok_at.is_some_and(|ok| {
        now - ok <= WEBHOOK_HEALTHY_WINDOW && s.last_failure_at.is_none_or(|f| f <= ok)
    });
    s
}

/// The summary of `forge` over today and yesterday (UTC), which covers the healthy window.
pub async fn summary(
    store: &dyn Store,
    forge: &str,
    now: OffsetDateTime,
) -> StoreResult<WebhookSummary> {
    let rows = store
        .webhook_health(forge, webhook_day(now - WEBHOOK_HEALTHY_WINDOW))
        .await?;
    Ok(summarize(&rows, now))
}

/// `configured` while webhooks are healthy; otherwise the shorter of `configured` and
/// `fallback`.
pub fn reconcile_interval(configured: Duration, fallback: Duration, healthy: bool) -> Duration {
    if healthy {
        configured
    } else {
        configured.min(fallback)
    }
}

/// Prunes the webhook log older than `retention_days` before `now`, batch by batch until a
/// short one; nothing with retention 0. How many rows went.
pub async fn prune_once(
    store: &dyn Store,
    now: OffsetDateTime,
    retention_days: u32,
) -> StoreResult<u64> {
    if retention_days == 0 {
        return Ok(0);
    }
    let before = now - time::Duration::days(i64::from(retention_days));
    let mut total = 0;
    loop {
        let n = store.prune_webhook_log(before, WEBHOOK_PRUNE_BATCH).await?;
        total += n;
        // Each table deletes at most a batch, so a short total means both ran short.
        if n < u64::from(WEBHOOK_PRUNE_BATCH) {
            return Ok(total);
        }
    }
}

/// Prunes at start and every `WEBHOOK_PRUNE_EVERY` until `shutdown`; a failure is logged.
pub async fn run_prune(
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    retention_days: u32,
    shutdown: Shutdown,
) {
    loop {
        if let Err(e) = prune_once(&*store, clock.now(), retention_days).await {
            eprintln!("axl: webhook log prune: {e}");
        }
        tokio::select! {
            () = tokio::time::sleep(WEBHOOK_PRUNE_EVERY) => {}
            () = shutdown.wait() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

    fn row(
        ok: Option<OffsetDateTime>,
        failure: Option<(OffsetDateTime, &str)>,
    ) -> WebhookHealthRow {
        WebhookHealthRow {
            forge: "github".into(),
            host: "github.com".into(),
            source: "1".into(),
            day: webhook_day(T0),
            accepted: i64::from(ok.is_some()),
            ignored: 0,
            duplicate: 0,
            bad_signature: i64::from(failure.is_some()),
            unbound: 0,
            parse: 0,
            last_event: ok.map(|_| "push".into()),
            last_ok_at: ok,
            last_failure_at: failure.map(|f| f.0),
            last_failure_reason: failure.map(|f| f.1.to_string()),
            updated_at: T0,
        }
    }

    #[test]
    fn summarize_healthy_recent_ok() {
        let s = summarize(&[row(Some(T0), None)], T0 + time::Duration::hours(1));
        assert!(s.healthy);
        assert_eq!(s.last_event.as_deref(), Some("push"));
        assert_eq!(s.counts.accepted, 1);
        assert!(!summarize(&[], T0).healthy);
    }

    #[test]
    fn summarize_stale_is_unhealthy() {
        let s = summarize(&[row(Some(T0), None)], T0 + time::Duration::hours(25));
        assert!(!s.healthy);
    }

    #[test]
    fn summarize_failure_after_ok_is_unhealthy() {
        let later = T0 + time::Duration::minutes(5);
        let s = summarize(
            &[
                row(Some(T0), None),
                row(None, Some((later, "bad_signature"))),
            ],
            later,
        );
        assert!(!s.healthy);
        assert_eq!(s.last_failure_reason.as_deref(), Some("bad_signature"));
        assert_eq!(s.counts.total(), 2);
    }

    #[test]
    fn summarize_ok_after_failure_is_healthy() {
        let later = T0 + time::Duration::minutes(5);
        let s = summarize(&[row(Some(later), Some((T0, "parse")))], later);
        assert!(s.healthy);
    }

    #[test]
    fn unbound_counts_as_verified() {
        assert!(crate::store::WebhookOutcome::Unbound.verified());
        assert!(crate::store::WebhookOutcome::Duplicate.verified());
        assert!(!crate::store::WebhookOutcome::Parse.verified());
    }

    #[test]
    fn reconcile_interval_by_health() {
        let (c, f) = (Duration::from_secs(600), Duration::from_secs(90));
        assert_eq!(reconcile_interval(c, f, true), c);
        assert_eq!(reconcile_interval(c, f, false), f);
        let short = Duration::from_secs(60);
        assert_eq!(reconcile_interval(short, f, false), short);
        assert_eq!(reconcile_interval(short, f, true), short);
    }
}
