//! Antigravity hooks (`~/.gemini/config/hooks.json`, a named `axle` entry), for the
//! Antigravity CLI (`agy`) and the Antigravity App.
//!
//! What Antigravity sends on stdin (Antigravity hooks reference; checked live against agy
//! 1.5.25 and the App 2.38.0): camelCase JSON with `conversationId`, `rootConversationId`,
//! `cwd`, `workspacePaths`, `hookEventName`, `transcriptPath`, `artifactDirectoryPath`,
//! `modelName` and `lastUserInput` on every event. Stop adds `continuationActive` (this stop
//! ends a continuation an earlier Stop hook asked for), `fullyIdle`, `terminationReason`,
//! `executionNum` and `error`. Antigravity also sets `ANTIGRAVITY_CONVERSATION_ID` in every
//! hook's environment.
//!
//! What Antigravity reads on stdout:
//! - SessionStart and PreInvocation: `{"injectSteps":[{"systemMessage":{"systemMessage":…}}]}`.
//!   Only that nested shape is read; a flat `systemMessage` string is silently dropped.
//!   Injected steps stay in the conversation, so the hook injects only new content.
//! - Stop: `{"decision":"continue","reason":…}` re-enters the loop with the reason injected
//!   as a system message. Any other decision lets the stop happen.

use serde_json::{Map, Value, json};

use super::super::Event;

/// The variable Antigravity sets for every hook it runs: the conversation's id.
pub const CONVERSATION_ENV: &str = "ANTIGRAVITY_CONVERSATION_ID";

/// Whether this hook process was started by Antigravity. Axle's Claude Code and Gemini CLI
/// hooks stay silent there, so an Antigravity conversation is never registered as another
/// harness should Antigravity ever run their hook files.
pub fn inside_antigravity(env: &(dyn Fn(&str) -> Option<String> + Sync)) -> bool {
    env(CONVERSATION_ENV).is_some_and(|v| !v.trim().is_empty())
}

/// The conversation an Antigravity payload belongs to: `conversationId`, else the
/// environment's `ANTIGRAVITY_CONVERSATION_ID`.
pub fn conversation(raw: &str, env_value: Option<&str>) -> Option<String> {
    let from_payload = serde_json::from_str::<Value>(raw).ok().and_then(|v| {
        v.get("conversationId")
            .or_else(|| v.get("conversation_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    from_payload.or_else(|| {
        env_value
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

/// An Antigravity payload in Claude Code's shape: `session_id` (the conversation), `cwd`
/// (else the first workspace path) and `stop_hook_active` (`continuationActive`, or its
/// snake_case spelling). `env_conversation` fills `session_id` when the payload has none.
/// An unreadable payload stays as it is.
pub fn stdin(raw: &str, env_conversation: Option<&str>) -> String {
    let Ok(Value::Object(v)) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    let mut out = Map::new();
    if let Some(id) = conversation(raw, env_conversation) {
        out.insert("session_id".into(), json!(id));
    }
    let cwd = v
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .or_else(|| {
            v.get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|p| p.first())
                .and_then(Value::as_str)
        });
    if let Some(cwd) = cwd {
        out.insert("cwd".into(), json!(cwd));
    }
    let active = v
        .get("continuationActive")
        .or_else(|| v.get("continuation_active"));
    match active {
        Some(Value::Bool(b)) => {
            out.insert("stop_hook_active".into(), json!(b));
        }
        Some(Value::String(s)) => {
            out.insert(
                "stop_hook_active".into(),
                json!(s.eq_ignore_ascii_case("true")),
            );
        }
        _ => {}
    }
    Value::Object(out).to_string()
}

/// One injected system message, in the nested shape Antigravity reads.
pub fn inject(text: &str) -> String {
    json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]}).to_string()
}

/// The hook logic's Claude Code output in Antigravity's shape: `additionalContext` becomes
/// an injected system message, and Stop's `{"decision":"block"}` becomes
/// `{"decision":"continue"}` with the same reason. Anything else is dropped.
pub fn output(event: Event, stdout: Option<&str>) -> Option<String> {
    let v: Value = serde_json::from_str(stdout?).ok()?;
    if event == Event::Stop {
        let reason = v.get("reason").and_then(Value::as_str)?;
        return (v.get("decision").and_then(Value::as_str) == Some("block")
            && !reason.trim().is_empty())
        .then(|| json!({"decision": "continue", "reason": reason}).to_string());
    }
    let text = v
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)?;
    (!text.trim().is_empty()).then(|| inject(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_reads_as_claude_code() {
        let raw = r#"{"hookEventName":"PreInvocation","conversationId":"c-1","rootConversationId":"c-0","cwd":"/w","workspacePaths":["/w"],"modelName":"m","lastUserInput":"hi"}"#;
        let v: Value = serde_json::from_str(&stdin(raw, None)).unwrap();
        assert_eq!(v, json!({"session_id": "c-1", "cwd": "/w"}));
        // No `cwd`: the first workspace path; no `conversationId`: the environment's.
        let v: Value = serde_json::from_str(&stdin(
            r#"{"cwd":"","workspacePaths":["/a","/b"]}"#,
            Some("e"),
        ))
        .unwrap();
        assert_eq!(v, json!({"session_id": "e", "cwd": "/a"}));
        assert_eq!(stdin("not json", Some("e")), "not json");
    }

    #[test]
    fn continuation_is_the_loop_guard() {
        for (raw, want) in [
            (r#"{"continuationActive":true}"#, Some(true)),
            (r#"{"continuationActive":false}"#, Some(false)),
            (r#"{"continuation_active":true}"#, Some(true)),
            (r#"{"continuationActive":"true"}"#, Some(true)),
            (r#"{"fullyIdle":true}"#, None),
        ] {
            let v: Value = serde_json::from_str(&stdin(raw, None)).unwrap();
            assert_eq!(
                v.get("stop_hook_active").and_then(Value::as_bool),
                want,
                "{raw}"
            );
        }
    }

    #[test]
    fn context_is_a_nested_system_message() {
        let ctx = json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit",
            "additionalContext": "1 unread axl message"}});
        let out = output(Event::UserPromptSubmit, Some(&ctx.to_string())).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v,
            json!({"injectSteps": [{"systemMessage": {"systemMessage": "1 unread axl message"}}]})
        );
        // Never the flat shape Antigravity ignores.
        assert!(v.get("systemMessage").is_none());
        let empty = json!({"hookSpecificOutput": {"additionalContext": "  "}});
        assert_eq!(
            output(Event::UserPromptSubmit, Some(&empty.to_string())),
            None
        );
        assert_eq!(output(Event::UserPromptSubmit, Some("not json")), None);
        assert_eq!(output(Event::UserPromptSubmit, None), None);
    }

    #[test]
    fn stop_block_becomes_continue() {
        let block = json!({"decision": "block", "reason": "Urgent axl message"});
        let out = output(Event::Stop, Some(&block.to_string())).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({"decision": "continue", "reason": "Urgent axl message"})
        );
        let allow = json!({"decision": "approve", "reason": "x"});
        assert_eq!(output(Event::Stop, Some(&allow.to_string())), None);
        let ctx = json!({"hookSpecificOutput": {"additionalContext": "x"}});
        assert_eq!(output(Event::Stop, Some(&ctx.to_string())), None);
    }

    #[test]
    fn conversation_prefers_the_payload() {
        assert_eq!(
            conversation(r#"{"conversationId":"p"}"#, Some("e")).as_deref(),
            Some("p")
        );
        assert_eq!(conversation("{}", Some(" e ")).as_deref(), Some("e"));
        assert_eq!(conversation("{}", Some(" ")), None);
        assert!(inside_antigravity(
            &|k| (k == CONVERSATION_ENV).then(|| "c".into())
        ));
        assert!(!inside_antigravity(&|_| None));
    }
}
