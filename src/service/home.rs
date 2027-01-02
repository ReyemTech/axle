//! Home's reads, shared by the classic page (`src/ui/home.rs`) and the operator routes
//! `GET /v1/operator/agents` and `GET /v1/operator/recent` (the React Home): who was seen
//! lately with what its latest session is doing, which task each agent holds, and what
//! finished just now.

use std::collections::HashMap;

use time::{Duration, OffsetDateTime};

use crate::domain::{
    Agent, AgentId, PrState, ProjectId, Session, SessionId, Task, TaskPr, TaskStatus, WakeAttempt,
};
use crate::store::{DoneFilter, SessionRuntime, Store, StoreResult, TaskFilter, TaskOrder};

/// Agents seen within this window are listed (live ones first, the rest as stale).
pub const AGENT_WINDOW: Duration = Duration::hours(24);
/// Recent lists tasks finished within this window ...
pub const RECENT_WINDOW: Duration = Duration::hours(2);
/// ... at most this many.
pub const RECENT_LIMIT: u32 = 8;
/// The states in which a task counts as an agent's current task.
pub const HELD: [TaskStatus; 4] = [
    TaskStatus::Planning,
    TaskStatus::Claimed,
    TaskStatus::Blocked,
    TaskStatus::Review,
];

/// The sessions heard from recently enough to count: live ones (`presence_stale`) and those
/// within [`AGENT_WINDOW`]. Each agent's latest session is the one with the newest
/// heartbeat, so the older ones are never needed.
pub async fn sessions(
    store: &dyn Store,
    now: OffsetDateTime,
    presence_stale: Duration,
) -> StoreResult<Vec<(Agent, Session)>> {
    store
        .list_live_sessions((now - presence_stale).min(now - AGENT_WINDOW))
        .await
}

/// One agent seen within [`AGENT_WINDOW`], through its latest session.
pub struct AgentSeen<'a> {
    pub agent: &'a Agent,
    pub session: &'a Session,
    /// Heard from within `presence_stale`.
    pub live: bool,
    /// The last tool its hooks reported.
    pub tool: Option<String>,
    /// The session's latest wake that was sent.
    pub wake: Option<WakeAttempt>,
    pub runtime: Option<SessionRuntime>,
    /// Each skill it was served: "review 1a2b3c4d5e6f from acme/skills@b1c2d3e".
    pub skills: Vec<String>,
}

/// The agents in `scope` (every project when `None`) seen within [`AGENT_WINDOW`], one each
/// (its latest session), most recently seen first.
pub async fn agents_seen<'a>(
    store: &dyn Store,
    sessions: &'a [(Agent, Session)],
    scope: Option<ProjectId>,
    now: OffsetDateTime,
    presence_stale: Duration,
) -> StoreResult<Vec<AgentSeen<'a>>> {
    let mut latest: HashMap<AgentId, (&Agent, &Session)> = HashMap::new();
    for (agent, session) in sessions {
        if scope.is_some_and(|p| agent.project_id != Some(p)) {
            continue;
        }
        let entry = latest.entry(agent.id).or_insert((agent, session));
        if session.last_heartbeat_at > entry.1.last_heartbeat_at {
            *entry = (agent, session);
        }
    }
    let mut seen: Vec<_> = latest
        .into_values()
        .filter(|(_, s)| s.last_heartbeat_at >= now - AGENT_WINDOW)
        .collect();
    seen.sort_by(|a, b| {
        b.1.last_heartbeat_at
            .cmp(&a.1.last_heartbeat_at)
            .then_with(|| a.0.harness.cmp(&b.0.harness))
            .then_with(|| a.0.host.cmp(&b.0.host))
    });
    if seen.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<SessionId> = seen.iter().map(|(_, s)| s.id).collect();
    let mut tools: HashMap<SessionId, String> = store
        .session_tools(&ids)
        .await?
        .into_iter()
        .map(|t| (t.session, t.tool))
        .collect();
    let mut wakes: HashMap<SessionId, WakeAttempt> = store
        .last_wakes_sent(&ids)
        .await?
        .into_iter()
        .filter_map(|w| Some((w.session_id?, w)))
        .collect();
    let mut runtime: HashMap<SessionId, SessionRuntime> = store
        .session_runtime(&ids)
        .await?
        .into_iter()
        .map(|r| (r.session_id, r))
        .collect();
    let mut served: HashMap<SessionId, Vec<String>> = HashMap::new();
    for x in store.session_skills(&ids).await? {
        let commit = &x.commit[..x.commit.len().min(7)];
        served.entry(x.session).or_default().push(format!(
            "{} {} from {}@{commit}",
            x.name, x.digest, x.source
        ));
    }
    let live_since = now - presence_stale;
    Ok(seen
        .into_iter()
        .map(|(agent, session)| AgentSeen {
            agent,
            session,
            live: session.last_heartbeat_at >= live_since,
            tool: tools.remove(&session.id),
            wake: wakes.remove(&session.id),
            runtime: runtime.remove(&session.id),
            skills: served.remove(&session.id).unwrap_or_default(),
        })
        .collect())
}

/// Each agent's current task: of `tasks`, the most recently updated one it owns in a
/// [`HELD`] state.
pub fn held_by<'a>(tasks: impl IntoIterator<Item = &'a Task>) -> HashMap<AgentId, &'a Task> {
    let mut held: HashMap<AgentId, &Task> = HashMap::new();
    for t in tasks {
        let Some(owner) = t.owner_agent_id else {
            continue;
        };
        if !HELD.contains(&t.status) {
            continue;
        }
        match held.get(&owner) {
            Some(h) if h.updated_at > t.updated_at => {}
            _ => {
                held.insert(owner, t);
            }
        }
    }
    held
}

/// Every task in a [`HELD`] state, for [`held_by`].
pub async fn held_tasks(store: &dyn Store) -> StoreResult<Vec<Task>> {
    let mut tasks = Vec::new();
    for status in HELD {
        tasks.extend(
            store
                .list_tasks(&TaskFilter {
                    status: Some(status),
                    ..TaskFilter::default()
                })
                .await?,
        );
    }
    Ok(tasks)
}

/// Tasks in `project` (every project when `None`) done within [`RECENT_WINDOW`], newest
/// first, at most [`RECENT_LIMIT`].
pub async fn recently_finished(
    store: &dyn Store,
    project: Option<ProjectId>,
    now: OffsetDateTime,
) -> StoreResult<Vec<Task>> {
    let mut done = store
        .list_tasks(&TaskFilter {
            project,
            status: Some(TaskStatus::Done),
            order: TaskOrder::DoneNewest,
            limit: Some(RECENT_LIMIT),
            done: DoneFilter::Any,
            ..TaskFilter::default()
        })
        .await?;
    done.retain(|t| t.done_at.is_some_and(|d| d >= now - RECENT_WINDOW));
    Ok(done)
}

/// A PR in words: "PR #312 merged", "PR #9 closed", "PR #4" (open).
pub fn pr_words(pr: &TaskPr) -> String {
    let state = match pr.state {
        PrState::Merged => " merged",
        PrState::Closed => " closed",
        _ => "",
    };
    match pr.number {
        Some(n) => format!("PR #{n}{state}"),
        None => format!("PR{state}"),
    }
}
