//! Gemini CLI names shared user-prompt submissions `BeforeAgent` and uses `decision: deny`
//! for turn retries; the shared hook engine uses Codex's `decision: block` internally.

use serde_json::Value;

use super::super::Event;

/// Formats shared hook output for Gemini CLI, translating the hook event name and the
/// shared engine's `block` decision into Gemini's `deny` value.
pub fn format(event: Event, output: Option<&str>) -> Option<String> {
    let output = output?;
    if !matches!(event, Event::Stop | Event::UserPromptSubmit) {
        return Some(output.to_string());
    }
    let mut value: Value = serde_json::from_str(output).ok()?;
    if value.get("decision").and_then(Value::as_str) == Some("block") {
        value["decision"] = Value::String("deny".into());
    }
    if event == Event::UserPromptSubmit
        && value
            .pointer("/hookSpecificOutput/hookEventName")
            .and_then(Value::as_str)
            == Some("UserPromptSubmit")
    {
        value["hookSpecificOutput"]["hookEventName"] = Value::String("BeforeAgent".into());
    }
    Some(value.to_string())
}
