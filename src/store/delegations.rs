//! Delegations: the subagents a session dispatched through its harness, as `axl hook` sees
//! them (docs/superpowers/specs/2026-11-29-delegations-design.md). The write and read types
//! both backends share, and the read-time status rule.

use std::fmt;
use std::str::FromStr;

use serde::Serialize;
use time::{Duration, OffsetDateTime};

use crate::domain::{AgentId, DelegationId, ProjectId, SessionId, TaskId};

/// A delegation with no activity for this long reads as `quiet`. Fixed for now; the stall
/// check (`work.stall_minutes`) is a later step.
pub const QUIET_AFTER: Duration = Duration::minutes(5);

/// Where a delegation stands. `Active`, `Done` and `Lost` are stored; `Quiet` is an
/// `Active` row read after `QUIET_AFTER` without activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationStatus {
    Active,
    Quiet,
    Done,
    /// Still open when its session compacted or resumed, with no subagent activity since.
    Lost,
}

impl DelegationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Quiet => "quiet",
            Self::Done => "done",
            Self::Lost => "lost",
        }
    }
}

impl FromStr for DelegationStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "quiet" => Ok(Self::Quiet),
            "done" => Ok(Self::Done),
            "lost" => Ok(Self::Lost),
            other => Err(format!("unknown DelegationStatus {other:?}")),
        }
    }
}

impl fmt::Display for DelegationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The tool a Claude Code subagent ends its run with, handing its report back. A delegation
/// whose last recorded tool is this one is `done`, finished when it was recorded, even when
/// its SubagentStop (or the handback's PostToolUse) never reached Axle.
pub const HANDBACK_TOOL: &str = "SubagentHandback";

/// Whether `last_tool` says the subagent handed its report back.
pub fn handed_back(last_tool: Option<&str>) -> bool {
    last_tool == Some(HANDBACK_TOOL)
}

/// The status a delegation reads as at `now`: one whose last tool is the handback is
/// `done`; a stored `active` one is `quiet` once its last activity is `QUIET_AFTER` or more
/// ago.
pub fn delegation_status(
    stored: DelegationStatus,
    last_tool: Option<&str>,
    last_activity_at: OffsetDateTime,
    now: OffsetDateTime,
) -> DelegationStatus {
    match stored {
        DelegationStatus::Active | DelegationStatus::Lost if handed_back(last_tool) => {
            DelegationStatus::Done
        }
        DelegationStatus::Active if now - last_activity_at >= QUIET_AFTER => {
            DelegationStatus::Quiet
        }
        s => s,
    }
}

/// When a delegation read as `status` finished: the stored time, else (a row the handback
/// closed at read time) its last activity, the handback itself.
pub fn delegation_finished_at(
    status: DelegationStatus,
    stored: Option<OffsetDateTime>,
    last_activity_at: OffsetDateTime,
) -> Option<OffsetDateTime> {
    match (stored, status) {
        (Some(at), _) => Some(at),
        (None, DelegationStatus::Done) => Some(last_activity_at),
        (None, _) => None,
    }
}

/// One recorded delegation, as read (`status` already computed for the read's `now`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delegation {
    pub id: DelegationId,
    pub session_id: SessionId,
    pub agent_id: AgentId,
    pub project_id: Option<ProjectId>,
    pub task_id: Option<TaskId>,
    /// The harness's tool-use id of the dispatch.
    pub call_id: Option<String>,
    /// The subagent's id in the harness (`agent_id` on its hook events).
    pub harness_agent_id: Option<String>,
    pub description: String,
    /// The full brief (prompt), peer text: frame it whenever an agent sees it.
    pub brief: String,
    pub model: Option<String>,
    pub subagent_type: Option<String>,
    pub isolation: Option<String>,
    /// The worktree or background output file the harness reported.
    pub output_path: Option<String>,
    pub status: DelegationStatus,
    pub created_at: OffsetDateTime,
    pub last_activity_at: OffsetDateTime,
    pub last_tool: Option<String>,
    pub finished_at: Option<OffsetDateTime>,
}

/// A task id a brief mentions: the full UUID or the `axl-xxxxxxxx` short id (its last eight
/// hex digits, lower case).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskHint {
    Full(TaskId),
    Short(String),
}

/// What the launch of a dispatch reported (Claude Code's PostToolUse on the Agent tool).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationLaunch<'a> {
    /// `tool_response.agentId`.
    pub harness_agent_id: Option<&'a str>,
    /// `tool_response.outputFile` (background) or a reported worktree.
    pub output_path: Option<&'a str>,
    /// `tool_response.status == "completed"`: a foreground subagent that already finished.
    pub completed: bool,
}

/// A dispatch: PreToolUse records it, PostToolUse records it again with `launch` (and creates
/// it when the PreToolUse report was lost). With a `call_id`, the row is the session's one
/// with that call id; without one, PostToolUse completes the session's newest active
/// dispatch with no subagent id and the same description.
#[derive(Debug, Clone)]
pub struct DelegationDispatch<'a> {
    pub session: SessionId,
    /// The session's agent (resolved through `merged_into` inside the write).
    pub agent: AgentId,
    pub project: Option<ProjectId>,
    pub call_id: Option<&'a str>,
    pub description: &'a str,
    pub brief: &'a str,
    pub model: Option<&'a str>,
    pub subagent_type: Option<&'a str>,
    pub isolation: Option<&'a str>,
    /// Task ids the brief mentions, in order. The first one the agent owns (not `done` or
    /// `cancelled`) is linked; with none, the session's only `claimed` or `planning` task.
    pub task_hints: &'a [TaskHint],
    pub launch: Option<DelegationLaunch<'a>>,
    pub now: OffsetDateTime,
}

/// A subagent's own hook event (`agent_id` set): bumps its delegation's activity and last
/// tool (`start` clears a handback's: the resumed run has not handed back yet), revives a
/// `lost` one, and with `finish` (SubagentStop, or the PostToolUse of its
/// `SubagentHandback`) marks it `done`. A `done` delegation stays done under later activity
/// (a tool report that lands after the stop); only `start` (SubagentStart: the agent was
/// resumed with new work) opens it again. A subagent id no delegation of the session has yet
/// is attached to the session's oldest active dispatch with no subagent id and the same type
/// (SubagentStart usually arrives before the launch report).
#[derive(Debug, Clone)]
pub struct DelegationActivity<'a> {
    pub session: SessionId,
    pub harness_agent_id: &'a str,
    /// The subagent's type (`agent_type`), matched against the dispatch's `subagent_type`
    /// (`general-purpose` when the dispatch named none).
    pub agent_type: Option<&'a str>,
    pub tool: Option<&'a str>,
    /// SubagentStart: a `done` delegation of this subagent is open again.
    pub start: bool,
    pub finish: bool,
    pub now: OffsetDateTime,
}

/// The harness's default subagent type, for a dispatch that named none.
pub const DEFAULT_SUBAGENT_TYPE: &str = "general-purpose";

/// Which delegations to list: those matching every filter given (none given: none).
#[derive(Debug, Clone, Copy, Default)]
pub struct DelegationQuery {
    pub task: Option<TaskId>,
    pub session: Option<SessionId>,
    pub agent: Option<AgentId>,
    /// Only the newest this many (still returned oldest first).
    pub newest: Option<u32>,
}

/// The last tool a session's hooks reported, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTool {
    pub session: SessionId,
    pub tool: String,
    pub at: OffsetDateTime,
}

/// What a stall is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StallKind {
    Task,
    Delegation,
}

impl StallKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Delegation => "delegation",
        }
    }
}

impl FromStr for StallKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "task" => Ok(Self::Task),
            "delegation" => Ok(Self::Delegation),
            other => Err(format!("unknown StallKind {other:?}")),
        }
    }
}

/// A stall the human dismissed: hidden until its target has activity after `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallDismissal {
    pub kind: StallKind,
    pub target: uuid::Uuid,
    pub at: OffsetDateTime,
}
