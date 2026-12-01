//! Which Codex thread belongs to which Axle session (harness adapters design, step 1,
//! "Identity"). A wake must never start a turn in another session's thread, so a binding
//! is made only on evidence that names exactly one bridge.
//!
//! The problem: under Codex's app-server daemon every Codex bridge on the machine is a
//! child of the same daemon process, so `<daemon-pid>.json` is whichever bridge wrote it
//! last, and a hook (also a child of the daemon) cannot tell which bridge is its own.
//!
//! The evidence, strongest first:
//! 0. **The bind probe.** A hook that cannot tell the bridges apart asks the daemon to call
//!    `whoami` on its thread's own MCP connection (`mcpServer/tool/call` with `threadId`),
//!    with `_meta` `{threadId, "axl/bind": true}`. Codex routes it to that thread's bridge
//!    only (verified on Codex 0.172), which records the meta like any call (1.) and answers
//!    locally. The hook then resolves by meta.
//! 1. **Per-request identity.** When a tool call's `_meta` names the Codex thread, the bridge
//!    records it as its own (`<pid>.<session>.codex-meta.json`). Which keys Codex sends is
//!    not verified; `meta_thread` lists the ones Axle accepts.
//! 2. **Only one bridge.** At SessionStart, exactly one live Codex bridge under the hook's
//!    harness process (a plain TUI without the daemon, or the app-server `axl codex` runs).
//! 3. **A matching tool call.** A PostToolUse hook for an Axle tool whose name and
//!    arguments match the last call exactly one live bridge served, within a minute.
//!
//! Anything else is ambiguous: no record is written, and the adapter reports `wake: none`
//! with the reason "ambiguous thread binding". The session falls back to pull.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::session_file::{self, ChannelRecord, CodexVia, WakeFile};
use crate::domain::SessionId;

/// The `_meta` key that marks a hook's bind probe (`true`).
pub const PROBE_KEY: &str = "axl/bind";
/// The tool a bind probe calls. It is answered by the bridge, never forwarded.
pub const PROBE_TOOL: &str = "whoami";
/// What the bridge answers a bind probe with.
pub const PROBE_ANSWER: &str = "axle: thread noted";

/// The reason a session without a unique binding reports.
pub const AMBIGUOUS: &str = "ambiguous thread binding";
/// How old a bridge's last tool call may be to match a PostToolUse hook.
const CALL_WINDOW_SECS: i64 = 60;

/// `<pid>.<session>.codex-bridge.json`: a live Codex bridge under `pid`.
pub fn bridge_path(home: &Path, pid: u32, session: SessionId) -> PathBuf {
    session_file::path(home, pid).with_extension(format!("{session}.codex-bridge.json"))
}

/// `<pid>.<session>.codex-call.json`: the last tool call that bridge served.
pub fn call_path(home: &Path, pid: u32, session: SessionId) -> PathBuf {
    session_file::path(home, pid).with_extension(format!("{session}.codex-call.json"))
}

/// `<pid>.<session>.codex-meta.json`: the thread the bridge's own requests named.
pub fn meta_path(home: &Path, pid: u32, session: SessionId) -> PathBuf {
    session_file::path(home, pid).with_extension(format!("{session}.codex-meta.json"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeMark {
    pub session_id: SessionId,
    pub bridge_pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastCall {
    pub tool: String,
    /// SHA-256 of the arguments in canonical JSON (keys sorted).
    pub args_sha: String,
    /// Unix seconds.
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaThread {
    pub thread_id: String,
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    crate::install::fsutil::write_atomic(path, &bytes, 0o600)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Marks this bridge as live under `pid` (the bridge calls it at start).
pub fn mark_bridge(home: &Path, pid: u32, session: SessionId) -> std::io::Result<()> {
    write_json(
        &bridge_path(home, pid, session),
        &BridgeMark {
            session_id: session,
            bridge_pid: std::process::id(),
        },
    )
}

/// Removes the bridge's binding files (at exit).
pub fn unmark_bridge(home: &Path, pid: u32, session: SessionId) {
    for p in [
        bridge_path(home, pid, session),
        call_path(home, pid, session),
        meta_path(home, pid, session),
    ] {
        let _ = std::fs::remove_file(p);
    }
}

/// Canonical JSON (object keys sorted at every level), for comparing arguments.
pub fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&m[k])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

pub fn args_sha(args: &Value) -> String {
    let digest = Sha256::digest(canonical(args).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Records the tool call a bridge just served (best effort).
pub fn record_call(home: &Path, pid: u32, session: SessionId, tool: &str, args: &Value, at: i64) {
    let _ = write_json(
        &call_path(home, pid, session),
        &LastCall {
            tool: tool.to_string(),
            args_sha: args_sha(args),
            at,
        },
    );
}

/// The Codex thread a request's `_meta` names, if any. The keys are inferred from the Codex
/// binary, not documented: `threadId`, `thread_id`, `codex/threadId`, or `thread_id` /
/// `threadId` inside `x-codex-turn-metadata`.
pub fn meta_thread(meta: &serde_json::Map<String, Value>) -> Option<String> {
    let direct = ["threadId", "thread_id", "codex/threadId"]
        .iter()
        .find_map(|k| meta.get(*k).and_then(Value::as_str));
    let nested = || {
        let m = meta.get("x-codex-turn-metadata")?;
        // Sent as an object, or as a JSON string.
        let m = match m {
            Value::String(s) => serde_json::from_str::<Value>(s).ok()?,
            other => other.clone(),
        };
        ["thread_id", "threadId"]
            .iter()
            .find_map(|k| m.get(*k).and_then(Value::as_str).map(str::to_string))
    };
    direct
        .map(str::to_string)
        .or_else(nested)
        .map(|t| t.trim().to_string())
        .filter(|t| valid_thread(t))
}

/// Whether a request is a hook's bind probe: `whoami` with `_meta` `axl/bind: true` and a
/// valid thread.
pub fn is_probe(tool: &str, meta: &serde_json::Map<String, Value>) -> bool {
    tool == PROBE_TOOL
        && meta.get(PROBE_KEY).and_then(Value::as_bool) == Some(true)
        && meta_thread(meta).is_some()
}

/// The `mcpServer/tool/call` parameters of the bind probe for `thread`.
pub fn probe_params(thread: &str) -> Value {
    serde_json::json!({
        "server": "axle",
        "threadId": thread,
        "tool": PROBE_TOOL,
        "arguments": {},
        "_meta": { "threadId": thread, PROBE_KEY: true },
    })
}

/// The live session `thread` is bound to under `pid`, if any.
pub fn bound_session(home: &Path, pid: u32, thread: &str) -> Option<SessionId> {
    live_bridges(home, pid).into_iter().find(|s| {
        session_file::read_wake(&session_file::session_wake_path(home, pid, *s))
            .filter(|w| w.session_id == *s)
            .is_some_and(|w| w.codex().is_some_and(|(t, _, _)| t == thread))
    })
}

pub fn valid_thread(t: &str) -> bool {
    !t.is_empty() && t.len() <= 128 && !t.contains(char::is_whitespace)
}

/// Records the thread this bridge's own request named.
pub fn record_meta(home: &Path, pid: u32, session: SessionId, thread: &str) {
    let path = meta_path(home, pid, session);
    if read_json::<MetaThread>(&path).is_some_and(|m| m.thread_id == thread) {
        return;
    }
    let _ = write_json(
        &path,
        &MetaThread {
            thread_id: thread.to_string(),
        },
    );
}

/// The thread this session's own requests named, if any.
pub fn read_meta(home: &Path, pid: u32, session: SessionId) -> Option<String> {
    read_json::<MetaThread>(&meta_path(home, pid, session)).map(|m| m.thread_id)
}

/// Whether process `pid` exists.
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists; nothing is sent.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The sessions of every live Codex bridge under `pid`.
pub fn live_bridges(home: &Path, pid: u32) -> Vec<SessionId> {
    let dir = home.join(".axl").join("sessions");
    let prefix = format!("{pid}.");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<SessionId> = entries
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            let rest = name.strip_prefix(&prefix)?;
            rest.strip_suffix(".codex-bridge.json")?;
            let mark: BridgeMark = read_json(&dir.join(&name))?;
            alive(mark.bridge_pid).then_some(mark.session_id)
        })
        .collect();
    out.sort_by_key(|s| s.to_string());
    out.dedup();
    out
}

/// What a hook knows about the event it runs for.
pub enum Evidence<'a> {
    /// SessionStart: no tool call yet.
    Start,
    /// Only the bridges' own requests (a bind probe from a later hook, Stop): never the
    /// "only one bridge" rule.
    MetaOnly,
    /// PostToolUse of `tool` with `args`, at unix second `now`.
    ToolCall {
        tool: &'a str,
        args: &'a Value,
        now: i64,
    },
}

/// Whether a hook's tool name (`mcp__axle__whoami`, `axle.whoami`, …) is the bridge's
/// `tool`, served by an Axle server.
fn same_tool(hook_tool: &str, tool: &str) -> bool {
    hook_tool == tool
        || (hook_tool.contains("axle")
            && hook_tool
                .strip_suffix(tool)
                .is_some_and(|rest| rest.ends_with(['_', '.', '/', ':'])))
}

/// The one session `thread` belongs to under `pid`, or `None` when the evidence does not
/// name exactly one live bridge.
pub fn resolve(home: &Path, pid: u32, thread: &str, evidence: &Evidence<'_>) -> Option<SessionId> {
    let live = live_bridges(home, pid);
    // A bridge whose own requests named the thread.
    let by_meta: Vec<SessionId> = live
        .iter()
        .copied()
        .filter(|s| read_meta(home, pid, *s).as_deref() == Some(thread))
        .collect();
    if by_meta.len() == 1 {
        return by_meta.first().copied();
    }
    if by_meta.len() > 1 {
        return None;
    }
    match evidence {
        Evidence::Start => (live.len() == 1).then(|| live[0]),
        Evidence::MetaOnly => None,
        Evidence::ToolCall { tool, args, now } => {
            let sha = args_sha(args);
            let matches: Vec<SessionId> = live
                .iter()
                .copied()
                .filter(|s| {
                    read_json::<LastCall>(&call_path(home, pid, *s)).is_some_and(|c| {
                        same_tool(tool, &c.tool)
                            && c.args_sha == sha
                            && (now - c.at).abs() <= CALL_WINDOW_SECS
                    })
                })
                .collect();
            (matches.len() == 1).then(|| matches[0])
        }
    }
}

/// Binds `thread` to `session` under `pid`: writes the record in the session's wake file
/// and drops the same thread from every other session's file, so one thread has at most
/// one session.
pub fn bind(
    home: &Path,
    pid: u32,
    session: SessionId,
    thread: &str,
    via: CodexVia,
    host: Option<String>,
) {
    for other in live_bridges(home, pid) {
        if other == session {
            continue;
        }
        let path = session_file::session_wake_path(home, pid, other);
        if let Some(mut w) = session_file::read_wake(&path)
            && w.codex().is_some_and(|(t, _, _)| t == thread)
        {
            w.channels
                .retain(|c| !matches!(c, ChannelRecord::CodexAppServer { .. }));
            let _ = session_file::write_wake(&path, &w);
        }
    }
    let path = session_file::session_wake_path(home, pid, session);
    let before = session_file::read_wake(&path).filter(|w| w.session_id == session);
    let mut wake = before.clone().unwrap_or_else(|| WakeFile::new(session));
    wake.put(ChannelRecord::CodexAppServer {
        thread_id: thread.to_string(),
        via,
        host,
    });
    if before.as_ref() != Some(&wake) {
        let _ = session_file::write_wake(&path, &wake);
    }
}

/// Whether `thread` is bound to `session` under `pid` and to no other live session, and
/// the session's own requests (when they named one) agree. Checked before every turn.
pub fn bound_to(home: &Path, pid: u32, session: SessionId, thread: &str) -> bool {
    let ours = session_file::read_wake(&session_file::session_wake_path(home, pid, session))
        .filter(|w| w.session_id == session)
        .is_some_and(|w| w.codex().is_some_and(|(t, _, _)| t == thread));
    if !ours {
        return false;
    }
    if read_meta(home, pid, session).is_some_and(|m| m != thread) {
        return false;
    }
    !live_bridges(home, pid).into_iter().any(|other| {
        other != session
            && session_file::read_wake(&session_file::session_wake_path(home, pid, other))
                .is_some_and(|w| w.codex().is_some_and(|(t, _, _)| t == thread))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_sorts_keys() {
        let a: Value =
            serde_json::from_str(r#"{"b":1,"a":{"d":[1,{"y":2,"x":1}],"c":"s"}}"#).unwrap();
        assert_eq!(
            canonical(&a),
            r#"{"a":{"c":"s","d":[1,{"x":1,"y":2}]},"b":1}"#
        );
    }

    #[test]
    fn meta_thread_reads_the_known_keys() {
        let m = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            meta_thread(&m(serde_json::json!({"threadId": "t1"}))).as_deref(),
            Some("t1")
        );
        assert_eq!(
            meta_thread(&m(
                serde_json::json!({"x-codex-turn-metadata": {"thread_id": "t2"}})
            ))
            .as_deref(),
            Some("t2")
        );
        assert_eq!(
            meta_thread(&m(
                serde_json::json!({"x-codex-turn-metadata": "{\"threadId\":\"t3\"}"})
            ))
            .as_deref(),
            Some("t3")
        );
        assert_eq!(
            meta_thread(&m(serde_json::json!({"progressToken": 1}))),
            None
        );
    }

    #[test]
    fn probe_needs_the_flag_a_thread_and_whoami() {
        let m = |v: Value| v.as_object().unwrap().clone();
        let probe = m(probe_params("t1")["_meta"].clone());
        assert!(is_probe("whoami", &probe));
        assert!(!is_probe("task_get", &probe));
        assert!(!is_probe(
            "whoami",
            &m(serde_json::json!({"threadId": "t1"}))
        ));
        assert!(!is_probe(
            "whoami",
            &m(serde_json::json!({"axl/bind": true}))
        ));
        assert!(!is_probe(
            "whoami",
            &m(serde_json::json!({"threadId": "t1", "axl/bind": "yes"}))
        ));
    }

    /// A short-lived child, so a bridge mark names a live pid other than the test's.
    fn live_pid() -> (std::process::Child, u32) {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        (child, pid)
    }

    fn mark_as(home: &Path, pid: u32, session: SessionId, bridge_pid: u32) {
        write_json(
            &bridge_path(home, pid, session),
            &BridgeMark {
                session_id: session,
                bridge_pid,
            },
        )
        .unwrap();
    }

    #[test]
    fn probe_meta_binds_only_that_bridge() {
        let dir = std::env::temp_dir().join(format!("axl-bind-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".axl").join("sessions")).unwrap();
        let (mut c1, p1) = live_pid();
        let (mut c2, p2) = live_pid();
        let (a, b) = (SessionId::new(), SessionId::new());
        let daemon = 4242;
        mark_as(&dir, daemon, a, p1);
        mark_as(&dir, daemon, b, p2);
        // Two bridges, no probe yet: nothing names one.
        assert_eq!(resolve(&dir, daemon, "thread-b", &Evidence::Start), None);
        // The probe reached b's bridge only, which recorded the meta.
        let probe = probe_params("thread-b");
        let meta = probe["_meta"].as_object().unwrap();
        record_meta(&dir, daemon, b, &meta_thread(meta).unwrap());
        assert_eq!(resolve(&dir, daemon, "thread-b", &Evidence::Start), Some(b));
        assert_eq!(
            resolve(&dir, daemon, "thread-b", &Evidence::MetaOnly),
            Some(b)
        );
        // The other thread gets nothing, and a's session is never named.
        assert_eq!(resolve(&dir, daemon, "thread-a", &Evidence::Start), None);
        assert_eq!(resolve(&dir, daemon, "thread-a", &Evidence::MetaOnly), None);
        bind(&dir, daemon, b, "thread-b", CodexVia::Proxy {}, None);
        assert_eq!(bound_session(&dir, daemon, "thread-b"), Some(b));
        assert_eq!(bound_session(&dir, daemon, "thread-a"), None);
        assert!(bound_to(&dir, daemon, b, "thread-b"));
        assert!(!bound_to(&dir, daemon, a, "thread-b"));
        let _ = (c1.kill(), c2.kill(), c1.wait(), c2.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_only_never_uses_the_single_bridge_rule() {
        let dir = std::env::temp_dir().join(format!("axl-bind-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".axl").join("sessions")).unwrap();
        let (mut c1, p1) = live_pid();
        let a = SessionId::new();
        mark_as(&dir, 77, a, p1);
        assert_eq!(resolve(&dir, 77, "t", &Evidence::Start), Some(a));
        assert_eq!(resolve(&dir, 77, "t", &Evidence::MetaOnly), None);
        let _ = (c1.kill(), c1.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_names_match_with_a_prefix() {
        assert!(same_tool("mcp__axle__whoami", "whoami"));
        assert!(same_tool("whoami", "whoami"));
        assert!(!same_tool("mcp__other__whoami", "whoami"));
        assert!(!same_tool("mcp__axle__notwhoami", "whoami"));
    }
}
