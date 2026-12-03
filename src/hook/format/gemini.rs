//! Gemini CLI uses `decision: deny` for an `AfterAgent` retry; the shared hook engine uses
//! the equivalent Codex `decision: block` response internally.

use serde_json::Value;

use super::super::Event;

/// Formats shared hook output for Gemini CLI. Non-blocking output already follows the
/// common hook context schema and is returned byte-for-byte.
pub fn format(event: Event, output: Option<&str>) -> Option<String> {
    let output = output?;
    if event != Event::Stop {
        return Some(output.to_string());
    }
    let mut value: Value = serde_json::from_str(output).ok()?;
    if value.get("decision").and_then(Value::as_str) == Some("block") {
        value["decision"] = Value::String("deny".into());
    }
    Some(value.to_string())
}
