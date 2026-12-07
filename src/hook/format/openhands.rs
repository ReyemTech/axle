//! OpenHands hooks (`.openhands/hooks.json`). OpenHands sends snake_case hook fields and
//! accepts top-level `additionalContext` plus a top-level `decision`.

use serde_json::{Map, Value};

use super::super::Event;

/// The conversation id OpenHands exposes to hook processes.
pub const SESSION_ENV: &str = "OPENHANDS_SESSION_ID";

/// Convert OpenHands' snake_case event payload to the fields Axle's hook logic reads.
/// The environment's conversation id is authoritative when present.
pub fn stdin(raw: &str, env_session: Option<&str>) -> String {
    let Ok(Value::Object(input)) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    let mut output = Map::new();
    let session = env_session
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            input
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let Some(session) = session {
        output.insert("session_id".into(), Value::String(session.to_string()));
    }
    for (from, to) in [
        ("event_type", "hook_event_name"),
        ("working_dir", "cwd"),
        ("tool_name", "tool_name"),
        ("tool_input", "tool_input"),
        ("tool_response", "tool_response"),
        ("message", "message"),
    ] {
        if let Some(value) = input.get(from) {
            output.insert(to.into(), value.clone());
        }
    }
    if let Some(reason) = input
        .get("metadata")
        .and_then(|metadata| metadata.get("reason"))
    {
        output.insert("reason".into(), reason.clone());
    }
    Value::Object(output).to_string()
}

/// Translate Claude-shaped hook output to OpenHands' output contract.
pub fn output(_event: Event, stdout: Option<&str>) -> Option<String> {
    let input: Value = serde_json::from_str(stdout?).ok()?;
    let mut output = Map::new();
    if let Some(context) = input
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        output.insert(
            "additionalContext".into(),
            Value::String(context.to_string()),
        );
    }
    for key in ["decision", "reason"] {
        if let Some(value) = input.get(key) {
            output.insert(key.into(), value.clone());
        }
    }
    (!output.is_empty()).then(|| Value::Object(output).to_string())
}
