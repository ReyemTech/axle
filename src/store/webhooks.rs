//! Forge webhook bookkeeping: the delivery ids a scope has taken (dedupe) and daily health
//! buckets per source (see `Store::record_webhook` and neighbours).

use std::fmt;

use time::{Date, OffsetDateTime, UtcOffset};

/// What became of one webhook delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WebhookOutcome {
    /// Verified and handed to the engine (or would have been, with the engine off).
    Accepted,
    /// Verified, but nothing in it concerns the engine (`ping`, an unknown event, an
    /// untracked repository).
    Ignored,
    /// Verified, and its delivery id was taken already.
    Duplicate,
    /// The signature was missing or did not check.
    BadSignature,
    /// Verified, but its installation is not bound to the scope.
    Unbound,
    /// Verified (or not yet), but the event header or body could not be read.
    Parse,
}

impl WebhookOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Ignored => "ignored",
            Self::Duplicate => "duplicate",
            Self::BadSignature => "bad_signature",
            Self::Unbound => "unbound",
            Self::Parse => "parse",
        }
    }

    /// Whether the delivery's signature checked: everything but `BadSignature` and `Parse`.
    pub fn verified(self) -> bool {
        !matches!(self, Self::BadSignature | Self::Parse)
    }
}

impl fmt::Display for WebhookOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One delivery to count (`Store::record_webhook`). `source` is the installation id,
/// `hook:<project id>`, or `""` when the signature did not check.
#[derive(Debug, Clone)]
pub struct WebhookRecord<'a> {
    pub forge: &'a str,
    pub host: &'a str,
    pub source: &'a str,
    pub event: Option<&'a str>,
    pub outcome: WebhookOutcome,
    pub now: OffsetDateTime,
}

/// One (forge, host, source, UTC day) bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct WebhookHealthRow {
    pub forge: String,
    pub host: String,
    pub source: String,
    pub day: Date,
    pub accepted: i64,
    pub ignored: i64,
    pub duplicate: i64,
    pub bad_signature: i64,
    pub unbound: i64,
    pub parse: i64,
    pub last_event: Option<String>,
    pub last_ok_at: Option<OffsetDateTime>,
    pub last_failure_at: Option<OffsetDateTime>,
    pub last_failure_reason: Option<String>,
    pub updated_at: OffsetDateTime,
}

impl WebhookHealthRow {
    /// The bucket change one delivery makes (`Store::record_webhook`): its outcome's counter
    /// at one; a verified outcome sets `last_ok_at` and `last_event`, a failure
    /// `last_failure_at` and `last_failure_reason`.
    pub fn of(r: &WebhookRecord<'_>) -> Self {
        let verified = r.outcome.verified();
        let one = |o: WebhookOutcome| i64::from(r.outcome == o);
        Self {
            forge: r.forge.to_string(),
            host: r.host.to_string(),
            source: r.source.to_string(),
            day: webhook_day(r.now),
            accepted: one(WebhookOutcome::Accepted),
            ignored: one(WebhookOutcome::Ignored),
            duplicate: one(WebhookOutcome::Duplicate),
            bad_signature: one(WebhookOutcome::BadSignature),
            unbound: one(WebhookOutcome::Unbound),
            parse: one(WebhookOutcome::Parse),
            last_event: r.event.filter(|_| verified).map(str::to_string),
            last_ok_at: verified.then_some(r.now),
            last_failure_at: (!verified).then_some(r.now),
            last_failure_reason: (!verified).then(|| r.outcome.as_str().to_string()),
            updated_at: r.now,
        }
    }

    /// Folds `other`, another change to the same bucket, into this one: the counters add up,
    /// and each last-* time is the later of the two, with the event or reason paired with it
    /// (as `Store::add_webhook_health` merges them), so the fold order does not matter.
    pub fn absorb(&mut self, other: Self) {
        self.accepted += other.accepted;
        self.ignored += other.ignored;
        self.duplicate += other.duplicate;
        self.bad_signature += other.bad_signature;
        self.unbound += other.unbound;
        self.parse += other.parse;
        // A tie goes to `other`, as the upsert lets the incoming row win one.
        let wins = |mine: Option<OffsetDateTime>, theirs: Option<OffsetDateTime>| {
            theirs.is_some_and(|t| mine.is_none_or(|m| t >= m))
        };
        if wins(self.last_ok_at, other.last_ok_at) {
            self.last_ok_at = other.last_ok_at;
            self.last_event = other.last_event.or(self.last_event.take());
        }
        if wins(self.last_failure_at, other.last_failure_at) {
            self.last_failure_at = other.last_failure_at;
            self.last_failure_reason = other
                .last_failure_reason
                .or(self.last_failure_reason.take());
        }
        self.updated_at = self.updated_at.max(other.updated_at);
    }
}

/// How long a `processing` delivery claim holds before a redelivery may take it over (its
/// worker crashed or failed before `Store::finish_webhook_delivery`).
pub const WEBHOOK_CLAIM_STALE: time::Duration = time::Duration::minutes(2);

/// How long a worker holds a queued delivery it claimed (`Store::claim_webhook_deliveries`)
/// before another may take it (the worker died).
pub const WEBHOOK_LEASE: time::Duration = time::Duration::minutes(2);

/// The attempts a queued delivery gets before it is settled dead.
pub const WEBHOOK_MAX_ATTEMPTS: i64 = 8;

/// A verified delivery to queue (`Store::enqueue_webhook_delivery`).
#[derive(Debug, Clone)]
pub struct WebhookEnqueue<'a> {
    pub forge: &'a str,
    pub host: &'a str,
    pub delivery_id: &'a str,
    /// The event header (`X-GitHub-Event`).
    pub event: &'a str,
    /// The raw body, as verified.
    pub body: &'a [u8],
    /// The project whose delivery-webhook secret verified it; `None`: the App's secret.
    pub hook_project: Option<crate::domain::ProjectId>,
    pub now: OffsetDateTime,
}

/// A queued delivery a worker claimed (`Store::claim_webhook_deliveries`).
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedWebhook {
    pub forge: String,
    pub host: String,
    pub delivery_id: String,
    pub event: String,
    pub body: Vec<u8>,
    pub hook_project: Option<crate::domain::ProjectId>,
    /// This claim's attempt, from 1; the fence `Store::settle_webhook_delivery` checks.
    pub attempts: i64,
    pub received_at: OffsetDateTime,
    pub last_error: Option<String>,
}

/// How a claimed delivery ended (`Store::settle_webhook_delivery`).
#[derive(Debug, Clone, PartialEq)]
pub enum WebhookSettle {
    /// Its work is done: `done`, body dropped.
    Done,
    /// It failed: still queued, claimable again from `at`.
    Retry { at: OffsetDateTime, error: String },
    /// It failed `WEBHOOK_MAX_ATTEMPTS` times: `done` with its last error, body dropped.
    Dead { error: String },
}

/// Rows deleted per batch by `Store::prune_webhook_log`.
pub const WEBHOOK_PRUNE_BATCH: u32 = 5_000;

/// The UTC day `t` falls on: the bucket a record goes to.
pub fn webhook_day(t: OffsetDateTime) -> Date {
    t.to_offset(UtcOffset::UTC).date()
}
