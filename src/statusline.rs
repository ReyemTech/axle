//! `axl statusline`: what Claude Code's `statusLine.command` runs once the user opts in with
//! `axl install --statusline` (autonomy design, "Collecting Claude Code limits").
//!
//! It runs the user's own statusline command (recorded in the install manifest) with the
//! same stdin and returns its stdout and exit status unchanged. On the side, it writes the
//! `rate_limits` Claude Code passes (`five_hour` → 300 minutes, `seven_day` → 10080) to
//! `~/.axl/sessions/<harness-pid>.limits`, which the bridge sends to the server with its next
//! heartbeat. Fail-open: any problem reading or writing the limits is silent, and the
//! user's line is printed as if Axle were not there. No network I/O, no credentials: the
//! account is the SHA-256 prefix of `oauthAccount.accountUuid` in `~/.claude.json`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::install::Manifest;
use crate::usage::limits::{self, WireWindow};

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
/// limits), then runs `original` with `stdin`.
pub fn run(
    stdin: &[u8],
    original: Option<&str>,
    home: &Path,
    harness_pid: Option<u32>,
    now: OffsetDateTime,
) -> Output {
    if let Some(pid) = harness_pid {
        let _ = write_limits(stdin, home, pid, now);
    }
    match original {
        Some(cmd) => run_original(cmd, stdin),
        None => Output {
            stdout: Vec::new(),
            code: 0,
        },
    }
}

/// The reading in `stdin`, as the file holds it; `None` without `rate_limits` (an API-key
/// session, or before the first API response).
pub fn reading(stdin: &[u8], home: &Path, now: OffsetDateTime) -> Option<LimitsFile> {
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
        account_ref: limits::account_ref(claude_account(home).as_deref()),
        source: crate::store::LimitSource::ClaudeStatusline.as_str().into(),
        plan: None,
        observed_at: now.format(&Rfc3339).ok()?,
        windows,
    })
}

/// `oauthAccount.accountUuid` in `~/.claude.json`, when there is one.
fn claude_account(home: &Path) -> Option<String> {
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
    let bytes = std::fs::read(home.join(".claude.json")).ok()?;
    serde_json::from_slice::<ClaudeJson>(&bytes)
        .ok()?
        .oauth_account?
        .account_uuid
}

/// Writes the reading to the limits file, atomically and 0600, into an existing
/// `~/.axl/sessions` only (the bridge makes it).
fn write_limits(stdin: &[u8], home: &Path, pid: u32, now: OffsetDateTime) -> Option<()> {
    let reading = reading(stdin, home, now)?;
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
