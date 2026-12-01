//! The wire type of `POST /v1/limits` (a harness's rate-limit reading) and its validation.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use crate::domain::SessionId;
use crate::store::{LimitSource, LimitWindow};

/// Windows in one reading.
pub const MAX_WINDOWS: usize = 4;
/// Request body size.
pub const MAX_BODY_BYTES: usize = 8 * 1024;
/// How old a reading may be.
pub const MAX_AGE: Duration = Duration::days(1);
/// How far ahead of the server clock a reading may be dated (it is then clamped to now).
pub const MAX_AHEAD: Duration = Duration::minutes(5);
/// The longest window: a leap year.
pub const MAX_WINDOW_MINUTES: i64 = 366 * 24 * 60;
/// The longest plan label.
pub const MAX_PLAN_CHARS: usize = 64;

/// One reading as sent by the bridge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireLimits {
    pub session_id: SessionId,
    /// Must be the session's own harness.
    pub harness: String,
    /// SHA-256 prefix (16 lowercase hex) of the harness's account id, or `default`.
    pub account_ref: String,
    /// `codex_app_server`, `codex_rollout`, `claude_statusline` or `claude_sdk`.
    pub source: String,
    #[serde(default)]
    pub plan: Option<String>,
    /// RFC 3339, the harness's own time of the reading.
    pub observed_at: String,
    pub windows: Vec<WireWindow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireWindow {
    pub minutes: i64,
    pub used_percent: f64,
    /// RFC 3339.
    #[serde(default)]
    pub resets_at: Option<String>,
}

/// A reading that passed validation.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidLimits {
    pub account_ref: String,
    pub source: LimitSource,
    pub plan: Option<String>,
    /// Clamped to the time the server received it.
    pub observed_at: OffsetDateTime,
    pub windows: Vec<LimitWindow>,
}

/// Whether `source` reads limits of `harness`.
pub fn source_fits(source: LimitSource, harness: &str) -> bool {
    match source {
        LimitSource::CodexAppServer | LimitSource::CodexRollout => harness == "codex",
        LimitSource::ClaudeStatusline | LimitSource::ClaudeSdk => {
            matches!(harness, "claude-code" | "claude-sdk")
        }
    }
}

/// `account_ref` as the machine hashes it: 16 lowercase hex characters, or `default`.
pub fn valid_account_ref(s: &str) -> bool {
    s == "default"
        || (s.len() == 16
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn rfc3339(s: &str, field: &str) -> Result<OffsetDateTime, String> {
    OffsetDateTime::parse(s, &Rfc3339).map_err(|_| format!("{field} must be an RFC 3339 time"))
}

/// Checks `w` from a session of `harness`, received at `now`.
pub fn validate(w: &WireLimits, harness: &str, now: OffsetDateTime) -> Result<ValidLimits, String> {
    if w.harness != harness {
        return Err(format!(
            "harness {:?} is not this session's harness {harness:?}",
            w.harness
        ));
    }
    let source: LimitSource = w
        .source
        .parse()
        .map_err(|_| format!("unknown source {:?}", w.source))?;
    if !source_fits(source, harness) {
        return Err(format!(
            "source {:?} does not report {harness} limits",
            w.source
        ));
    }
    if !valid_account_ref(&w.account_ref) {
        return Err("account_ref must be 16 lowercase hex characters or \"default\"".into());
    }
    if let Some(plan) = &w.plan
        && (plan.chars().count() > MAX_PLAN_CHARS || plan.chars().any(char::is_control))
    {
        return Err(format!(
            "plan must be at most {MAX_PLAN_CHARS} characters with no control characters"
        ));
    }
    let observed = rfc3339(&w.observed_at, "observed_at")?;
    if observed > now + MAX_AHEAD {
        return Err("observed_at is more than 5 minutes ahead of the server".into());
    }
    if observed < now - MAX_AGE {
        return Err("observed_at is more than a day old".into());
    }
    if w.windows.is_empty() {
        return Err("no windows".into());
    }
    if w.windows.len() > MAX_WINDOWS {
        return Err(format!("more than {MAX_WINDOWS} windows"));
    }
    let mut seen = HashSet::new();
    let mut windows = Vec::with_capacity(w.windows.len());
    for win in &w.windows {
        if !(1..=MAX_WINDOW_MINUTES).contains(&win.minutes) {
            return Err(format!(
                "window minutes must be from 1 to {MAX_WINDOW_MINUTES}"
            ));
        }
        if !seen.insert(win.minutes) {
            return Err(format!("window of {} minutes given twice", win.minutes));
        }
        if !win.used_percent.is_finite() || !(0.0..=100.0).contains(&win.used_percent) {
            return Err("used_percent must be from 0 to 100".into());
        }
        let resets_at = win
            .resets_at
            .as_deref()
            .map(|s| rfc3339(s, "resets_at"))
            .transpose()?;
        windows.push(LimitWindow {
            minutes: win.minutes,
            used_percent: win.used_percent,
            resets_at,
        });
    }
    Ok(ValidLimits {
        account_ref: w.account_ref.clone(),
        source,
        plan: w.plan.clone(),
        // A harness clock ahead of the server's cannot keep a reading fresh longer.
        observed_at: observed.min(now),
        windows,
    })
}
