//! Kiro CLI hooks (`~/.kiro/hooks/axle.json`, `version: "v1"`).
//!
//! What Kiro sends on stdin (kiro.dev hook types): snake_case JSON with `hook_event_name`,
//! `cwd` and `session_id` on every event, plus `tool_name` and `tool_input` on tool events.
//! That is already the shape the hook logic reads, so the payload passes as it is.
//!
//! What Kiro reads on stdout (kiro.dev hook actions): on exit 0 the command's stdout, as
//! plain text, is added to the agent's context. Kiro does not read Claude Code's
//! `hookSpecificOutput` JSON, so the hook logic's `additionalContext` is printed as bare
//! text, and anything else (a Stop `decision`) is dropped.

use serde_json::Value;

/// The hook logic's Claude Code output as the plain text Kiro adds to the context: the
/// `additionalContext`, or nothing.
pub fn output(stdout: Option<&str>) -> Option<String> {
    let v: Value = serde_json::from_str(stdout?).ok()?;
    let text = v
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)?;
    (!text.trim().is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn context_is_plain_text() {
        let ctx = json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit",
            "additionalContext": "1 unread axl message"}});
        assert_eq!(
            output(Some(&ctx.to_string())).as_deref(),
            Some("1 unread axl message")
        );
        let block = json!({"decision": "block", "reason": "read it"});
        assert_eq!(output(Some(&block.to_string())), None);
        assert_eq!(output(Some("not json")), None);
        assert_eq!(output(None), None);
    }
}
