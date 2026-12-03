//! GitHub Copilot CLI hooks (`~/.copilot/hooks/axle.json`, version 1, camelCase events).
//!
//! What Copilot sends on stdin (camelCase payload, GitHub's hooks reference): every event
//! has `sessionId`, `timestamp` and `cwd`; `sessionStart` adds `source` (`startup`, `resume`
//! or `new`); `postToolUse` adds `toolName`, `toolArgs` and `toolResult`; `agentStop` adds
//! `transcriptPath`, `stopReason` and `stop_hook_active`.
//!
//! What Copilot reads on stdout: `sessionStart` and `postToolUse` take a top-level
//! `additionalContext`; `agentStop` takes `decision` (`block` forces another turn) and
//! `reason`. Copilot ends a turn after 8 blocks in a row; Axle's own loop guard
//! (`stop_hook_active`) stops at one.

use serde_json::{Map, Value, json};

/// The variable Copilot sets for its shell commands, hooks and MCP servers.
pub use crate::bridge::adapters::copilot::SESSION_ENV;

/// Whether this process runs under Copilot. Copilot also runs a project's
/// `.claude/settings.json` hooks; the Claude Code hook stays silent there, so a Copilot
/// session is not registered a second time as Claude Code.
pub fn inside_copilot(env: &(dyn Fn(&str) -> Option<String> + Sync)) -> bool {
    env(SESSION_ENV).is_some_and(|v| !v.trim().is_empty())
}

/// Copilot's session id from a hook payload.
pub fn session_id(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let id = v.get("sessionId")?.as_str()?.trim();
    (!id.is_empty() && id.len() <= 256).then(|| id.to_string())
}

/// Copilot's tool names as the hook logic knows them (Claude Code's), so a work tool still
/// counts as work. Anything else keeps its own name.
fn tool_name(name: &str) -> &str {
    match name {
        "bash" => "Bash",
        "edit" | "str_replace" | "str_replace_editor" => "Edit",
        "create" | "write" => "Write",
        other => other,
    }
}

/// A Copilot payload in Claude Code's shape: `session_id`, `cwd`, `source` (`new` reads
/// as `clear`, a fresh conversation in the same process), `tool_name`, `tool_input` and
/// `stop_hook_active`. An unreadable payload stays as it is: the hook logic treats it as
/// it treats any unreadable payload.
pub fn claude_stdin(raw: &str) -> String {
    let Ok(Value::Object(v)) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    let mut out = Map::new();
    let text = |k: &str| v.get(k).and_then(Value::as_str);
    if let Some(id) = text("sessionId") {
        out.insert("session_id".into(), json!(id));
    }
    if let Some(cwd) = text("cwd") {
        out.insert("cwd".into(), json!(cwd));
    }
    if let Some(source) = text("source") {
        let source = if source == "new" { "clear" } else { source };
        out.insert("source".into(), json!(source));
    }
    if let Some(tool) = text("toolName") {
        out.insert("tool_name".into(), json!(tool_name(tool)));
    }
    if let Some(args) = v.get("toolArgs") {
        // `toolArgs` may arrive as a JSON string.
        let args = match args {
            Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| args.clone()),
            other => other.clone(),
        };
        out.insert("tool_input".into(), args);
    }
    if let Some(active) = v.get("stop_hook_active").and_then(Value::as_bool) {
        out.insert("stop_hook_active".into(), json!(active));
    }
    Value::Object(out).to_string()
}

/// The hook logic's Claude Code output in Copilot's shape: `hookSpecificOutput.
/// additionalContext` becomes a top-level `additionalContext`; `decision` and `reason`
/// pass as they are. Anything Copilot would not read is dropped.
pub fn output(stdout: &str) -> Option<String> {
    let v: Value = serde_json::from_str(stdout).ok()?;
    let mut out = Map::new();
    if let Some(ctx) = v
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
    {
        out.insert("additionalContext".into(), json!(ctx));
    }
    for key in ["decision", "reason"] {
        if let Some(x) = v.get(key).filter(|x| x.is_string()) {
            out.insert(key.into(), x.clone());
        }
    }
    (!out.is_empty()).then(|| Value::Object(out).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_reads_as_claude_code() {
        let raw = r#"{"sessionId":"s-1","timestamp":1,"cwd":"/w","toolName":"bash","toolArgs":"{\"command\":\"ls\"}","toolResult":{"resultType":"success"}}"#;
        let v: Value = serde_json::from_str(&claude_stdin(raw)).unwrap();
        assert_eq!(
            v,
            json!({"session_id": "s-1", "cwd": "/w", "tool_name": "Bash", "tool_input": {"command": "ls"}})
        );
        let stop: Value = serde_json::from_str(&claude_stdin(
            r#"{"sessionId":"s","stop_hook_active":true,"transcriptPath":"/t"}"#,
        ))
        .unwrap();
        assert_eq!(stop["stop_hook_active"], true);
        assert!(stop.get("transcript_path").is_none());
        let new: Value =
            serde_json::from_str(&claude_stdin(r#"{"sessionId":"s","source":"new"}"#)).unwrap();
        assert_eq!(new["source"], "clear");
        assert_eq!(claude_stdin("not json"), "not json");
    }

    #[test]
    fn output_is_copilot_shaped() {
        let ctx = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": "mail"}});
        assert_eq!(
            output(&ctx.to_string()).as_deref(),
            Some(r#"{"additionalContext":"mail"}"#)
        );
        let block = json!({"decision": "block", "reason": "read it"});
        let v: Value = serde_json::from_str(&output(&block.to_string()).unwrap()).unwrap();
        assert_eq!(v, block);
        assert_eq!(output("{}"), None);
        assert_eq!(output("nope"), None);
    }

    #[test]
    fn session_id_is_read() {
        assert_eq!(
            session_id(r#"{"sessionId":" s-9 "}"#).as_deref(),
            Some("s-9")
        );
        assert_eq!(session_id(r#"{"sessionId":""}"#), None);
        assert_eq!(session_id("x"), None);
    }
}
