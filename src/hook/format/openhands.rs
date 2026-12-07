//! OpenHands hooks (the Axle plugin's `hooks/hooks.json`). OpenHands sends snake_case hook
//! fields and accepts top-level `additionalContext` plus a top-level `decision`.

use serde_json::{Map, Value};

use super::super::Event;

/// The conversation id OpenHands exposes to hook processes.
pub const SESSION_ENV: &str = "OPENHANDS_SESSION_ID";
/// The conversation's workspace, as OpenHands exposes it to hook processes.
pub const PROJECT_DIR_ENV: &str = "OPENHANDS_PROJECT_DIR";
/// Set by the Agent Server in its own environment at startup, so every process it starts
/// (an ACP agent such as Claude Code, and that agent's hooks) inherits it.
pub const SERVER_ENV: &str = "OH_INTERNAL_SERVER_URL";

/// Whether this process runs under an OpenHands Agent Server.
pub fn inside_openhands(env: &(dyn Fn(&str) -> Option<String> + Sync)) -> bool {
    env(SERVER_ENV).is_some_and(|v| !v.trim().is_empty())
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdin_maps_snake_case_fields() {
        let raw = r#"{"event_type":"Stop","session_id":"from-payload","working_dir":"/w",
            "tool_name":"finish","message":"hi","metadata":{"reason":"agent_finished"}}"#;
        let v: Value = serde_json::from_str(&stdin(raw, None)).unwrap();
        assert_eq!(v["hook_event_name"], "Stop");
        assert_eq!(v["session_id"], "from-payload");
        assert_eq!(v["cwd"], "/w");
        assert_eq!(v["tool_name"], "finish");
        assert_eq!(v["message"], "hi");
        assert_eq!(v["reason"], "agent_finished");
        assert!(v.get("event_type").is_none());
        // The environment's conversation id wins; a blank one does not.
        let v: Value = serde_json::from_str(&stdin(raw, Some("conv-1"))).unwrap();
        assert_eq!(v["session_id"], "conv-1");
        let v: Value = serde_json::from_str(&stdin(raw, Some("  "))).unwrap();
        assert_eq!(v["session_id"], "from-payload");
        // Not JSON: passed through.
        assert_eq!(stdin("nope", None), "nope");
    }

    #[test]
    fn output_is_top_level() {
        let claude = r#"{"hookSpecificOutput":{"hookEventName":"Stop","additionalContext":"mail"},
            "decision":"block","reason":"read it"}"#;
        let v: Value = serde_json::from_str(&output(Event::Stop, Some(claude)).unwrap()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"additionalContext":"mail","decision":"block","reason":"read it"})
        );
        let blank = r#"{"hookSpecificOutput":{"additionalContext":"  "}}"#;
        assert_eq!(output(Event::UserPromptSubmit, Some(blank)), None);
        assert_eq!(output(Event::Stop, None), None);
        assert_eq!(output(Event::Stop, Some("not json")), None);
    }

    #[test]
    fn inside_openhands_needs_the_server_url() {
        assert!(inside_openhands(
            &|k| (k == SERVER_ENV).then(|| "http://127.0.0.1:1".into())
        ));
        assert!(!inside_openhands(&|k| (k == SERVER_ENV).then(|| " ".into())));
        assert!(!inside_openhands(&|_| None));
    }
}
