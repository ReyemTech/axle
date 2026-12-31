//! `axl statusline`: what Claude Code's `statusLine.command` runs once the user opts in with
//! `axl install --statusline` (autonomy design, "Collecting Claude Code limits").
//!
//! It runs the user's own statusline command (recorded in the install manifest) with the
//! same stdin and returns its stdout and exit status unchanged. On the side, it writes the
//! `rate_limits` Claude Code passes (`five_hour` → 300 minutes, `seven_day` → 10080) to
//! `~/.axl/sessions/<harness-pid>.limits`, which the bridge sends to the server with its next
//! heartbeat. Fail-open: any problem reading or writing the limits is silent, and the
//! user's line is printed as if Axle were not there. No network I/O, no credentials: the
//! account is the SHA-256 prefix of `oauthAccount.accountUuid` in `~/.claude.json` (or a named
//! account's own ref, `accounts::Running::account_ref`).
//!
//! It also leaves the measured `context_window` Claude Code passes only to the statusline in
//! `~/.axl/sessions/<claude-session-id>.ctx.json`, which the Stop hook prefers over its
//! estimate from the transcript (`hook::context::measured_context`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::accounts::{Harness, Running};
use crate::install::Manifest;
use crate::usage::limits::WireWindow;

/// What the wrapper prints and exits with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub code: i32,
}

/// One reading as the wrapper leaves it for the bridge: `POST /v1/limits` without the
/// session and harness, which the bridge adds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitsFile {
    pub account_ref: String,
    /// `AXL_ACCOUNT`'s name (`Running::shown_name`); absent in files of older wrappers.
    #[serde(default)]
    pub account_name: Option<String>,
    pub source: String,
    pub plan: Option<String>,
    pub observed_at: String,
    pub windows: Vec<WireWindow>,
}

/// `<home>/.axl/sessions/<harness_pid>.limits`.
pub fn limits_path(home: &Path, harness_pid: u32) -> PathBuf {
    crate::bridge::session_file::path(home, harness_pid).with_extension("limits")
}

/// The command of the statusline the reader wraps, from the manifest.
pub fn original_command(manifest: &Manifest) -> Option<String> {
    let original = manifest.statusline.as_ref()?.original.as_ref()?;
    original
        .get("command")
        .and_then(Value::as_str)
        .filter(|c| !c.trim().is_empty())
        .filter(|c| !crate::install::statusline::is_axl_statusline(c))
        .map(str::to_string)
}

/// One run: writes the limits file (when `harness_pid` is known and Claude Code sent rate
/// limits) and the context file (when Claude Code sent `context_window`), then runs
/// `original` with `stdin`. Without an original, prints a minimal line of its own.
pub fn run(
    stdin: &[u8],
    original: Option<&str>,
    home: &Path,
    harness_pid: Option<u32>,
    account: &Running,
    now: OffsetDateTime,
) -> Output {
    if let Some(pid) = harness_pid {
        let _ = write_limits(stdin, home, pid, account, now);
    }
    let _ = write_ctx(stdin, home, now);
    match original {
        Some(cmd) => run_original(cmd, stdin),
        None => Output {
            stdout: minimal_line(stdin).into_bytes(),
            code: 0,
        },
    }
}

/// The measured context of one Claude Code session, as `axl statusline` leaves it in
/// `~/.axl/sessions/<session_id>.ctx.json` for the Stop hook.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CtxFile {
    /// Claude Code's own session id.
    pub session_id: String,
    /// Percent of the context window in use, 0–100.
    pub used_pct: f64,
    /// The context window size in tokens, when Claude Code names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<i64>,
    /// When the statusline saw it, unix seconds.
    pub at: i64,
}

/// Whether `id` is safe as a file name part: non-empty, at most 128 bytes, ASCII letters,
/// digits, `-` and `_` only (so no path separator, no `..`, no hidden file).
pub fn safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `<home>/.axl/sessions/<session_id>.ctx.json`; `None` for an id that is not
/// [`safe_session_id`].
pub fn ctx_path(home: &Path, session_id: &str) -> Option<PathBuf> {
    safe_session_id(session_id).then(|| {
        home.join(".axl")
            .join("sessions")
            .join(format!("{session_id}.ctx.json"))
    })
}

/// The context reading in a statusline payload: `session_id` and `context_window`, with the
/// percent from `remaining_percentage` (100 minus it), else `used_percentage`, else
/// `current_usage` (input + cache creation + cache read) over the window size
/// (`context_window_size` or `total_tokens`). `None` without one of them.
pub fn ctx_reading(stdin: &[u8], now: OffsetDateTime) -> Option<CtxFile> {
    let v: Value = serde_json::from_slice(stdin).ok()?;
    let session_id = v.get("session_id")?.as_str()?;
    if !safe_session_id(session_id) {
        return None;
    }
    let cw = v.get("context_window").filter(|c| c.is_object())?;
    let num = |k: &str| cw.get(k).and_then(Value::as_f64).filter(|n| n.is_finite());
    let window = ["context_window_size", "total_tokens"]
        .iter()
        .find_map(|k| cw.get(*k).and_then(Value::as_i64))
        .filter(|w| *w > 0);
    let used = num("remaining_percentage")
        .map(|r| 100.0 - r)
        .or_else(|| num("used_percentage"))
        .or_else(|| {
            let usage = cw.get("current_usage").filter(|u| u.is_object())?;
            // As floats: no count, however large, can overflow and fail the line.
            let n = |k: &str| {
                usage
                    .get(k)
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .unwrap_or(0.0)
            };
            let tokens =
                n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens");
            Some(tokens * 100.0 / window? as f64)
        })?;
    Some(CtxFile {
        session_id: session_id.to_string(),
        used_pct: used.clamp(0.0, 100.0),
        total_tokens: window,
        at: now.unix_timestamp(),
    })
}

/// Writes the context reading, atomically and 0600, into an existing `~/.axl/sessions`
/// only (Axle never creates `~/.axl` from the statusline).
fn write_ctx(stdin: &[u8], home: &Path, now: OffsetDateTime) -> Option<()> {
    let reading = ctx_reading(stdin, now)?;
    let path = ctx_path(home, &reading.session_id)?;
    if !path.parent()?.is_dir() {
        return None;
    }
    let bytes = serde_json::to_vec(&reading).ok()?;
    crate::install::fsutil::write_atomic(&path, &bytes, 0o600).ok()
}

/// The line printed when there is no statusline of the user's to run: the model's display
/// name and the context in use, e.g. `Opus · ctx 42%`; empty when the payload has neither.
pub fn minimal_line(stdin: &[u8]) -> String {
    let Ok(v) = serde_json::from_slice::<Value>(stdin) else {
        return String::new();
    };
    let model = v
        .pointer("/model/display_name")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty());
    let ctx = ctx_reading(stdin, OffsetDateTime::UNIX_EPOCH)
        .map(|c| format!("ctx {}%", c.used_pct.round() as i64));
    match (model, ctx) {
        (Some(m), Some(c)) => format!("{m} · {c}"),
        (Some(m), None) => m.to_string(),
        (None, Some(c)) => c,
        (None, None) => String::new(),
    }
}

/// The reading in `stdin`, as the file holds it; `None` without `rate_limits` (an API-key
/// session, or before the first API response). `account` is the session's account
/// ([`Running::from_env`]), which picks the ref and where `.claude.json` is.
pub fn reading(
    stdin: &[u8],
    home: &Path,
    account: &Running,
    now: OffsetDateTime,
) -> Option<LimitsFile> {
    let v: Value = serde_json::from_slice(stdin).ok()?;
    let rl = v.get("rate_limits")?;
    let mut windows = Vec::new();
    for (name, minutes) in [("five_hour", 300), ("seven_day", 10080)] {
        let Some(w) = rl.get(name).filter(|w| w.is_object()) else {
            continue;
        };
        let Some(used) = w
            .get("used_percentage")
            .and_then(Value::as_f64)
            .filter(|u| u.is_finite())
        else {
            continue;
        };
        let resets_at = w.get("resets_at").and_then(|r| match r {
            Value::Number(n) => n
                .as_i64()
                .and_then(|s| OffsetDateTime::from_unix_timestamp(s).ok()),
            Value::String(s) => OffsetDateTime::parse(s, &Rfc3339).ok(),
            _ => None,
        });
        windows.push(WireWindow {
            minutes,
            used_percent: used.clamp(0.0, 100.0),
            resets_at: resets_at.and_then(|t| t.format(&Rfc3339).ok()),
        });
    }
    if windows.is_empty() {
        return None;
    }
    Some(LimitsFile {
        account_ref: account.account_ref(
            home,
            Harness::Claude,
            claude_account(home, account).as_deref(),
        ),
        account_name: account.shown_name(),
        source: crate::shared::account_limits::LimitSource::ClaudeStatusline
            .as_str()
            .into(),
        plan: None,
        observed_at: now.format(&Rfc3339).ok()?,
        windows,
    })
}

/// `oauthAccount.accountUuid` in `.claude.json` (in `CLAUDE_CONFIG_DIR` when that is set,
/// else `~/.claude.json`), when there is one.
fn claude_account(home: &Path, account: &Running) -> Option<String> {
    #[derive(Deserialize)]
    struct ClaudeJson {
        #[serde(rename = "oauthAccount")]
        oauth_account: Option<OauthAccount>,
    }
    #[derive(Deserialize)]
    struct OauthAccount {
        #[serde(rename = "accountUuid")]
        account_uuid: Option<String>,
    }
    let path = match &account.config_dir {
        Some(dir) => dir.join(".claude.json"),
        None => home.join(".claude.json"),
    };
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<ClaudeJson>(&bytes)
        .ok()?
        .oauth_account?
        .account_uuid
}

/// Writes the reading to the limits file, atomically and 0600, into an existing
/// `~/.axl/sessions` only (the bridge makes it).
fn write_limits(
    stdin: &[u8],
    home: &Path,
    pid: u32,
    account: &Running,
    now: OffsetDateTime,
) -> Option<()> {
    let reading = reading(stdin, home, account, now)?;
    crate::accounts::record_reading(
        home,
        Harness::Claude,
        account.name.as_deref(),
        &reading.windows,
    );
    let path = limits_path(home, pid);
    let dir = path.parent()?;
    if !dir.is_dir() {
        return None;
    }
    let bytes = serde_json::to_vec(&reading).ok()?;
    crate::install::fsutil::write_atomic(&path, &bytes, 0o600).ok()
}

/// Runs `cmd` with `sh -c`, feeding it `stdin`; its stdout and exit status (1 when it could
/// not run, or was killed). Its stderr goes where ours does.
fn run_original(cmd: &str, stdin: &[u8]) -> Output {
    let child = Command::new("/bin/sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn();
    let Ok(mut child) = child else {
        return Output {
            stdout: Vec::new(),
            code: 1,
        };
    };
    if let Some(mut input) = child.stdin.take() {
        let bytes = stdin.to_vec();
        // Fed from a thread: a command that prints a lot before reading must not deadlock.
        std::thread::spawn(move || {
            let _ = input.write_all(&bytes);
        });
    }
    match child.wait_with_output() {
        Ok(out) => Output {
            stdout: out.stdout,
            code: out.status.code().unwrap_or(1),
        },
        Err(_) => Output {
            stdout: Vec::new(),
            code: 1,
        },
    }
}

/// The harness this statusline runs for: the nearest of the first few ancestors that has a
/// Claude Code session file (Claude Code may run the command through a shell).
pub fn harness_pid(home: &Path) -> Option<u32> {
    // SAFETY: getppid has no preconditions and cannot fail.
    let mut pid = unsafe { libc::getppid() } as u32;
    for _ in 0..4 {
        if pid <= 1 {
            return None;
        }
        let path = crate::bridge::session_file::path(home, pid);
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(info) =
                serde_json::from_slice::<crate::bridge::session_file::SessionInfo>(&bytes)
            && info.harness.starts_with("claude")
        {
            return Some(pid);
        }
        pid = parent_of(pid)?;
    }
    None
}

fn parent_of(pid: u32) -> Option<u32> {
    let out = Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);

    fn payload(cw: Value) -> Vec<u8> {
        json!({"session_id": "abc-123", "model": {"display_name": "Opus"}, "context_window": cw})
            .to_string()
            .into_bytes()
    }

    #[test]
    fn ctx_from_remaining_percentage() {
        let c = ctx_reading(
            &payload(json!({"remaining_percentage": 58.5, "used_percentage": 1,
                            "context_window_size": 1_000_000})),
            NOW,
        )
        .unwrap();
        assert_eq!(c.session_id, "abc-123");
        assert!((c.used_pct - 41.5).abs() < 1e-9, "{}", c.used_pct);
        assert_eq!(c.total_tokens, Some(1_000_000));
        assert_eq!(c.at, NOW.unix_timestamp());
    }

    #[test]
    fn ctx_from_current_usage_over_window() {
        let usage = json!({"input_tokens": 1_000, "cache_creation_input_tokens": 9_000,
                           "cache_read_input_tokens": 40_000, "output_tokens": 77});
        let c = ctx_reading(
            &payload(json!({"total_tokens": 200_000, "current_usage": usage})),
            NOW,
        )
        .unwrap();
        assert!((c.used_pct - 25.0).abs() < 1e-9, "{}", c.used_pct);
        assert_eq!(c.total_tokens, Some(200_000));
        // `used_percentage` alone is used too; out-of-range values are clamped.
        let c = ctx_reading(&payload(json!({"used_percentage": 140})), NOW).unwrap();
        assert_eq!(c.used_pct, 100.0);
        assert_eq!(c.total_tokens, None);
        // Usage without a window, or nothing usable: no reading.
        assert!(ctx_reading(&payload(json!({"current_usage": usage})), NOW).is_none());
        // Counts too large for an integer sum are clamped, not a panic.
        let huge = json!({"input_tokens": i64::MAX, "cache_read_input_tokens": i64::MAX});
        let c = ctx_reading(
            &payload(json!({"total_tokens": 200_000, "current_usage": huge})),
            NOW,
        )
        .unwrap();
        assert_eq!(c.used_pct, 100.0);
        assert!(ctx_reading(&payload(json!({})), NOW).is_none());
        assert!(ctx_reading(&payload(json!(null)), NOW).is_none());
        assert!(ctx_reading(b"not json", NOW).is_none());
    }

    #[test]
    fn unsafe_session_ids_are_refused() {
        for bad in [
            "",
            "..",
            "../x",
            "a/b",
            "a\\b",
            ".hidden",
            "a b",
            &"x".repeat(129),
        ] {
            assert!(!safe_session_id(bad), "{bad:?}");
            assert!(ctx_path(Path::new("/h"), bad).is_none(), "{bad:?}");
        }
        assert!(safe_session_id("00000000-0000-4000-8000-000000000001"));
        assert_eq!(
            ctx_path(Path::new("/h"), "s_1").unwrap(),
            Path::new("/h/.axl/sessions/s_1.ctx.json")
        );
        let body = json!({"session_id": "../../etc/x", "context_window": {"used_percentage": 5}});
        assert!(ctx_reading(body.to_string().as_bytes(), NOW).is_none());
    }

    #[test]
    fn minimal_line_names_model_and_context() {
        assert_eq!(
            minimal_line(&payload(json!({"remaining_percentage": 57.6}))),
            "Opus · ctx 42%"
        );
        assert_eq!(minimal_line(&payload(json!(null))), "Opus");
        assert_eq!(minimal_line(b"{}"), "");
        assert_eq!(minimal_line(b"garbage"), "");
    }
}
