//! Declared agent capability profiles (task sizing and fit) and the requirement rule both
//! backends' claim guards share. A profile is what the agent's owner declared, never what
//! Axle observed: nothing here is probed or inferred.

use std::collections::BTreeMap;

use crate::domain::{Actor, AgentId, SessionId, Task, TaskEvent, TaskId, TaskStatus, TokenId};

use super::tasks::{CapabilityId, TaskRequirements};

/// One declared capability state. `Unknown` (or no entry at all) is not a failure: only an
/// explicit `Incapable` fails a task requirement.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum CapabilityState {
    Capable,
    Incapable,
    Unknown,
}

impl CapabilityState {
    pub fn as_str(self) -> &'static str {
        match self {
            CapabilityState::Capable => "capable",
            CapabilityState::Incapable => "incapable",
            CapabilityState::Unknown => "unknown",
        }
    }
}

/// One profile entry: the declared state and an optional note by whoever declared it. The
/// note is private to the agent and the human: fit explanations never include it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CapabilityEntry {
    pub state: CapabilityState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// An agent's declared capabilities, keyed by capability identifier. Stored as one JSON
/// object (`agents.capabilities_json`, `{"rust": {"state": "capable", "note": "…"}}`); the
/// default is empty, which reads as unknown for every capability.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct CapabilityProfile(pub BTreeMap<CapabilityId, CapabilityEntry>);

impl CapabilityProfile {
    /// The declared state of `id`; `Unknown` when it has no entry.
    pub fn state(&self, id: &CapabilityId) -> CapabilityState {
        self.0
            .get(id)
            .map_or(CapabilityState::Unknown, |entry| entry.state)
    }

    /// Every declared state, without notes (what fit evaluation reads).
    pub fn states(&self) -> BTreeMap<CapabilityId, CapabilityState> {
        self.0
            .iter()
            .map(|(id, entry)| (id.clone(), entry.state))
            .collect()
    }

    /// Parses a stored profile. A malformed one (a legacy row, a hand edit) reads as empty:
    /// unknown everywhere, so it never fails a requirement it cannot state (spec "Failure
    /// modes"). Entries whose identifier is no longer valid are dropped for the same reason.
    pub fn from_stored(json: &str) -> Self {
        let Ok(raw) = serde_json::from_str::<BTreeMap<String, CapabilityEntry>>(json) else {
            return Self::default();
        };
        Self(
            raw.into_iter()
                .filter_map(|(id, entry)| CapabilityId::parse(&id).ok().map(|id| (id, entry)))
                .collect(),
        )
    }

    pub fn to_stored(&self) -> String {
        serde_json::to_string(self).expect("a profile serializes")
    }
}

/// The task requirements `profile` explicitly declares incapable, in requirement order. An
/// empty result means the hard requirement gate passes (unknown never fails it). The claim
/// guard of both backends uses this rule, as `requirements_clear!` in their SQL.
pub fn incapable_requirements(
    requirements: &TaskRequirements,
    profile: &CapabilityProfile,
) -> Vec<CapabilityId> {
    requirements
        .as_slice()
        .iter()
        .filter(|id| profile.state(id) == CapabilityState::Incapable)
        .cloned()
        .collect()
}

/// A guarded change of a task's explicit requirements (`Store::set_task_requirements`).
#[derive(Debug, Clone)]
pub struct RequirementsRequest {
    pub task: TaskId,
    pub requirements: TaskRequirements,
    /// The editing agent and session; `None` is the human, who may edit any open task. An
    /// agent must have created the task or hold it (`planning`, `claimed`, `blocked` or
    /// `review`): the rule of `Store::edit_task`.
    pub editor: Option<(AgentId, SessionId)>,
    pub token: Option<TokenId>,
    /// Appended with kind `requirements_changed`; its payload is set to the previous and new
    /// requirements, read under the lock.
    pub event: TaskEvent,
}

/// What `Store::set_task_requirements` did.
#[derive(Debug, Clone, PartialEq)]
pub enum RequirementsOutcome {
    Changed(Task),
    /// The requirements already were these; nothing was written.
    Unchanged(Task),
    /// The task is closed, or the editor neither created nor holds it.
    Refused,
    NotFound,
}

/// `Store::set_task_requirements`' guard, in Rust: the task is open and the editor is the
/// human, created it, or holds it. The update's `WHERE` clause states the same rule; this
/// copy decides an unchanged list, which writes nothing, the same way.
pub fn requirements_editable(task: &Task, editor: Option<(AgentId, SessionId)>) -> bool {
    if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
        return false;
    }
    let Some((agent, session)) = editor else {
        return true;
    };
    matches!(task.created_by, Actor::Agent(a, _) if a == agent)
        || (task.owner_session_id == Some(session)
            && matches!(
                task.status,
                TaskStatus::Planning
                    | TaskStatus::Claimed
                    | TaskStatus::Blocked
                    | TaskStatus::Review
            ))
}

/// The `requirements_changed` event payload.
pub fn requirements_payload(
    previous: &TaskRequirements,
    requirements: &TaskRequirements,
) -> serde_json::Value {
    serde_json::json!({
        "previous_requirements": previous,
        "requirements": requirements,
    })
}
