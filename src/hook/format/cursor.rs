//! Cursor command hooks use `conversation_id` and Cursor-specific JSON output fields.

use serde_json::{Map, Value, json};

use super::super::Event;

/// Translate Cursor's hook payload into the shared hook engine's Claude Code-shaped input.
pub fn stdin(raw: &str) -> String {
    let Ok(Value::Object(input)) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    let mut out = Map::new();
    for key in ["source", "stop_hook_active"] {
        if let Some(value) = input.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(loop_count) = input.get("loop_count").and_then(Value::as_u64) {
        out.insert("stop_hook_active".into(), json!(loop_count > 0));
    }
    if let Some(id) = input
        .get("session_id")
        .or_else(|| input.get("conversation_id"))
    {
        out.insert("session_id".into(), id.clone());
    }
    if let Some(cwd) = input.get("cwd").and_then(Value::as_str).or_else(|| {
        input
            .get("workspace_roots")
            .and_then(Value::as_array)
            .and_then(|roots| roots.first())
            .and_then(Value::as_str)
    }) {
        out.insert("cwd".into(), json!(cwd));
    }
    Value::Object(out).to_string()
}

/// Translate the shared hook output into Cursor's sessionStart and stop response schemas.
pub fn output(event: Event, output: Option<&str>) -> Option<String> {
    let output = output?;
    let value: Value = serde_json::from_str(output).ok()?;
    match event {
        Event::SessionStart => {
            let context = value
                .pointer("/hookSpecificOutput/additionalContext")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut cursor = Map::new();
            if let Some(context) = context {
                cursor.insert("additional_context".into(), json!(context));
            }
            Some(Value::Object(cursor).to_string())
        }
        Event::Stop => {
            if value.get("decision").and_then(Value::as_str) == Some("block") {
                let reason = value.get("reason")?.as_str()?;
                Some(json!({"followup_message": reason}).to_string())
            } else {
                None
            }
        }
        _ => Some(output.to_string()),
    }
}
