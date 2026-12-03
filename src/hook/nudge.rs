//! The monitor-harness Stop nudge (harness adapters design, step 6): Gemini, Cursor, Grok
//! and Antigravity are woken only by an `axl watch` the agent itself starts in the
//! background, so when a turn ends with no watcher holding the session's receiver lease, the
//! Stop hook asks the agent, once, to start one.
//!
//! It is a pure decision: the caller knows whether a receiver is live
//! (`POST /v1/receiver` state, as the server reports it) and passes the exact command, with
//! the session baked in ([`watch_command`]), because a background task may not inherit the
//! session's environment. The output is the neutral Stop shape
//! `{"decision":"block","reason":…}`; each harness's `src/hook/format/<harness>.rs` maps it
//! to that harness's own field.
//!
//! It fails open and never loops: a payload with `stop_hook_active` (the harness is already
//! continuing because of a Stop hook) never nudges, so one stop gets at most one nudge.

use serde_json::{Value, json};

use crate::domain::SessionId;

/// What a nudge prints: the hook's usual output.
pub type HookOutput = super::Output;

/// What leads the nudge's reason.
pub const NUDGE_LEAD: &str =
    "Axle cannot wake this session when it is idle: no `axl watch` is running for it.";

/// How a watcher started from a nudge or a hook runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchMode {
    /// Print the first wake and exit 0 (a one-shot background task).
    Once,
    /// Print every wake as it comes and keep running (a persistent monitor).
    Stream,
}

/// The exact `axl watch` command for `session` in `mode`.
pub fn watch_command(session: SessionId, mode: WatchMode) -> String {
    match mode {
        WatchMode::Once => format!("axl watch --once --session {session}"),
        WatchMode::Stream => format!("axl watch --session {session}"),
    }
}

/// The Stop hook's nudge, or `None`: nothing when a receiver is live, and never when the
/// payload says the harness is already continuing because of a Stop hook
/// (`stop_hook_active`). `command` is what the agent should run in the background
/// ([`watch_command`]).
pub fn monitor_nudge(payload: &Value, receiver_live: bool, command: &str) -> Option<HookOutput> {
    if receiver_live || stop_hook_active(payload) {
        return None;
    }
    let reason = format!(
        "{NUDGE_LEAD} Start it now as a background task, then end your turn: `{command}`. \
         It prints when something is waiting for this session; read it with fetch_inbox. \
         Starting a second watcher does nothing: only one serves a session."
    );
    Some(HookOutput {
        stdout: Some(json!({ "decision": "block", "reason": reason }).to_string()),
        stderr: None,
    })
}

/// Whether the harness is already continuing because of a Stop hook. Harnesses send a
/// boolean; a string `"true"` is taken at its word too.
fn stop_hook_active(payload: &Value) -> bool {
    match payload.get("stop_hook_active") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(out: &HookOutput) -> String {
        let v: Value = serde_json::from_str(out.stdout.as_deref().unwrap()).unwrap();
        assert_eq!(v["decision"], "block");
        v["reason"].as_str().unwrap().to_string()
    }

    #[test]
    fn nudge_once_when_no_receiver() {
        let session = SessionId::new();
        let command = watch_command(session, WatchMode::Once);
        let stop = json!({"hook_event_name": "Stop", "stop_hook_active": false});
        let out = monitor_nudge(&stop, false, &command).expect("no receiver: nudge");
        let text = reason(&out);
        assert!(
            text.contains(&format!("axl watch --once --session {session}")),
            "{text}"
        );
        assert!(out.stderr.is_none());
        // The stop the nudge caused comes back with `stop_hook_active`: no second nudge.
        let again = json!({"hook_event_name": "Stop", "stop_hook_active": true});
        assert_eq!(monitor_nudge(&again, false, &command), None);
        // Once the agent started the watcher, nothing.
        assert_eq!(monitor_nudge(&stop, true, &command), None);
        // A payload without the field (a harness that never sends it) still nudges.
        assert!(monitor_nudge(&json!({}), false, &command).is_some());
    }

    #[test]
    fn nudge_never_on_stop_hook_active() {
        let command = watch_command(SessionId::new(), WatchMode::Stream);
        for active in [json!(true), json!("true"), json!("TRUE")] {
            let payload = json!({"stop_hook_active": active});
            assert_eq!(monitor_nudge(&payload, false, &command), None, "{payload}");
            assert_eq!(monitor_nudge(&payload, true, &command), None, "{payload}");
        }
    }

    #[test]
    fn watch_command_bakes_in_the_session() {
        let session = SessionId::new();
        assert_eq!(
            watch_command(session, WatchMode::Stream),
            format!("axl watch --session {session}")
        );
    }
}
