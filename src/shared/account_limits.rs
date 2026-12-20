//! Harness rate-limit readings: the latest value per account and window (`account_limits`),
//! what autonomy's subscription gate reads.

use std::fmt;
use std::str::FromStr;

use time::OffsetDateTime;

use crate::domain::SessionId;

/// One harness login on one machine: `(host, harness, account_ref)`. `account_ref` is a
/// SHA-256 prefix (16 lowercase hex) of the harness's own account id, or `default`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountKey {
    pub host: String,
    pub harness: String,
    pub account_ref: String,
}

/// Where a reading came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LimitSource {
    /// The Codex app-server's `account/rateLimits/read` and `…/updated`.
    CodexAppServer,
    /// The newest `token_count.rate_limits` in a Codex rollout.
    CodexRollout,
    /// `axl statusline`, wrapping Claude Code's statusline.
    ClaudeStatusline,
    /// The Claude Agent SDK's `get_usage`.
    ClaudeSdk,
}

impl LimitSource {
    pub const ALL: [LimitSource; 4] = [
        LimitSource::CodexAppServer,
        LimitSource::CodexRollout,
        LimitSource::ClaudeStatusline,
        LimitSource::ClaudeSdk,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LimitSource::CodexAppServer => "codex_app_server",
            LimitSource::CodexRollout => "codex_rollout",
            LimitSource::ClaudeStatusline => "claude_statusline",
            LimitSource::ClaudeSdk => "claude_sdk",
        }
    }
}

impl FromStr for LimitSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        LimitSource::ALL
            .into_iter()
            .find(|l| l.as_str() == s)
            .ok_or_else(|| format!("unknown LimitSource {s:?}"))
    }
}

impl fmt::Display for LimitSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One window of a reading: its length, how much of it is used, and when it resets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimitWindow {
    pub minutes: i64,
    pub used_percent: f64,
    pub resets_at: Option<OffsetDateTime>,
}

/// One reading of an account's windows, as a session reported it
/// (`Store::record_account_limits`).
#[derive(Debug, Clone, PartialEq)]
pub struct LimitReport {
    pub key: AccountKey,
    pub source: LimitSource,
    pub plan: Option<String>,
    pub session: SessionId,
    /// The harness's own time of the reading, at most `received_at`.
    pub observed_at: OffsetDateTime,
    pub received_at: OffsetDateTime,
    pub windows: Vec<LimitWindow>,
}

/// The stored latest reading of one account window.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountLimit {
    pub key: AccountKey,
    pub window: LimitWindow,
    pub plan: Option<String>,
    pub source: LimitSource,
    /// The session that reported it last (`None` once that session is gone).
    pub session: Option<SessionId>,
    pub observed_at: OffsetDateTime,
    pub received_at: OffsetDateTime,
}
