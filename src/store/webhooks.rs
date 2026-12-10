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

/// How long a `processing` delivery claim holds before a redelivery may take it over (its
/// worker crashed or failed before `Store::finish_webhook_delivery`).
pub const WEBHOOK_CLAIM_STALE: time::Duration = time::Duration::minutes(2);

/// Rows deleted per batch by `Store::prune_webhook_log`.
pub const WEBHOOK_PRUNE_BATCH: u32 = 5_000;

/// The UTC day `t` falls on: the bucket a record goes to.
pub fn webhook_day(t: OffsetDateTime) -> Date {
    t.to_offset(UtcOffset::UTC).date()
}
