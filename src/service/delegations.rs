//! Delegations (docs/superpowers/specs/2026-11-29-delegations-design.md): what `axl hook`
//! reports about the subagents a session dispatches, turned into store writes. The hook
//! sends one `POST /v1/activity` per hook event; the handler counts it as a heartbeat and
//! passes it here.

use serde::Deserialize;

use crate::clock::Clock;
use crate::domain::TaskId;
use crate::service::identity::Resolved;
use crate::store::{
    Delegation, DelegationActivity, DelegationDispatch, DelegationLaunch, DelegationQuery,
    DelegationStatus, Store, StoreError, TaskHint,
};

/// Longest brief kept, in bytes (cut at a character boundary).
pub const BRIEF_MAX: usize = 64 * 1024;
/// Longest description kept, in characters.
pub const DESCRIPTION_MAX: usize = 500;
/// Longest short label kept (model, subagent type, isolation, tool, ids), in characters.
pub const LABEL_MAX: usize = 200;
/// Longest reported path kept, in characters.
pub const PATH_MAX: usize = 1000;
/// At most this many task ids are taken from one brief.
pub const HINTS_MAX: usize = 10;

/// The harness tools that dispatch a subagent: Claude Code's `Agent` (formerly `Task`) and
/// Codex's `spawn_agent` (multi_agent_v2; `axl hook` translates its input into the
/// dispatch shape).
pub const AGENT_TOOLS: [&str; 3] = ["Agent", "Task", "spawn_agent"];

/// The harness name of a Codex session (`X-Axl-Harness`). A Codex child's own tool event
/// reopens its finished delegation (`DelegationActivity::reopen`).
pub const CODEX_HARNESS: &str = "codex";

/// The tool a Claude Code subagent ends its run with, handing its report back. Its
/// PostToolUse (fired inside the subagent) finishes the delegation like SubagentStop: the
/// harness may send no SubagentStop after it, and a stop that came earlier (the agent waited
/// on background work, then resumed) must not leave the delegation open.
pub const HANDBACK_TOOL: &str = crate::store::HANDBACK_TOOL;

/// Which hook event a report is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    SubagentStart,
    SubagentStop,
    Stop,
    PreCompact,
    /// Anything a newer hook sends: a heartbeat only.
    #[serde(other)]
    Other,
}

/// The Agent tool's `tool_input`, as the hook forwards it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DispatchInput {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub subagent_type: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub isolation: Option<String>,
}

/// The Agent tool's `tool_response` fields Axle reads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LaunchInput {
    /// `completed` (a foreground subagent, finished) or `async_launched` (background).
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub output_file: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
}

/// One hook event, as `axl hook` reports it.
#[derive(Debug, Clone, Deserialize)]
pub struct HookActivity {
    pub event: HookEvent,
    /// SessionStart's `source` (`startup`, `resume`, `clear`, `compact`).
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// Set when the event fired inside a subagent (and on SubagentStart / SubagentStop).
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub dispatch: Option<DispatchInput>,
    #[serde(default)]
    pub launch: Option<LaunchInput>,
    /// Where a finished subagent's output lives (Codex's SubagentStop
    /// `agent_transcript_path`).
    #[serde(default)]
    pub output_path: Option<String>,
}

pub struct DelegationService;

impl DelegationService {
    /// Records what one hook event says about the session's delegations (the heartbeat
    /// itself is the caller's): a compaction or resume marks open ones `lost`, an Agent tool
    /// call records its dispatch and launch, and a subagent's own event bumps its delegation
    /// (SubagentStop and the PostToolUse of `SubagentHandback` close it, SubagentStart opens
    /// a closed one again, and so does a Codex child's own tool call, since Codex sends no
    /// SubagentStart for a follow-up; SubagentStart carries no brief, so the task link stays).
    pub async fn record(
        store: &dyn Store,
        clock: &dyn Clock,
        r: &Resolved,
        a: &HookActivity,
    ) -> Result<(), StoreError> {
        let now = clock.now();
        let session = r.session.id;
        if a.event == HookEvent::SessionStart && resumed(a.source.as_deref()) {
            store.mark_delegations_lost(session, now).await?;
        }
        if matches!(a.event, HookEvent::PreToolUse | HookEvent::PostToolUse)
            && let Some(tool) = label(a.tool_name.as_deref(), LABEL_MAX)
        {
            store.record_session_tool(session, &tool, now).await?;
        }
        let agent_tool = a
            .tool_name
            .as_deref()
            .is_some_and(|t| AGENT_TOOLS.contains(&t));
        let dispatching = agent_tool
            && match a.event {
                HookEvent::PreToolUse => a.dispatch.is_some(),
                HookEvent::PostToolUse => a.dispatch.is_some() || a.launch.is_some(),
                _ => false,
            };
        if dispatching {
            let input = a.dispatch.clone().unwrap_or_default();
            let brief = cut_bytes(input.prompt.as_deref().unwrap_or(""), BRIEF_MAX);
            let description = label(input.description.as_deref(), DESCRIPTION_MAX);
            let model = label(input.model.as_deref(), LABEL_MAX);
            let subagent_type = label(input.subagent_type.as_deref(), LABEL_MAX);
            let isolation = label(input.isolation.as_deref(), LABEL_MAX);
            let call_id = label(a.tool_use_id.as_deref(), LABEL_MAX);
            let hints = task_hints(brief);
            let launch = a
                .launch
                .as_ref()
                .filter(|_| a.event == HookEvent::PostToolUse);
            let launch_agent = launch.and_then(|l| label(l.agent_id.as_deref(), LABEL_MAX));
            let output = launch.and_then(|l| {
                label(l.output_file.as_deref(), PATH_MAX)
                    .or_else(|| label(l.worktree.as_deref(), PATH_MAX))
            });
            store
                .record_delegation(&DelegationDispatch {
                    session,
                    agent: r.agent.id,
                    project: r.project.as_ref().map(|p| p.id),
                    call_id: call_id.as_deref(),
                    description: description.as_deref().unwrap_or(""),
                    brief,
                    model: model.as_deref(),
                    subagent_type: subagent_type.as_deref(),
                    isolation: isolation.as_deref(),
                    task_hints: &hints,
                    launch: launch.map(|l| DelegationLaunch {
                        harness_agent_id: launch_agent.as_deref(),
                        output_path: output.as_deref(),
                        completed: l.status.as_deref() == Some("completed"),
                    }),
                    now,
                })
                .await?;
        }
        if let Some(agent_id) = label(a.agent_id.as_deref(), LABEL_MAX) {
            let tool = label(a.tool_name.as_deref(), LABEL_MAX);
            let agent_type = label(a.agent_type.as_deref(), LABEL_MAX);
            let output = label(a.output_path.as_deref(), PATH_MAX);
            let finish = a.event == HookEvent::SubagentStop
                || (a.event == HookEvent::PostToolUse && tool.as_deref() == Some(HANDBACK_TOOL));
            let tool_event = matches!(a.event, HookEvent::PreToolUse | HookEvent::PostToolUse);
            store
                .delegation_activity(&DelegationActivity {
                    session,
                    harness_agent_id: &agent_id,
                    agent_type: agent_type.as_deref(),
                    tool: tool.as_deref(),
                    start: a.event == HookEvent::SubagentStart,
                    reopen: r.agent.harness == CODEX_HARNESS && tool_event && !finish,
                    finish,
                    output_path: output.as_deref(),
                    now,
                })
                .await?;
        }
        Ok(())
    }
}

/// Whether a SessionStart `source` means the session's subagents may have died with its
/// context (a compaction or a resumed session): their open delegations become `lost`.
pub fn resumed(source: Option<&str>) -> bool {
    matches!(source, Some("compact" | "resume"))
}

/// At most this many delegations are listed per task in a resume block.
pub const RESUME_DELEGATIONS: usize = 5;

/// A held task's delegations for the resume block: the open ones first (`lost`, then
/// `quiet`, then `active`), then finished ones, newest first within each, cut to
/// `RESUME_DELEGATIONS`; and how many it has in all.
pub async fn for_resume(
    store: &dyn Store,
    clock: &dyn Clock,
    task: TaskId,
) -> Result<(Vec<Delegation>, usize), StoreError> {
    let mut all = store
        .list_delegations(
            &DelegationQuery {
                task: Some(task),
                ..DelegationQuery::default()
            },
            clock.now(),
        )
        .await?;
    let total = all.len();
    let rank = |s: DelegationStatus| match s {
        DelegationStatus::Lost => 0,
        DelegationStatus::Quiet => 1,
        DelegationStatus::Active => 2,
        DelegationStatus::Done => 3,
    };
    all.sort_by(|a, b| {
        rank(a.status)
            .cmp(&rank(b.status))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.id.cmp(&a.id))
    });
    all.truncate(RESUME_DELEGATIONS);
    Ok((all, total))
}

/// A trimmed, non-empty value cut to `max` characters, with control characters removed.
fn label(v: Option<&str>, max: usize) -> Option<String> {
    let v: String = v?
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect();
    (!v.is_empty()).then_some(v)
}

/// `s` cut to at most `max` bytes, at a character boundary.
pub fn cut_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The task ids a brief mentions, in order and without repeats (at most `HINTS_MAX`): full
/// UUIDs, and `axl-` short ids (eight hex digits, not part of a longer word).
pub fn task_hints(brief: &str) -> Vec<TaskHint> {
    let b = brief.as_bytes();
    let hex = |c: u8| c.is_ascii_hexdigit();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'-' || c == b'_';
    let mut out: Vec<TaskHint> = Vec::new();
    let mut i = 0;
    while i < b.len() && out.len() < HINTS_MAX {
        let boundary = i == 0 || !word(b[i - 1]);
        if boundary && b.len() - i >= 36 && hex(b[i]) {
            // Checked byte by byte (all ASCII) before slicing, so the slice is on boundaries.
            let shaped = b[i..i + 36].iter().enumerate().all(|(k, &c)| match k {
                8 | 13 | 18 | 23 => c == b'-',
                _ => hex(c),
            });
            let ends = b.get(i + 36).is_none_or(|&c| !word(c));
            if shaped
                && ends
                && let Ok(id) = brief[i..i + 36].parse::<TaskId>()
            {
                push(&mut out, TaskHint::Full(id));
                i += 36;
                continue;
            }
        }
        if boundary && b.len() - i >= 12 && b[i..i + 4].eq_ignore_ascii_case(b"axl-") {
            let digits = &b[i + 4..i + 12];
            let ends = b.get(i + 12).is_none_or(|&c| !word(c));
            if digits.iter().all(|&c| hex(c)) && ends {
                let short = brief[i + 4..i + 12].to_ascii_lowercase();
                push(&mut out, TaskHint::Short(short));
                i += 12;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn push(out: &mut Vec<TaskHint>, h: TaskHint) {
    if !out.contains(&h) {
        out.push(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_find_full_and_short_ids_in_order() {
        let id = "01a2253e-c343-7204-a9f6-2ff9c206a12f";
        let brief = format!(
            "Your task is {id} (axl-C206A12F). Also see axl-4460922e, not xaxl-11111111, \
             axl-1234567 or axl-123456789, and {id} again."
        );
        assert_eq!(
            task_hints(&brief),
            vec![
                TaskHint::Full(id.parse().unwrap()),
                TaskHint::Short("c206a12f".into()),
                TaskHint::Short("4460922e".into()),
            ]
        );
        assert!(task_hints("").is_empty());
        assert!(task_hints("x01a2253e-c343-7204-a9f6-2ff9c206a12f").is_empty());
        let many: String = (0..20).map(|n| format!("axl-{n:08x} ")).collect();
        assert_eq!(task_hints(&many).len(), HINTS_MAX);
    }

    #[test]
    fn briefs_are_cut_at_a_character_boundary() {
        let s = "é".repeat(10);
        assert_eq!(cut_bytes(&s, 5), "éé");
        assert_eq!(cut_bytes("abc", 5), "abc");
    }

    #[test]
    fn labels_are_trimmed_cleaned_and_cut() {
        assert_eq!(label(Some("  opus\n "), 10).as_deref(), Some("opus"));
        assert_eq!(label(Some("   "), 10), None);
        assert_eq!(label(Some("abcdef"), 3).as_deref(), Some("abc"));
    }
}
