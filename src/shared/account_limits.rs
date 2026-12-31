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
    /// The machine account's name (`AXL_ACCOUNT`); `None` for the normal login.
    pub account_name: Option<String>,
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
    /// The machine account's name of the newest reading; `None` for the normal login.
    pub account_name: Option<String>,
    pub plan: Option<String>,
    pub source: LimitSource,
    /// The session that reported it last (`None` once that session is gone).
    pub session: Option<SessionId>,
    pub observed_at: OffsetDateTime,
    pub received_at: OffsetDateTime,
}

/// A hard stop window, independent of a percentage snapshot. This identity is also the
/// key used to deduplicate repeated stop hooks and to scope a cooldown.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LimitKind {
    FiveHour,
    Weekly,
    ModelWeekly,
    Credits,
}

/// Model family for a model-specific weekly window.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    Opus,
    Sonnet,
    Haiku,
}

/// Normalized safe result of one harness limit stop. Raw harness text is never represented.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LimitStop {
    pub kind: LimitKind,
    pub model: Option<ModelFamily>,
    pub resets_at: Option<OffsetDateTime>,
}

/// A stop observed by a session and ready to persist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitStopReport {
    pub id: String,
    pub chain_id: String,
    pub key: AccountKey,
    /// The machine account's name (`AXL_ACCOUNT`); `None` for the normal login. A new stop
    /// sets the session's name unless a newer window reading already bound it.
    pub account_name: Option<String>,
    pub session: SessionId,
    pub stop: LimitStop,
    pub observed_at: OffsetDateTime,
    pub cooldown_until: OffsetDateTime,
    pub continue_at: Option<OffsetDateTime>,
    pub chain_count: u8,
}

/// Safe UI and worker view of a stopped session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitWait {
    pub id: String,
    pub session: SessionId,
    pub stop: LimitStop,
    pub stopped_at: OffsetDateTime,
    pub cooldown_until: OffsetDateTime,
    pub continue_at: Option<OffsetDateTime>,
    pub chain_id: String,
    pub chain_count: u8,
    pub claimed_at: Option<OffsetDateTime>,
    pub cancelled_at: Option<OffsetDateTime>,
    pub sent_at: Option<OffsetDateTime>,
}
