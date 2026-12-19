//! Session handoffs (docs/superpowers/specs/2026-12-01-session-handoff-design.md): the
//! handoff rows and their guarded state machine, the per-session runtime (where a session
//! runs and how full its context is), and the re-keying of a session's work to the fresh
//! session that continues it. The types both backends share and the transition rule.

use time::OffsetDateTime;

use crate::domain::{
    AgentId, HandoffBy, HandoffId, HandoffOrigin, HandoffState, HandoffTrigger, PaneDriver,
    ProjectId, ResetMode, SessionId, TaskId,
};

/// The task statuses a session holds a task in: what re-keying moves.
pub const HELD_STATUSES: [&str; 4] = ["planning", "claimed", "blocked", "review"];

/// Whether a handoff may move from `from` to `to` through `transition_handoff`. The flow
/// (spec "Flow"): `requested → composing → saved → resetting | awaiting_clear`, a compose
/// that was not saved goes back to `requested` (once; the service counts), a failed driver
/// reset falls back to `awaiting_clear`, and every live state may be cancelled. `consumed`
/// is reached only through `consume_handoff`; the terminal states never move.
pub fn handoff_edge_ok(from: HandoffState, to: HandoffState) -> bool {
    use HandoffState::*;
    matches!(
        (from, to),
        (Requested, Composing | Saved | Cancelled | Expired)
            | (Composing, Requested | Saved | Cancelled | Expired)
            | (Saved, Resetting | AwaitingClear | Cancelled)
            | (Resetting, AwaitingClear | Cancelled)
            | (AwaitingClear, Cancelled)
    )
}

/// The states `consume_handoff` takes a handoff from.
pub const CONSUMABLE: [HandoffState; 3] = [
    HandoffState::Saved,
    HandoffState::Resetting,
    HandoffState::AwaitingClear,
];

/// One session handoff, as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Handoff {
    pub id: HandoffId,
    pub project_id: ProjectId,
    pub agent_id: AgentId,
    /// The session that was asked to hand off.
    pub session_id: SessionId,
    /// The session that received it at SessionStart (the same one when it survived the
    /// clear).
    pub to_session_id: Option<SessionId>,
    pub trigger: HandoffTrigger,
    pub requested_by: HandoffBy,
    /// Set when the agent started it itself (trigger and requested_by are then `human`).
    pub origin: Option<HandoffOrigin>,
    /// The finished task (`task_done`).
    pub task_id: Option<TaskId>,
    pub state: HandoffState,
    /// The context reading when it was requested.
    pub context_percent: Option<f64>,
    /// Agent-written markdown: frame it whenever anyone sees it.
    pub body: Option<String>,
    pub reset_mode: Option<ResetMode>,
    pub driver: Option<PaneDriver>,
    /// How many times the agent was asked to write it.
    pub compose_count: u32,
    /// Why it was cancelled, expired or fell back to the human.
    pub detail: Option<String>,
    pub created_at: OffsetDateTime,
    pub composed_at: Option<OffsetDateTime>,
    pub saved_at: Option<OffsetDateTime>,
    pub reset_at: Option<OffsetDateTime>,
    pub consumed_at: Option<OffsetDateTime>,
    pub updated_at: OffsetDateTime,
}

/// A handoff to request (state `requested`).
#[derive(Debug, Clone)]
pub struct NewHandoff {
    pub session: SessionId,
    /// The session's agent and project (resolved through `merged_into` inside the write).
    pub agent: AgentId,
    pub project: ProjectId,
    pub trigger: HandoffTrigger,
    pub by: HandoffBy,
    /// The agent started it itself.
    pub origin: Option<HandoffOrigin>,
    pub task: Option<TaskId>,
    pub context_percent: Option<f64>,
    /// Why it was asked, when that is worth showing (a handoff asked again).
    pub detail: Option<String>,
    pub now: OffsetDateTime,
}

/// A guarded move to `to`. `None` fields leave the column as it is. Entering `composing`
/// stamps `composed_at`, `saved` stamps `saved_at`, `resetting` stamps `reset_at` and
/// `awaiting_clear` stamps it when it has none.
#[derive(Debug, Clone)]
pub struct HandoffChange<'a> {
    pub to: HandoffState,
    pub body: Option<&'a str>,
    pub reset_mode: Option<ResetMode>,
    pub driver: Option<PaneDriver>,
    pub detail: Option<&'a str>,
    /// Count one more compose request.
    pub bump_compose: bool,
    pub now: OffsetDateTime,
}

impl<'a> HandoffChange<'a> {
    /// A move to `to` that sets nothing else.
    pub fn to(to: HandoffState, now: OffsetDateTime) -> Self {
        Self {
            to,
            body: None,
            reset_mode: None,
            driver: None,
            detail: None,
            bump_compose: false,
            now,
        }
    }
}

/// Which handoffs to list: those matching every filter given, newest first.
#[derive(Debug, Clone, Default)]
pub struct HandoffQuery {
    pub agent: Option<AgentId>,
    pub session: Option<SessionId>,
    pub project: Option<ProjectId>,
    /// Empty: any state.
    pub states: Vec<HandoffState>,
    /// 0 reads as 50.
    pub limit: u32,
}

impl HandoffQuery {
    pub fn limit(&self) -> i64 {
        match self.limit {
            0 => 50,
            n => i64::from(n.min(500)),
        }
    }
}

/// A context reading: how full the session's context window is.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextReading {
    pub percent: f64,
    pub tokens: Option<i64>,
    pub window: Option<i64>,
    /// `claude_statusline`, `claude_transcript`, `codex_app_server` or `codex_rollout`.
    pub source: String,
    /// When the reading was taken: an older one than the stored reading is ignored.
    pub at: OffsetDateTime,
}

/// What a session's hooks or bridge report about it. `None` fields leave the stored value;
/// `Some(None)` clears it.
#[derive(Debug, Clone)]
pub struct RuntimeReport<'a> {
    pub session: SessionId,
    /// The harness's own session id, hashed (`bridge::natives::hash_native`).
    pub harness_session: Option<&'a str>,
    pub harness_pid: Option<u32>,
    pub driver: Option<Option<PaneDriver>>,
    pub driver_usable: Option<bool>,
    pub pane_id: Option<Option<&'a str>>,
    pub context: Option<ContextReading>,
    /// The context was read below the handoff threshold at this time; the latest is kept.
    pub context_low_at: Option<OffsetDateTime>,
    pub now: OffsetDateTime,
}

impl<'a> RuntimeReport<'a> {
    /// A report that changes nothing (stamps `updated_at` only).
    pub fn empty(session: SessionId, now: OffsetDateTime) -> Self {
        Self {
            session,
            harness_session: None,
            harness_pid: None,
            driver: None,
            driver_usable: None,
            pane_id: None,
            context: None,
            context_low_at: None,
            now,
        }
    }
}

/// One session's runtime row.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRuntime {
    pub session_id: SessionId,
    pub harness_session: Option<String>,
    pub harness_pid: Option<u32>,
    pub driver: Option<PaneDriver>,
    pub driver_usable: bool,
    pub pane_id: Option<String>,
    pub context: Option<ContextReading>,
    /// When the context was last read below the handoff threshold.
    pub context_low_at: Option<OffsetDateTime>,
    pub updated_at: OffsetDateTime,
}

/// The handoff a session that just showed itself continues (spec "Inject, re-key,
/// continue"): the newest of `agent`'s handoffs in `resetting` or `awaiting_clear`, saved
/// at or after `since`, from another session than `to`, whose session ran under the same
/// harness pid (or, with no pid given, in the same pane) on `host`. No pid and no pane: no
/// match.
#[derive(Debug, Clone)]
pub struct RekeyMatch<'a> {
    pub to: SessionId,
    pub agent: AgentId,
    pub host: &'a str,
    pub harness_pid: Option<u32>,
    pub pane_id: Option<&'a str>,
    pub since: OffsetDateTime,
}

/// What `rekey_session` moved from the old session to the new one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RekeyOutcome {
    /// The held tasks, each with a `handed_off` event (also when the session is the same).
    pub tasks: Vec<TaskId>,
    /// Open delegations moved.
    pub delegations: u64,
    /// Pending wakes moved, task wakes and the taskless inbox wake alike (a clash on the same
    /// task, or two taskless ones, keeps the new session's row and drops the old one).
    pub wakes: u64,
    /// Unacked session-addressed mail moved.
    pub mail: u64,
    /// The wake reservation moved to the new session.
    pub reservation: bool,
}

/// The note of a `handed_off` event.
pub fn handed_off_note(same_session: bool) -> String {
    if same_session {
        "Handed off: the session continued from its handoff after a clear".to_string()
    } else {
        "Handed off: continued in a fresh session".to_string()
    }
}

/// The payload of a `handed_off` event.
pub fn handed_off_payload(
    from: SessionId,
    to: SessionId,
    handoff: HandoffId,
    trigger: HandoffTrigger,
) -> serde_json::Value {
    serde_json::json!({
        "from_session": from,
        "to_session": to,
        "handoff": handoff,
        "trigger": trigger.as_str(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use HandoffState::*;

    const ALL: [HandoffState; 8] = [
        Requested,
        Composing,
        Saved,
        Resetting,
        AwaitingClear,
        Consumed,
        Cancelled,
        Expired,
    ];

    #[test]
    fn terminal_states_never_move_and_consumed_is_never_a_target() {
        for to in ALL {
            for from in [Consumed, Cancelled, Expired] {
                assert!(!handoff_edge_ok(from, to), "{from} -> {to}");
            }
            for from in ALL {
                assert!(!handoff_edge_ok(from, Consumed), "{from} -> consumed");
            }
        }
        for from in HandoffState::LIVE {
            assert!(handoff_edge_ok(from, Cancelled), "{from} -> cancelled");
        }
    }
}
