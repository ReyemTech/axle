//! Grok Build hooks (`~/.grok/hooks/axle.json`, Claude Code's hook schema).
//!
//! What Grok sends on stdin (Grok Build hooks guide, grok 1.0.45): a camelCase envelope,
//! `hookEventName`, `sessionId`, `cwd`, `workspaceRoot`, `timestamp`, plus snake_case
//! aliases of some keys (`session_id`, `hook_event_name`, `tool_name`, `tool_input`,
//! `tool_response`). SessionStart adds `source`; PostToolUse adds `toolName`, `toolInput`
//! and `toolResult`; Stop adds `reason` (`end_turn`, or `channel_closed` / `shutdown` for
//! the extra fire at session end), `stopHookActive`, `lastAssistantMessage` and
//! `backgroundTasks` (`{id, type: shell|monitor|subagent, status, command?, description?}`).
//! Grok sets `GROK_HOOK_EVENT` and `GROK_SESSION_ID` in every hook's environment.
//!
//! What Grok reads on stdout is Claude Code's shape: PostToolUse's
//! `hookSpecificOutput.additionalContext`, and Stop's `{"decision":"block","reason":…}`,
//! which runs another round of the same turn. SessionStart and UserPromptSubmit output never
//! reaches the model, so Axle's SessionStart hook prints nothing.

use serde_json::{Map, Value, json};

/// The variable Grok sets for every hook it runs.
pub const HOOK_ENV: &str = "GROK_HOOK_EVENT";

/// Whether this hook process was started by Grok. Grok also runs Claude Code's
/// (`~/.claude/settings.json`) and Cursor's (`~/.cursor/hooks.json`) hook files by default;
/// those Axle hooks stay silent under Grok, so a Grok session is not registered a second
/// time as another harness.
pub fn inside_grok(env: &(dyn Fn(&str) -> Option<String> + Sync)) -> bool {
    env(HOOK_ENV).is_some_and(|v| !v.trim().is_empty())
}

/// Grok's tool names as the hook logic knows them (Claude Code's), so a work tool still
/// counts as work. Anything else keeps its own name.
fn tool_name(name: &str) -> &str {
    match name {
        "run_terminal_command" => "Bash",
        "search_replace" | "hashline_edit" => "Edit",
        "write" => "Write",
        other => other,
    }
}

/// A Grok payload in Claude Code's shape: `session_id`, `cwd`, `source`, `tool_name`,
/// `tool_input` and `stop_hook_active`. An unreadable payload stays as it is.
pub fn stdin(raw: &str) -> String {
    let Ok(Value::Object(v)) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    let mut out = Map::new();
    let text = |camel: &str, snake: &str| {
        v.get(camel)
            .or_else(|| v.get(snake))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    if let Some(id) = text("sessionId", "session_id") {
        out.insert("session_id".into(), json!(id));
    }
    if let Some(cwd) = text("cwd", "cwd").or_else(|| text("workspaceRoot", "workspace_root")) {
        out.insert("cwd".into(), json!(cwd));
    }
    if let Some(source) = text("source", "source") {
        out.insert("source".into(), json!(source));
    }
    if let Some(tool) = text("toolName", "tool_name") {
        out.insert("tool_name".into(), json!(tool_name(&tool)));
    }
    if let Some(input) = v.get("toolInput").or_else(|| v.get("tool_input")) {
        out.insert("tool_input".into(), input.clone());
    }
    if let Some(active) = v
        .get("stopHookActive")
        .or_else(|| v.get("stop_hook_active"))
        .and_then(Value::as_bool)
    {
        out.insert("stop_hook_active".into(), json!(active));
    }
    Value::Object(out).to_string()
}

/// Whether a Stop payload is Grok's extra fire at session end (`reason` is not `end_turn`):
/// its output is ignored, so nothing may be surfaced or asked for there.
pub fn session_end_stop(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|v| {
        v.get("reason")
            .and_then(Value::as_str)
            .is_some_and(|r| r != "end_turn")
    })
}

/// Whether the Stop payload lists a running Grok monitor that is an `axl watch`. Grok gives
/// a monitor's description (shown as `[monitor] <description>`), not its command, so the
/// nudge asks for the description `axl watch`; a command naming it counts too.
pub fn watch_running(raw: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    let tasks = v
        .get("backgroundTasks")
        .or_else(|| v.get("background_tasks"))
        .and_then(Value::as_array);
    tasks.is_some_and(|tasks| {
        tasks.iter().any(|t| {
            let monitor = t.get("type").and_then(Value::as_str) == Some("monitor");
            let running = t
                .get("status")
                .and_then(Value::as_str)
                .is_none_or(|s| s == "running");
            let names_watch = ["description", "command"].iter().any(|k| {
                t.get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase().contains("axl watch"))
            });
            monitor && running && names_watch
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_reads_as_claude_code() {
        let raw = r#"{"hookEventName":"post_tool_use","sessionId":"g-1","session_id":"g-1","cwd":"/w","workspaceRoot":"/w","toolName":"run_terminal_command","toolInput":{"command":"ls"},"toolResult":{}}"#;
        let v: Value = serde_json::from_str(&stdin(raw)).unwrap();
        assert_eq!(
            v,
            json!({"session_id": "g-1", "cwd": "/w", "tool_name": "Bash", "tool_input": {"command": "ls"}})
        );
        let stop: Value =
            serde_json::from_str(&stdin(r#"{"sessionId":"s","stopHookActive":true}"#)).unwrap();
        assert_eq!(stop["stop_hook_active"], true);
        assert_eq!(stdin("not json"), "not json");
    }

    #[test]
    fn session_end_fire_is_recognised() {
        assert!(session_end_stop(r#"{"reason":"shutdown"}"#));
        assert!(session_end_stop(r#"{"reason":"channel_closed"}"#));
        assert!(!session_end_stop(r#"{"reason":"end_turn"}"#));
        assert!(!session_end_stop(r#"{}"#));
    }

    #[test]
    fn running_watch_monitor_is_seen() {
        let with = r#"{"backgroundTasks":[{"id":"t1","type":"monitor","status":"running","description":"[monitor] axl watch"}]}"#;
        assert!(watch_running(with));
        let shell = r#"{"backgroundTasks":[{"id":"t1","type":"shell","status":"running","command":"axl watch --session x"}]}"#;
        assert!(!watch_running(shell));
        let other = r#"{"backgroundTasks":[{"id":"t1","type":"monitor","status":"running","description":"[monitor] tests"}]}"#;
        assert!(!watch_running(other));
        assert!(!watch_running(r#"{"backgroundTasks":[]}"#));
        assert!(!watch_running("x"));
    }

    #[test]
    fn grok_env_is_detected() {
        assert!(inside_grok(&|k| (k == HOOK_ENV).then(|| "stop".into())));
        assert!(!inside_grok(&|_| None));
    }
}
