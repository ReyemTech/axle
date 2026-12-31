//! The wire type of `POST /v1/limits` (a harness's rate-limit reading) and its validation.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use crate::domain::SessionId;
use crate::shared::account_limits::{LimitKind, LimitSource, LimitStop, LimitWindow, ModelFamily};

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
    /// The machine account's name (`AXL_ACCOUNT`), `None` for the normal login. Shown in
    /// the UI; validated like `accounts::valid_name`.
    #[serde(default)]
    pub account_name: Option<String>,
    /// `codex_app_server`, `codex_rollout`, `claude_statusline` or `claude_sdk`.
    pub source: String,
    #[serde(default)]
    pub plan: Option<String>,
    /// A normalized terminal stop, when this report came from a limit stop event.
    #[serde(default)]
    pub stop: Option<WireLimitStop>,
    /// RFC 3339, the harness's own time of the reading.
    pub observed_at: String,
    #[serde(default)]
    pub windows: Vec<WireWindow>,
}

/// A parsed limit stop. The bridge sends only this normalized shape, never raw output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireLimitStop {
    pub kind: LimitKind,
    #[serde(default)]
    pub model: Option<ModelFamily>,
    #[serde(default)]
    pub resets_at: Option<String>,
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
    pub account_name: Option<String>,
    pub source: LimitSource,
    pub plan: Option<String>,
    /// Clamped to the time the server received it.
    pub observed_at: OffsetDateTime,
    pub windows: Vec<LimitWindow>,
    pub stop: Option<LimitStop>,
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
    if let Some(name) = &w.account_name
        && !crate::accounts::valid_name(name)
    {
        return Err("account_name must be 1 to 32 of a-z, 0-9, - and _".into());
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
    if w.windows.is_empty() && w.stop.is_none() {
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
        account_name: w.account_name.clone(),
        source,
        plan: w.plan.clone(),
        // A harness clock ahead of the server's cannot keep a reading fresh longer.
        observed_at: observed.min(now),
        windows,
        stop: w
            .stop
            .as_ref()
            .map(|stop| -> Result<LimitStop, String> {
                let resets_at = stop
                    .resets_at
                    .as_deref()
                    .map(|s| rfc3339(s, "stop.resets_at"))
                    .transpose()?;
                if (stop.kind == LimitKind::ModelWeekly) != stop.model.is_some() {
                    return Err("only a model-weekly stop has a model family".into());
                }
                Ok(LimitStop {
                    kind: stop.kind,
                    model: stop.model,
                    resets_at,
                })
            })
            .transpose()?,
    })
}

// ---------------------------------------------------------------- reading harness snapshots

/// The account reference sent for a harness account id: the first 16 lowercase hex
/// characters of its SHA-256, or `default` without one. The id itself never leaves the
/// machine.
pub fn account_ref(id: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    match id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => Sha256::digest(id.as_bytes())
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect(),
        None => "default".into(),
    }
}

/// The windows of a Codex rate-limit snapshot: the app-server's camelCase `primary` /
/// `secondary` (`{usedPercent, windowDurationMins, resetsAt}`) or the rollout's snake_case
/// ones (`{used_percent, window_minutes, resets_at}`); `resetsAt` is Unix seconds (an RFC
/// 3339 string is read too). A window without a length cannot be classified and is dropped;
/// percentages are clamped to 0..=100. Position never decides the kind: a `primary` of 10080
/// minutes is the weekly window.
pub fn snapshot_windows(v: &serde_json::Value) -> Vec<WireWindow> {
    let mut out: Vec<WireWindow> = Vec::new();
    for slot in ["primary", "secondary"] {
        let Some(w) = v.get(slot).filter(|w| w.is_object()) else {
            continue;
        };
        let field = |camel: &str, snake: &str| w.get(camel).or_else(|| w.get(snake));
        let Some(minutes) = field("windowDurationMins", "window_minutes")
            .and_then(serde_json::Value::as_i64)
            .filter(|m| *m > 0)
        else {
            continue;
        };
        let Some(used) = field("usedPercent", "used_percent").and_then(serde_json::Value::as_f64)
        else {
            continue;
        };
        if !used.is_finite() || out.iter().any(|o| o.minutes == minutes) {
            continue;
        }
        let resets_at = field("resetsAt", "resets_at").and_then(|r| match r {
            serde_json::Value::Number(n) => n
                .as_i64()
                .and_then(|s| OffsetDateTime::from_unix_timestamp(s).ok())
                .and_then(|t| t.format(&Rfc3339).ok()),
            serde_json::Value::String(s) => OffsetDateTime::parse(s, &Rfc3339)
                .ok()
                .and_then(|t| t.format(&Rfc3339).ok()),
            _ => None,
        });
        out.push(WireWindow {
            minutes,
            used_percent: used.clamp(0.0, 100.0),
            resets_at,
        });
    }
    out
}

/// The plan label of a Codex snapshot (`planType` / `plan_type`), when it is a usable label.
pub fn snapshot_plan(v: &serde_json::Value) -> Option<String> {
    v.get("planType")
        .or_else(|| v.get("plan_type"))
        .and_then(serde_json::Value::as_str)
        .filter(|p| !p.is_empty() && p.chars().count() <= MAX_PLAN_CHARS)
        .filter(|p| !p.chars().any(char::is_control))
        .map(str::to_string)
}

/// Merges a sparse `account/rateLimits/updated` snapshot into the last one: every field the
/// update names replaces the old one (a window field by field), the rest stays.
pub fn merge_snapshot(base: &mut serde_json::Value, update: &serde_json::Value) {
    let (Some(base), Some(update)) = (base.as_object_mut(), update.as_object()) else {
        if update.is_object() {
            *base = update.clone();
        }
        return;
    };
    for (k, v) in update {
        match (base.get_mut(k), v) {
            (Some(old @ serde_json::Value::Object(_)), serde_json::Value::Object(_)) => {
                merge_snapshot(old, v)
            }
            _ => {
                base.insert(k.clone(), v.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validate_refuses_bad_account_name() {
        let now = time::macros::datetime!(2026-12-01 12:00 UTC);
        let wire = |name: Option<&str>| WireLimits {
            session_id: SessionId::new(),
            harness: "codex".into(),
            account_ref: "default".into(),
            account_name: name.map(str::to_string),
            source: "codex_app_server".into(),
            plan: None,
            stop: None,
            observed_at: "2026-12-01T12:00:00Z".into(),
            windows: vec![WireWindow {
                minutes: 300,
                used_percent: 10.0,
                resets_at: None,
            }],
        };
        let ok = validate(&wire(Some("work")), "codex", now).unwrap();
        assert_eq!(ok.account_name.as_deref(), Some("work"));
        assert_eq!(
            validate(&wire(None), "codex", now).unwrap().account_name,
            None
        );
        // An address, too long, or the reserved `default`: refused, so none is ever stored.
        for bad in ["me@example.com", &"a".repeat(33), "default", "Work", ""] {
            let err = validate(&wire(Some(bad)), "codex", now).unwrap_err();
            assert!(err.contains("account_name"), "{bad:?}: {err}");
        }
        // A body of an older bridge, without the field, still reads.
        let old: WireLimits = serde_json::from_value(json!({
            "session_id": SessionId::new(), "harness": "codex", "account_ref": "default",
            "source": "codex_app_server", "observed_at": "2026-12-01T12:00:00Z",
            "windows": [{"minutes": 300, "used_percent": 1.0}]
        }))
        .unwrap();
        assert_eq!(old.account_name, None);
    }

    #[test]
    fn account_ref_hashes_on_the_machine() {
        assert_eq!(account_ref(None), "default");
        assert_eq!(account_ref(Some("  ")), "default");
        let r = account_ref(Some("acct-123"));
        assert_eq!(r.len(), 16);
        assert!(valid_account_ref(&r));
        assert!(!r.contains("acct"));
        assert_eq!(r, account_ref(Some("acct-123")));
        assert_ne!(r, account_ref(Some("acct-124")));
    }

    #[test]
    fn app_server_windows_are_read_by_length() {
        let v = json!({
            "primary": {"usedPercent": 34, "windowDurationMins": 10080, "resetsAt": 1764838800},
            "secondary": null,
            "planType": "prolite"
        });
        let w = snapshot_windows(&v);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].minutes, 10080);
        assert_eq!(w[0].used_percent, 34.0);
        assert_eq!(w[0].resets_at.as_deref(), Some("2025-12-04T09:00:00Z"));
        assert_eq!(snapshot_plan(&v).as_deref(), Some("prolite"));
    }

    #[test]
    fn rollout_windows_are_read_too() {
        let v = json!({
            "limit_id": "codex",
            "primary": {"used_percent": 12.5, "window_minutes": 300, "resets_at": 1764838800},
            "secondary": {"used_percent": 101.0, "window_minutes": 10080},
            "plan_type": "plus"
        });
        let w = snapshot_windows(&v);
        assert_eq!(
            w.iter()
                .map(|w| (w.minutes, w.used_percent))
                .collect::<Vec<_>>(),
            vec![(300, 12.5), (10080, 100.0)]
        );
        assert_eq!(w[1].resets_at, None);
        assert_eq!(snapshot_plan(&v).as_deref(), Some("plus"));
    }

    #[test]
    fn window_without_duration_dropped() {
        let v = json!({
            "primary": {"usedPercent": 50},
            "secondary": {"usedPercent": 10, "windowDurationMins": 0}
        });
        assert!(snapshot_windows(&v).is_empty());
        assert!(snapshot_windows(&json!(null)).is_empty());
    }

    #[test]
    fn sparse_updates_merge_into_the_last_read() {
        let mut base = json!({
            "primary": {"usedPercent": 30, "windowDurationMins": 300, "resetsAt": 1},
            "secondary": {"usedPercent": 70, "windowDurationMins": 10080, "resetsAt": 2},
            "planType": "plus"
        });
        merge_snapshot(&mut base, &json!({"primary": {"usedPercent": 31}}));
        assert_eq!(base["primary"]["usedPercent"], 31);
        assert_eq!(base["primary"]["windowDurationMins"], 300);
        assert_eq!(base["secondary"]["usedPercent"], 70);
        assert_eq!(base["planType"], "plus");
        merge_snapshot(&mut base, &json!({"secondary": null}));
        assert_eq!(base["secondary"], serde_json::Value::Null);
    }
}
