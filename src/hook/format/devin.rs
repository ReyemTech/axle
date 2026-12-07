//! Devin CLI hooks (the `hooks` key of `~/.config/devin/config.json`, Claude Code's schema).
//!
//! What Devin sends on stdin (docs.devin.ai, CLI lifecycle hooks): snake_case JSON with
//! `hook_event_name`, a stable `session_id` and a per-turn `prompt_id`; SessionStart adds
//! `source` (`startup` or `resume`), UserPromptSubmit `prompt`, tool events `tool_name`,
//! `tool_input` (and PostToolUse `tool_response`), Stop `stop_hook_active`. There is no
//! `cwd`: Devin sets `DEVIN_PROJECT_DIR` for every hook instead.
//!
//! What Devin reads on stdout is Claude Code's shape: `hookSpecificOutput.additionalContext`
//! (SessionStart, UserPromptSubmit, PostToolUse) and `{"decision":"block","reason":…}` on
//! Stop. So only the input is adapted.

use serde_json::{Value, json};

/// The variable Devin sets for every hook it runs: the project root.
pub const PROJECT_ENV: &str = "DEVIN_PROJECT_DIR";

/// Whether this hook process was started by Devin. Devin also loads Claude Code's hook
/// files (`~/.claude/settings.json`, a project's `.claude/settings.json`) by default; the
/// Claude Code hook stays silent there, so a Devin session is not registered a second time
/// as Claude Code.
pub fn inside_devin(env: &(dyn Fn(&str) -> Option<String> + Sync)) -> bool {
    env(PROJECT_ENV).is_some_and(|v| !v.trim().is_empty())
}

/// Devin's tool names as the hook logic knows them (Claude Code's), so a work tool still
/// counts as work. Anything else keeps its own name.
fn tool_name(name: &str) -> &str {
    match name {
        "exec" => "Bash",
        "edit" | "multi_edit" => "Edit",
        "write" => "Write",
        other => other,
    }
}

/// A Devin payload in Claude Code's shape: the tool name mapped, and `cwd` from
/// `DEVIN_PROJECT_DIR` when the payload has none. An unreadable payload stays as it is.
pub fn stdin(raw: &str, project_dir: Option<&str>) -> String {
    let Ok(Value::Object(mut v)) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    if let Some(tool) = v.get("tool_name").and_then(Value::as_str) {
        let mapped = tool_name(tool).to_string();
        v.insert("tool_name".into(), json!(mapped));
    }
    if !v.get("cwd").is_some_and(Value::is_string)
        && let Some(dir) = project_dir.filter(|d| d.starts_with('/'))
    {
        v.insert("cwd".into(), json!(dir));
    }
    Value::Object(v).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_reads_as_claude_code() {
        let raw = r#"{"hook_event_name":"PostToolUse","session_id":"d-1","prompt_id":"p","tool_name":"exec","tool_input":{"command":"ls"}}"#;
        let v: Value = serde_json::from_str(&stdin(raw, Some("/w"))).unwrap();
        assert_eq!(v["tool_name"], "Bash");
        assert_eq!(v["cwd"], "/w");
        assert_eq!(v["session_id"], "d-1");
        assert_eq!(v["tool_input"]["command"], "ls");
        // A payload's own cwd wins; a relative project dir is not a cwd.
        let v: Value = serde_json::from_str(&stdin(r#"{"cwd":"/x"}"#, Some("/w"))).unwrap();
        assert_eq!(v["cwd"], "/x");
        let v: Value = serde_json::from_str(&stdin("{}", Some("rel"))).unwrap();
        assert!(v.get("cwd").is_none());
        assert_eq!(stdin("not json", Some("/w")), "not json");
    }

    #[test]
    fn devin_is_told_by_its_project_dir() {
        assert!(inside_devin(&|k| (k == PROJECT_ENV).then(|| "/w".into())));
        assert!(!inside_devin(&|k| (k == PROJECT_ENV).then(|| " ".into())));
        assert!(!inside_devin(&|_| None));
    }
}
