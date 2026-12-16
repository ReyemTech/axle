//! A task's recorded workspace: the write, the stored row and its event.

use time::OffsetDateTime;

use crate::domain::{Actor, AgentId, SessionId, TaskId, TokenId};

/// A workspace report.
#[derive(Debug, Clone)]
pub struct WorkspaceWrite<'a> {
    /// The reporting session.
    pub session: SessionId,
    /// Who the `workspace` events name (its agent is resolved inside the transaction).
    pub actor: Actor,
    pub host: &'a str,
    pub path: &'a str,
    pub branch: Option<&'a str>,
    pub now: OffsetDateTime,
    pub token: Option<TokenId>,
    /// `None`: automatic capture onto every task `session` holds (`planning`, `claimed`,
    /// `blocked` or `review`). `Some((task, agent))`: an explicit `task_update`, allowed while
    /// the task is not `done` / `cancelled` for its creator `agent` or the session holding it.
    pub explicit: Option<(TaskId, AgentId)>,
}

/// The stored side of a workspace, as the rule reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredWorkspace {
    pub host: String,
    pub path: String,
    pub branch: Option<String>,
    pub explicit: bool,
    pub pin_session: Option<SessionId>,
}

/// What a workspace write stores on one task (`None`: nothing changes), given the stored row
/// and the task's owner session now. An explicit write always applies (pinned to the owner);
/// automatic capture never overwrites a value pinned to the current owner from a different
/// path, keeps the pin when the path matches, and is a no-op when nothing differs.
pub fn workspace_change(
    stored: Option<&StoredWorkspace>,
    w: &WorkspaceWrite<'_>,
    owner: Option<SessionId>,
) -> Option<StoredWorkspace> {
    let same = |s: &StoredWorkspace| {
        s.host == w.host && s.path == w.path && s.branch.as_deref() == w.branch
    };
    let next = |explicit: bool, pin_session: Option<SessionId>| StoredWorkspace {
        host: w.host.to_string(),
        path: w.path.to_string(),
        branch: w.branch.map(str::to_string),
        explicit,
        pin_session,
    };
    if w.explicit.is_some() {
        let want = next(true, owner);
        return (stored != Some(&want)).then_some(want);
    }
    match stored {
        None => Some(next(false, None)),
        Some(s) => {
            let pinned = s.explicit && s.pin_session.is_some() && s.pin_session == owner;
            if (pinned && s.path != w.path) || same(s) {
                return None;
            }
            Some(if pinned {
                next(true, s.pin_session)
            } else {
                next(false, None)
            })
        }
    }
}

/// The `workspace` event's payload: the new value, the one it replaced and how it was set.
pub fn workspace_payload(
    next: &StoredWorkspace,
    previous: Option<&StoredWorkspace>,
    explicit: bool,
) -> serde_json::Value {
    let value = |s: &StoredWorkspace| serde_json::json!({"host": s.host, "path": s.path, "branch": s.branch});
    serde_json::json!({
        "workspace": value(next),
        "previous": previous.map(value),
        "source": if explicit { "explicit" } else { "auto" },
    })
}

/// One `git push` the PostToolUse hook saw (`POST /v1/push`): the branch, the head its
/// remote-tracking ref holds after the push, and whether the workspace still had work the
/// push did not carry (commits ahead of that ref, or a dirty tree).
#[derive(Debug, Clone)]
pub struct PushWrite<'a> {
    /// The pushing session; only tasks it holds are recorded.
    pub session: SessionId,
    /// The pushed worktree's root.
    pub path: &'a str,
    pub branch: &'a str,
    pub head: &'a str,
    pub unpushed: bool,
    /// A watch's report (a resend, or a watched push no longer whole), not a push the
    /// session just ran: it never replaces a push recorded for another branch.
    pub watched: bool,
    /// When the hook read the worktree, in the hook's clock. A report observed before the
    /// push the same session recorded never replaces it, so a retry or a late report can
    /// never move the record backwards; one session's reports share a clock, so no
    /// transit time enters that order.
    pub observed: OffsetDateTime,
    /// The same moment in the server's clock (the hook's skew removed, capped at now), for
    /// comparing with a workspace move, which is in server time.
    pub observed_server: OffsetDateTime,
}

/// A task's last recorded push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPush {
    /// The session that pushed.
    pub session: SessionId,
    pub branch: String,
    pub head: String,
    pub unpushed: bool,
    pub at: OffsetDateTime,
}

/// Whether `task`'s PR `pr` holds all of the task's work, so any agent could pick up its
/// follow-ups: the task is `claimed` or `delivering`, the PR is open, the task's current
/// owner session last pushed the PR's head branch at the PR's head, and that push left
/// nothing unpushed. Anything unknown is `false`.
pub fn handoff_ready(
    task: &crate::domain::Task,
    push: Option<&TaskPush>,
    pr: &crate::domain::TaskPr,
) -> bool {
    use crate::domain::{PrState, TaskStatus};
    matches!(task.status, TaskStatus::Claimed | TaskStatus::Delivering)
        && pr.task_id == task.id
        && pr.state == PrState::Open
        && push.is_some_and(|p| {
            !p.unpushed
                && task.owner_session_id == Some(p.session)
                && pr.head_ref.as_deref() == Some(p.branch.as_str())
                && pr.head_sha.as_deref() == Some(p.head.as_str())
        })
}
