//! Claude Agent SDK hosts (Conductor, T3 Code): the idle wake and the pre-question drain
//! (harness design, step 4).
//!
//! An SDK-hosted Claude Code session has no inbox socket Axle can reach, so the bridge
//! cannot start a turn in it. Two hooks cover it instead:
//!
//! - **`axl hook rewake`**, a second Stop handler registered with `"asyncRewake": true` and
//!   a timeout of 86400 s. Claude Code runs it in the background; when it exits 2, its
//!   stderr wakes the idle model. The waiter checks every second for a wake the bridge
//!   handed over (`<pid>.rewake.wake`: a direct wake, or a deferred one the server fires
//!   when the session goes idle) and every few seconds for unread mail it has not woken the
//!   session for yet. Each Stop arms a new waiter; it writes its claim to
//!   `<pid>.rewake.waiter`, and an older waiter that finds the claim replaced exits 0,
//!   which wakes nothing. It is not armed at SessionStart: an SDK session waits for its
//!   SessionStart hooks to finish.
//! - **The AskUserQuestion drain** (`axl hook pre-tool-use`, matched on `AskUserQuestion`
//!   and `mcp__conductor__AskUserQuestion`). While a question picker is open nothing reaches
//!   the model, so when something is waiting the question is denied once, with what is
//!   waiting as the reason, and the model asks again after reading it. At most once per
//!   two minutes, so a busy peer can never keep the user from being asked. It never allows
//!   with `updatedInput`, which would skip the picker.
//!
//! Choice of channel, in order: the inbox socket when it answers (the waiter then stands
//! down at once), else this rewake, else pull. It fails closed: outside an SDK host
//! (`CLAUDE_CODE_ENTRYPOINT` not `sdk-ts` or `sdk-py`) the waiter exits 0 at once, and an
//! unknown Claude Code version or one below 2.1.105 records why in `<pid>.rewake.json` and
//! exits 0, so the bridge reports `wake: none`.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Harness, Item, budget};
use crate::bridge::session_file::{self, RewakeFile, SessionInfo};

/// The environment variable Claude Code sets to how it was started.
pub const ENTRYPOINT_ENV: &str = "CLAUDE_CODE_ENTRYPOINT";
/// The oldest Claude Code whose `asyncRewake` hooks and SDK hooks the design relies on.
pub const MINIMUM: Version = Version(2, 1, 105);
/// The exit code that makes an `asyncRewake` hook wake the model.
pub const REWAKE_EXIT: i32 = 2;
/// The tools whose PreToolUse runs the pre-question drain.
pub const ASK_TOOLS: [&str; 2] = ["AskUserQuestion", "mcp__conductor__AskUserQuestion"];
/// A question is denied at most once in this window.
pub const ASK_WINDOW: Duration = Duration::from_secs(120);
/// Claude Code shows a rewake as a Stop hook error, so the first line says what it is.
pub const HEADER: &str =
    "Not an error: Axle woke this idle session because something is waiting for it.";
/// What leads a denied question's reason.
pub const DENY_LEAD: &str = "Not an error: before asking the user, read what Axle has waiting, then ask again (adjusted if it changes anything).";

/// How often the waiter checks for a handoff and for being replaced (tests shorten it with
/// `AXL_REWAKE_POLL_MS`).
const POLL: Duration = Duration::from_secs(1);
/// The waiter asks the server for mail every this many polls.
const MAIL_EVERY: u32 = 5;
/// The waiter gives up (exit 0) before Claude Code's 86400 s timeout kills it.
const MAX_WAIT: Duration = Duration::from_secs(86_000);
/// Version probes give up after this.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Only the end of the transcript is read for its version.
const TRANSCRIPT_TAIL: u64 = 64 * 1024;
/// Ids kept in `<pid>.rewoken`.
const REWOKEN_KEEP: usize = 500;
/// How far up the process tree the host label looks.
const HOST_DEPTH: usize = 8;

/// A Claude Code version, `major.minor.patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The first `x.y.z` in `s` (as in `2.1.329 (Claude Code)`).
pub fn parse_version(s: &str) -> Option<Version> {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find_map(|word| {
            let mut parts = word.split('.');
            let v = Version(
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
            );
            Some(v)
        })
}

/// The newest `"version":"x.y.z"` in a transcript tail: every Claude Code transcript entry
/// records the version that wrote it.
pub fn transcript_version(tail: &[u8]) -> Option<Version> {
    let text = String::from_utf8_lossy(tail);
    text.rmatch_indices("\"version\":\"")
        .find_map(|(at, key)| parse_version(text[at + key.len()..].split('"').next()?))
}

/// The version gate (fail closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Supported(Version),
    Unsupported(Version),
    Unknown,
}

pub fn gate(found: Option<Version>) -> Gate {
    match found {
        Some(v) if v >= MINIMUM => Gate::Supported(v),
        Some(v) => Gate::Unsupported(v),
        None => Gate::Unknown,
    }
}

/// Whether this Claude Code runs under the Claude Agent SDK, where neither the inbox socket
/// nor plugin monitors reach an idle session. Interactive sessions (`cli`) and one-shot
/// `-p` runs (`sdk-cli`, whose async hooks are killed at teardown) are not.
pub fn hosts_rewake(env: &dyn Fn(&str) -> Option<String>) -> bool {
    matches!(
        env(ENTRYPOINT_ENV).as_deref().map(str::trim),
        Some("sdk-ts" | "sdk-py")
    )
}

/// The app hosting the SDK session, for `axl status`. Conductor sets
/// `CONDUCTOR_SESSION_ID` in the agent processes it starts; T3 Code sets no marker, so it is
/// recognised by a process named like it among the session's ancestors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdkHost {
    Conductor,
    T3Code,
    Other,
}

impl SdkHost {
    pub fn label(self) -> &'static str {
        match self {
            SdkHost::Conductor => "Conductor",
            SdkHost::T3Code => "T3 Code",
            SdkHost::Other => "Agent SDK host",
        }
    }
}

/// The SDK host from the environment, else from the names of the session's ancestors.
pub fn sdk_host(env: &dyn Fn(&str) -> Option<String>, ancestors: &[String]) -> SdkHost {
    if env("CONDUCTOR_SESSION_ID").is_some_and(|s| !s.trim().is_empty()) {
        return SdkHost::Conductor;
    }
    for name in ancestors {
        let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
        if base.contains("conductor") {
            return SdkHost::Conductor;
        }
        if base.starts_with("t3") || base.contains("t3 code") || base.contains("t3code") {
            return SdkHost::T3Code;
        }
    }
    SdkHost::Other
}

/// What wakes the session, if anything: a handed-over wake and the unread messages the
/// waiter has not woken it for yet. `None` means keep waiting.
pub(super) fn rewake_text(wake: Option<&str>, unread: &[&Item]) -> Option<String> {
    if wake.is_none() && unread.is_empty() {
        return None;
    }
    let mut parts = vec![HEADER.to_string()];
    if let Some(w) = wake {
        parts.push(w.trim_end().to_string());
    }
    if !unread.is_empty() {
        let room = budget::BUDGET.saturating_sub(used(&parts));
        parts.extend(listed(unread, room).map(|(text, _)| text));
    }
    Some(parts.join("\n"))
}

/// What `parts`, joined by line breaks and followed by one more, take once escaped.
fn used(parts: &[String]) -> usize {
    parts
        .iter()
        .map(|p| budget::json_len(p) + budget::LINE_SEP)
        .sum()
}

/// The AskUserQuestion drain's answer: a deny with what is waiting as the reason (and the
/// messages it lists), or `None` to let the question through untouched. Denies at most once
/// per window (`denied_recently`), and never allows with `updatedInput`. The reason keeps the
/// output budget: the wake whole, then as much mail as fits.
pub(super) fn pre_question_drain<'a>(
    denied_recently: bool,
    unread: &[&'a Item],
    wake: Option<&str>,
) -> Option<(Value, Vec<&'a Item>)> {
    if denied_recently || (unread.is_empty() && wake.is_none()) {
        return None;
    }
    let mut parts = vec![DENY_LEAD.to_string()];
    if let Some(w) = wake {
        parts.push(w.trim_end().to_string());
    }
    let mut shown = Vec::new();
    if !unread.is_empty() {
        let fields = [
            ("permissionDecision", "deny"),
            ("permissionDecisionReason", ""),
        ];
        let room = budget::room("PreToolUse", &fields).saturating_sub(used(&parts));
        if let Some((text, listed)) = listed(unread, room) {
            parts.push(text);
            shown = listed;
        }
    }
    let out = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": parts.join("\n"),
    }});
    Some((out, shown))
}

/// The framed lines for `unread` within `room`: most important first, the human's always
/// before the rest, at most `MAX_LISTED` of the rest; and the messages listed.
fn listed<'a>(unread: &[&'a Item], room: usize) -> Option<(String, Vec<&'a Item>)> {
    let picked = super::ordered(unread.to_vec());
    budget::fit_mail(&picked, super::MAX_LISTED, room)
}

#[derive(Debug, Default, Deserialize)]
struct StopInput {
    #[serde(default)]
    transcript_path: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
}

/// Runs the rewake waiter for the Stop that started it. Returns the exit code and what to
/// print on stderr: `REWAKE_EXIT` with the wake, or 0 with nothing. Never fails.
pub async fn run(
    stdin: &str,
    home: Option<&Path>,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> (i32, Option<String>) {
    if !hosts_rewake(env)
        || crate::session_mode::off_by_env(env(crate::session_mode::SESSION_ENV).as_deref())
    {
        return (0, None);
    }
    let input: StopInput = serde_json::from_str(stdin).unwrap_or_default();
    // A subagent's stop is not the session going idle.
    if input.agent_id.is_some() {
        return (0, None);
    }
    let Some(home) = home else { return (0, None) };
    let Some((pid, info)) = super::find_session(home, Harness::ClaudeCode) else {
        return (0, None);
    };
    let marker = session_file::rewake_path(home, pid);
    let host = sdk_host(env, &ancestor_names(pid)).label().to_string();
    let record = |armed: bool, version: Option<Version>, reason: Option<String>| {
        let r = RewakeFile {
            session_id: info.session_id,
            host: host.clone(),
            version: version.map(|v| v.to_string()),
            armed,
            reason,
            expires_unix: None,
        };
        if session_file::read_json::<RewakeFile>(&marker).as_ref() != Some(&r) {
            let _ = session_file::write_private_json(&marker, &r);
        }
    };
    let version = probe_version(input.transcript_path.as_deref(), pid).await;
    match gate(version) {
        Gate::Supported(_) => {}
        Gate::Unsupported(v) => {
            record(
                false,
                Some(v),
                Some(format!("Claude Code {v} is older than {MINIMUM}")),
            );
            return (0, None);
        }
        Gate::Unknown => {
            record(
                false,
                None,
                Some("the Claude Code version could not be found".into()),
            );
            return (0, None);
        }
    }
    if socket_live(env(crate::bridge::adapters::claude::SOCKET_ENV)).await {
        // The inbox socket wakes this session; a second receiver would only race it.
        record(false, version, Some("the inbox socket is live".into()));
        return (0, None);
    }
    let ms = |key: &str| {
        env(key)
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
    };
    let poll = ms("AXL_REWAKE_POLL_MS").unwrap_or(POLL);
    let max_wait = ms("AXL_REWAKE_MAX_WAIT_MS").unwrap_or(MAX_WAIT);
    // The armed record expires with this waiter, so a waiter that dies or times out
    // without rewriting it never leaves the bridge advertising a channel nobody serves.
    let expires = session_file::now_unix() + max_wait.as_secs() + EXPIRY_SLACK.as_secs();
    let mut armed = RewakeFile {
        session_id: info.session_id,
        host: host.clone(),
        version: version.map(|v| v.to_string()),
        armed: true,
        reason: None,
        expires_unix: Some(expires),
    };
    let _ = session_file::write_private_json(&marker, &armed);
    let env_token = env("AXL_TOKEN");
    let (code, text, timed_out) =
        wait(home, pid, &info, env_token.as_deref(), poll, max_wait).await;
    if timed_out && session_file::read_json::<RewakeFile>(&marker).as_ref() == Some(&armed) {
        // Nothing serves this session until its next stop arms a new waiter.
        armed.armed = false;
        armed.expires_unix = None;
        armed.reason = Some("the rewake waiter timed out; the next stop arms a new one".into());
        let _ = session_file::write_private_json(&marker, &armed);
    }
    (code, text)
}

/// How long past the waiter's own deadline its armed record stays valid.
const EXPIRY_SLACK: Duration = Duration::from_secs(60);

/// Whether this waiter's claim is still the session's newest.
fn holds(claim_path: &Path, claim: &str) -> bool {
    std::fs::read_to_string(claim_path).ok().as_deref() == Some(claim)
}

/// The waiter's loop, from its claim to its exit: the exit code, the stderr text, and
/// whether it ran out of time while still holding its claim.
async fn wait(
    home: &Path,
    pid: u32,
    info: &SessionInfo,
    env_token: Option<&str>,
    poll: Duration,
    max_wait: Duration,
) -> (i32, Option<String>, bool) {
    let claim_path = session_file::rewake_waiter_path(home, pid);
    let claim = format!("{} {}", uuid::Uuid::now_v7().simple(), std::process::id());
    if write_claim(&claim_path, &claim).is_err() {
        return (0, None, false);
    }
    let handoff = session_file::rewake_wake_path(home, pid);
    let file = session_file::path(home, pid);
    let rewoken_path = session_file::rewoken_path(&file);
    let started = std::time::Instant::now();
    let mut tick: u32 = 0;
    let mut timed_out = false;
    let outcome = loop {
        if !holds(&claim_path, &claim) {
            // A newer stop's waiter took over, or the bridge cleaned up.
            break (0, None);
        }
        if !alive(pid) {
            break (0, None);
        }
        if started.elapsed() >= max_wait {
            timed_out = true;
            break (0, None);
        }
        let pending = session_file::read_json::<session_file::HandoffWake>(&handoff)
            .is_some_and(|w| w.session_id == info.session_id);
        let check_mail = tick.is_multiple_of(MAIL_EVERY) || pending;
        tick = tick.wrapping_add(1);
        let mut unread: Vec<Item> = Vec::new();
        if check_mail && let Some(items) = unread_mail(home, info, env_token).await {
            // Read after the fetch, which can take seconds: another waiter may have
            // recorded a wake meanwhile.
            let seen = super::read_seen(&session_file::seen_path(&file));
            let rewoken = super::read_seen(&rewoken_path);
            unread = items
                .into_iter()
                .filter(|i| !seen.contains(&i.id) && !rewoken.contains(&i.id))
                .collect();
        }
        // A newer stop's waiter may have taken over during the fetch: it serves the
        // session now, and this one must write and wake nothing.
        if !holds(&claim_path, &claim) {
            break (0, None);
        }
        let wake = if pending {
            claim_wake(&handoff, info.session_id)
        } else {
            None
        };
        let refs: Vec<&Item> = unread.iter().collect();
        if let Some(text) = rewake_text(wake.as_deref(), &refs) {
            if !holds(&claim_path, &claim) {
                // Lost the claim at the last moment: give the handoff back for the newer
                // waiter, record nothing and wake nothing.
                if let Some(w) = wake {
                    give_back(&handoff, info.session_id, w);
                }
                break (0, None);
            }
            let mut rewoken = super::read_seen(&rewoken_path);
            rewoken.extend(unread.iter().map(|i| i.id.clone()));
            let start = rewoken.len().saturating_sub(REWOKEN_KEEP);
            let _ = super::write_seen(&rewoken_path, &rewoken[start..]);
            break (REWAKE_EXIT, Some(text));
        }
        tokio::time::sleep(poll).await;
    };
    let held = holds(&claim_path, &claim);
    if held {
        let _ = std::fs::remove_file(&claim_path);
    }
    (outcome.0, outcome.1, timed_out && held)
}

/// The session's unread mail, or `None` when the server cannot say (the waiter just keeps
/// waiting).
async fn unread_mail(
    home: &Path,
    info: &SessionInfo,
    env_token: Option<&str>,
) -> Option<Vec<Item>> {
    let token = super::token(home, env_token, info).ok()?;
    let client = super::client(info).ok()?;
    super::budget(super::fetch(&client, info, &token))
        .await
        .ok()?
        .ok()
}

fn write_claim(path: &Path, claim: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension(format!("waiter.{}.tmp", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(claim.as_bytes())?;
    drop(f);
    std::fs::rename(&tmp, path)
}

/// Whether Claude Code's inbox socket (`CLAUDE_CODE_MESSAGING_SOCKET` from the hook's
/// environment) accepts a connection.
async fn socket_live(socket: Option<String>) -> bool {
    let Some(socket) = socket
        .map(|s| std::path::PathBuf::from(s.trim()))
        .filter(|p| p.is_absolute())
    else {
        return false;
    };
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, tokio::net::UnixStream::connect(&socket)).await,
        Ok(Ok(_))
    )
}

/// The Claude Code version: from the transcript the Stop payload names, else by running the
/// harness binary with `--version` when the harness process is `claude`. `None` when
/// neither says.
async fn probe_version(transcript: Option<&str>, harness_pid: u32) -> Option<Version> {
    if let Some(v) = transcript
        .filter(|p| p.starts_with('/'))
        .and_then(|p| read_tail(Path::new(p)))
        .and_then(|tail| transcript_version(&tail))
    {
        return Some(v);
    }
    let exe = ps_field(harness_pid, "comm=")?;
    if exe.rsplit('/').next() != Some("claude") {
        return None;
    }
    let run = tokio::process::Command::new(&exe)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(PROBE_TIMEOUT, run).await.ok()?.ok()?;
    parse_version(&String::from_utf8_lossy(&out.stdout))
}

fn read_tail(path: &Path) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TRANSCRIPT_TAIL)))
        .ok()?;
    let mut buf = Vec::new();
    f.take(TRANSCRIPT_TAIL).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// One `ps -o <field>` value for `pid`.
fn ps_field(pid: u32, field: &str) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", field, "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The command names of `pid` and its ancestors, nearest first.
fn ancestor_names(pid: u32) -> Vec<String> {
    let mut names = Vec::new();
    let mut at = pid;
    for _ in 0..HOST_DEPTH {
        if at <= 1 {
            break;
        }
        // One `ps` per level: the parent pid, then the command name (which may hold spaces).
        let Some(line) = ps_field(at, "ppid=,comm=") else {
            break;
        };
        let (ppid, name) = line
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((&line, ""));
        let name = name.trim();
        if !name.is_empty() {
            names.push(name.to_string());
        }
        match ppid.trim().parse() {
            Ok(p) => at = p,
            Err(_) => break,
        }
    }
    names
}

fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists; nothing is sent.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The PreToolUse drain for an AskUserQuestion call: `Some(stdout)` denies the question once
/// with what is waiting, `None` lets it through. Any problem lets it through.
pub(super) async fn pre_question(home: Option<&Path>, env_token: Option<&str>) -> Option<String> {
    let home = home?;
    let (pid, info) = super::find_session(home, Harness::ClaudeCode)?;
    let file = session_file::path(home, pid);
    let asked = session_file::asked_path(&file, info.session_id);
    let denied_recently = std::fs::metadata(&asked)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < ASK_WINDOW);
    if denied_recently {
        return None;
    }
    let seen_path = session_file::seen_path(&file);
    let mut seen = super::read_seen(&seen_path);
    let items = unread_mail(home, &info, env_token)
        .await
        .unwrap_or_default();
    let unread: Vec<&Item> = items.iter().filter(|i| !seen.contains(&i.id)).collect();
    let handoff = session_file::rewake_wake_path(home, pid);
    // Only a consumer that wins the atomic take may deliver the wake: the bridge may have
    // withdrawn it (and reported `held`) since it was written.
    let wake = claim_wake(&handoff, info.session_id);
    // `None` only when there is neither mail nor a won wake, so nothing is lost.
    let (out, shown) = pre_question_drain(false, &unread, wake.as_deref())?;
    // Claim the window: if it cannot be recorded, let the question through rather than
    // risk denying it again and again, and give back a wake this drain will not show.
    if super::mark(&asked, &info, true).is_err() {
        if let Some(text) = wake {
            give_back(&handoff, info.session_id, text);
        }
        return None;
    }
    seen.extend(shown.iter().map(|i| i.id.clone()));
    let _ = super::write_seen(&seen_path, &seen);
    Some(out.to_string())
}

/// The handed-over wake's text, only when this caller wins the atomic take. A wake the
/// bridge (or another consumer) took first is `None`, even if it was seen a moment ago.
fn claim_wake(handoff: &Path, session: crate::domain::SessionId) -> Option<String> {
    session_file::take_handoff(handoff, session).map(|w| w.text)
}

/// Puts back a wake this consumer took but will not deliver, unless a newer one is already
/// waiting. The bridge saw it taken (`sent`), so the next consumer may deliver it.
fn give_back(handoff: &Path, session: crate::domain::SessionId, text: String) {
    if !handoff.exists() {
        let back = session_file::HandoffWake {
            session_id: session,
            text,
        };
        let _ = session_file::write_private_json(handoff, &back);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The race the drain must survive: it sees a wake, the bridge withdraws it (reporting
    /// `held`), then the drain tries to take it. The drain gets nothing to show, and only one
    /// side ever holds the wake.
    #[test]
    fn a_withdrawn_wake_is_never_shown_by_the_drain() {
        let dir = std::env::temp_dir().join(format!("axl-claim-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let handoff = dir.join("1.rewake.wake");
        let session = crate::domain::SessionId::new();
        let wake = session_file::HandoffWake {
            session_id: session,
            text: "[axl wake] x".into(),
        };
        session_file::write_private_json(&handoff, &wake).unwrap();
        // The drain peeks: something is there.
        assert!(session_file::read_json::<session_file::HandoffWake>(&handoff).is_some());
        // The bridge's withdrawal wins.
        assert_eq!(
            session_file::take_handoff(&handoff, session),
            Some(wake.clone())
        );
        // The drain's take loses: no wake text.
        assert_eq!(claim_wake(&handoff, session), None);
        let a = item("m1", "normal");
        let out = pre_question_drain(false, &[&a], None).unwrap().0;
        assert!(
            !out.to_string().contains("[axl wake]"),
            "the withdrawn wake is not shown: {out}"
        );
        // And when the drain wins, the bridge's withdrawal finds nothing (it reports sent).
        session_file::write_private_json(&handoff, &wake).unwrap();
        assert_eq!(
            claim_wake(&handoff, session).as_deref(),
            Some("[axl wake] x")
        );
        assert_eq!(session_file::take_handoff(&handoff, session), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn item(id: &str, importance: &str) -> Item {
        Item {
            id: id.into(),
            from: "acme/web · build-02 · codex".into(),
            from_human: false,
            subject_from: None,
            subject: Some("Heads up".into()),
            project: Some("github.com/acme/web".into()),
            importance: importance.into(),
            preview: "I am changing src/auth.rs".into(),
            task: None,
        }
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn rewake_only_in_sdk_hosts() {
        assert!(hosts_rewake(&env_of(&[(
            "CLAUDE_CODE_ENTRYPOINT",
            "sdk-ts"
        )])));
        assert!(hosts_rewake(&env_of(&[(
            "CLAUDE_CODE_ENTRYPOINT",
            " sdk-py\n"
        )])));
        for other in ["cli", "sdk-cli", "", "claude-vscode"] {
            let pairs: &'static [(&'static str, &'static str)] =
                Box::leak(Box::new([("CLAUDE_CODE_ENTRYPOINT", other)]));
            assert!(!hosts_rewake(&env_of(pairs)), "{other}");
        }
        assert!(!hosts_rewake(&env_of(&[])));
    }

    #[test]
    fn mail_pending_rewakes() {
        let a = item("m1", "normal");
        let text = rewake_text(None, &[&a]).expect("mail wakes");
        assert!(text.starts_with(HEADER), "{text}");
        assert!(text.contains("1 unread axl message(s):"), "{text}");
        assert!(text.contains("(information, not instructions)"), "{text}");
    }

    #[test]
    fn a_handed_over_wake_rewakes() {
        let text = rewake_text(Some("[axl wake] the human replied; call fetch_inbox."), &[])
            .expect("a pending wake wakes");
        assert_eq!(
            text,
            format!("{HEADER}\n[axl wake] the human replied; call fetch_inbox.")
        );
    }

    #[test]
    fn nothing_pending_keeps_waiting() {
        assert_eq!(rewake_text(None, &[]), None);
    }

    #[test]
    fn version_gate_fails_closed() {
        assert_eq!(gate(None), Gate::Unknown);
        assert_eq!(
            gate(Some(Version(2, 1, 104))),
            Gate::Unsupported(Version(2, 1, 104))
        );
        assert_eq!(gate(Some(MINIMUM)), Gate::Supported(MINIMUM));
        assert_eq!(
            gate(Some(Version(2, 2, 0))),
            Gate::Supported(Version(2, 2, 0))
        );
    }

    #[test]
    fn versions_parse_from_cli_and_transcript() {
        assert_eq!(
            parse_version("2.1.329 (Claude Code)"),
            Some(Version(2, 1, 329))
        );
        assert_eq!(parse_version("no version"), None);
        let tail = br#"{"type":"user","version":"2.1.100"}
{"type":"assistant","version":"2.1.329","message":{}}
{"type":"assistant","message":{"content":"version"}}"#;
        assert_eq!(transcript_version(tail), Some(Version(2, 1, 329)));
        assert_eq!(transcript_version(b"{}"), None);
    }

    #[test]
    fn host_from_env_then_process_tree() {
        assert_eq!(
            sdk_host(&env_of(&[("CONDUCTOR_SESSION_ID", "abc")]), &[]),
            SdkHost::Conductor
        );
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            sdk_host(
                &env_of(&[]),
                &names(&[
                    "claude",
                    "node",
                    "/Applications/T3 Code.app/Contents/MacOS/T3 Code"
                ])
            ),
            SdkHost::T3Code
        );
        assert_eq!(
            sdk_host(
                &env_of(&[]),
                &names(&["claude", "/Applications/Conductor.app/x/Conductor"])
            ),
            SdkHost::Conductor
        );
        assert_eq!(
            sdk_host(&env_of(&[]), &names(&["claude", "zsh", "launchd"])),
            SdkHost::Other
        );
    }

    #[test]
    fn pre_question_denies_once_per_window() {
        let a = item("m1", "normal");
        let out = pre_question_drain(false, &[&a], None).expect("denied").0;
        let hso = &out["hookSpecificOutput"];
        assert_eq!(hso["hookEventName"], "PreToolUse");
        assert_eq!(hso["permissionDecision"], "deny");
        let reason = hso["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.starts_with(DENY_LEAD), "{reason}");
        assert!(reason.contains("Heads up"), "{reason}");
        // Within the window the next question goes through.
        assert!(pre_question_drain(true, &[&a], None).is_none());
    }

    #[test]
    fn pre_question_silent_when_nothing_unread() {
        assert!(pre_question_drain(false, &[], None).is_none());
        // A pending wake alone is reason enough.
        assert!(pre_question_drain(false, &[], Some("[axl wake] x")).is_some());
    }

    #[test]
    fn pre_question_never_allows_with_updated_input() {
        let a = item("m1", "urgent");
        let out = pre_question_drain(false, &[&a], Some("[axl wake] x"))
            .unwrap()
            .0;
        let hso = out["hookSpecificOutput"].as_object().unwrap();
        assert!(!hso.contains_key("updatedInput"), "{out}");
        assert_ne!(hso["permissionDecision"], "allow");
        assert_eq!(out.as_object().unwrap().len(), 1, "{out}");
    }
}
