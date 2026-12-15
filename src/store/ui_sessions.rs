//! Web UI sessions (`ui_sessions`) and the shared request limits' token buckets
//! (`rate_buckets`), so a sign-in and a limit hold across every replica of one database.
//!
//! A session row is keyed by the SHA-256 of its cookie value ([`ui_session_key`]); the raw
//! value only ever lives in the browser's cookie and in the request that carries it.

use sha2::{Digest, Sha256};
use time::OffsetDateTime;

/// The stored key of the UI session whose cookie value is `cookie`: its SHA-256 as lowercase
/// hex. The table never holds the cookie value itself, so reading it does not sign anyone in.
pub fn ui_session_key(cookie: &str) -> String {
    Sha256::digest(cookie.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One UI session as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSessionRow {
    /// [`ui_session_key`] of the cookie value.
    pub id: String,
    /// Who signed in: `admin` (the admin secret), the trusted header's user, or `anonymous`
    /// (the UI has no sign-in).
    pub identity: String,
    /// The sign-in rules the session started under (`ui::session_realm`): a session is only
    /// accepted while the server's rules give the same value.
    pub realm: String,
    /// The session's CSRF token, which every page carries and every POST must send back.
    pub csrf: String,
    pub created_at: OffsetDateTime,
    /// The last request seen in the session (written at most every few minutes).
    pub last_seen: OffsetDateTime,
    /// The session ends here; it is never extended.
    pub expires_at: OffsetDateTime,
}

/// One request against a shared token bucket (`Store::take_rate_token`).
#[derive(Debug, Clone, PartialEq)]
pub struct RateTake<'a> {
    /// Which limit (`ui_login`, `enroll`, `delivery_hook`, `forge_hook`).
    pub limiter: &'a str,
    /// The client's key under that limit (an IP address, a hook).
    pub key: &'a str,
    /// The bucket's size: a fresh or idle bucket holds this many requests.
    pub burst: f64,
    /// Requests the bucket refills per second.
    pub per_sec: f64,
    pub now: OffsetDateTime,
}

impl RateTake<'_> {
    /// `now` as Unix milliseconds (what `rate_buckets.at_ms` holds).
    pub fn now_ms(&self) -> i64 {
        unix_ms(self.now)
    }

    /// The idle time after which any bucket of this limit is full again, in milliseconds:
    /// such a bucket is indistinguishable from a fresh one and may be deleted.
    pub fn refill_ms(&self) -> i64 {
        ((self.burst / self.per_sec) * 1000.0).ceil() as i64
    }
}

/// What `Store::take_rate_token` did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateTaken {
    /// Whether the request took a token (it may go ahead).
    pub granted: bool,
    /// The tokens left in the bucket after this request.
    pub tokens: f64,
}

/// `t` as whole Unix milliseconds.
pub fn unix_ms(t: OffsetDateTime) -> i64 {
    (t.unix_timestamp_nanos() / 1_000_000) as i64
}
