//! Why nobody was woken for a routable task: the `not_routed` history event, and who a
//! queued task is never routed to (its creator's exclusion).
//!
//! A task that is open and claimable but woke and reserved nobody used to wait in silence
//! (production: iac task axl-fdf480ae, unblocked with two idle iac sessions registered under a
//! `local/…` project). Now the router and the new-task fan-out count why each session in the
//! task's projects was passed over and record it once per routing episode, deduped like
//! `queued`. The payload is bounded: counts, the scope's project keys and at most
//! [`MAX_HINTS`] hints, never peer text.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::json;
use time::OffsetDateTime;

use crate::domain::{
    Actor, Agent, AgentId, ProjectId, Session, SessionId, Task, TaskEvent, TaskEventKind,
    TaskStatus, TurnState, WakeChannel, WakeTrigger,
};
use crate::store::{Store, StoreResult, eligible};

use super::{EVENT_PAGE, WakeService, ignored_for_routing, session_busy, survivor};

/// The most `local/…` hints one `not_routed` event names.
pub const MAX_HINTS: usize = 3;
/// The most project keys of the task's scope one `not_routed` event lists.
const MAX_SCOPE_KEYS: usize = 4;

/// Who a routed task is never offered to. The creator's agent only when it asked across
/// projects (a work request, `request_depth > 0`, or its home project is not the task's);
/// otherwise just the session that created it and the session that last released it, so a
/// task an agent made for its own project can go to that agent's other sessions. Both session
/// exclusions end once the task is unblocked or the human starts it from the backlog: a
/// blocked step its creator queued is that session's own next step, and a started backlog task
/// is the human's ask. A release after the latest of those excludes the releaser again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exclusion {
    pub agent: Option<AgentId>,
    pub sessions: Vec<SessionId>,
    /// Same-project creating session, kept separate so a held NewTask retry can rank it last.
    pub creator_session: Option<SessionId>,
    /// Session excluded because it released the task after its latest unblock.
    pub released_session: Option<SessionId>,
}

/// Why each session in a task's projects was passed over, plus the live sessions elsewhere.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Passed {
    pub stale: u32,
    pub creator_session: u32,
    pub creator_agent: u32,
    pub no_wake_channel: u32,
    pub filtered: u32,
    pub subscription_held: u32,
    pub busy: u32,
    pub turn_unknown: u32,
    pub capped: u32,
    pub gave_up: u32,
    /// Live sessions whose agent's home project is not in the task's scope.
    pub other_project: u32,
    /// `(host, project key) -> live sessions` registered under a `local/…` project on a host
    /// the task's projects have agents on.
    pub hints: BTreeMap<(String, String), u32>,
}

impl Passed {
    /// Live sessions in the task's projects (every reason but `stale`).
    fn live_in_scope(&self) -> u32 {
        self.creator_session
            + self.creator_agent
            + self.no_wake_channel
            + self.filtered
            + self.subscription_held
            + self.busy
            + self.turn_unknown
            + self.capped
            + self.gave_up
    }

    fn reasons(&self) -> Vec<(&'static str, u32)> {
        [
            ("creator_session", self.creator_session),
            ("creator_agent", self.creator_agent),
            ("no_wake_channel", self.no_wake_channel),
            ("filtered", self.filtered),
            ("subscription_held", self.subscription_held),
            ("busy", self.busy),
            ("turn_unknown", self.turn_unknown),
            ("capped", self.capped),
            ("gave_up", self.gave_up),
            ("stale", self.stale),
            ("other_project", self.other_project),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .collect()
    }
}

/// Words for one reason count, e.g. "2 have no wake channel".
fn words(reason: &str, n: u32) -> String {
    let (one, many) = match reason {
        "creator_session" => (
            "created or released the task",
            "created or released the task",
        ),
        "creator_agent" => (
            "belongs to the agent that asked for it",
            "belong to the agent that asked for it",
        ),
        "no_wake_channel" => ("has no wake channel", "have no wake channel"),
        "filtered" => (
            "does not match its host or harness filter",
            "do not match its host or harness filter",
        ),
        "subscription_held" => (
            "is held by the subscription limit",
            "are held by the subscription limit",
        ),
        "busy" => ("is busy", "are busy"),
        "turn_unknown" => ("never reported a turn", "never reported a turn"),
        "capped" => ("is over its wake caps", "are over their wake caps"),
        "gave_up" => (
            "already failed a wake for it",
            "already failed a wake for it",
        ),
        _ => ("was passed over", "were passed over"),
    };
    format!("{n} {}", if n == 1 { one } else { many })
}

fn plural(n: u32) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// The one-line note of a `not_routed` event (Axle's own words: project keys, hosts and
/// counts). `held` is `paused` or `quiet`.
pub(super) fn summary(projects: &[String], passed: &Passed, held: Option<&str>) -> String {
    let scope = match projects {
        [] => "the task's project".to_string(),
        [one] => one.clone(),
        many => many.join(", "),
    };
    let mut out = match held {
        Some("paused") => "Not routed: wake-ups are paused".to_string(),
        Some(_) => format!("Not routed: quiet hours in {scope}"),
        None => {
            let live = passed.live_in_scope();
            if live == 0 {
                format!("Not routed: no live session in {scope}")
            } else {
                let parts: Vec<String> = passed
                    .reasons()
                    .into_iter()
                    .filter(|(r, _)| !matches!(*r, "stale" | "other_project"))
                    .map(|(r, n)| words(r, n))
                    .collect();
                format!(
                    "Not routed: {live} live session{} in {scope}, {}",
                    plural(live),
                    parts.join(", ")
                )
            }
        }
    };
    let hints: Vec<String> = passed
        .hints
        .iter()
        .take(MAX_HINTS)
        .map(|((host, project), n)| {
            format!(
                "{n} live session{} on {host} {} registered under {project}",
                plural(*n),
                if *n == 1 { "is" } else { "are" }
            )
        })
        .collect();
    if !hints.is_empty() {
        out.push_str(&format!(" ({})", hints.join("; ")));
    }
    out
}

/// The payload of a `not_routed` event.
pub(super) fn payload(
    trigger: WakeTrigger,
    projects: &[String],
    passed: &Passed,
    held: Option<&str>,
) -> serde_json::Value {
    let reasons: serde_json::Map<String, serde_json::Value> = passed
        .reasons()
        .into_iter()
        .map(|(r, n)| (r.to_string(), n.into()))
        .collect();
    let hints: Vec<serde_json::Value> = passed
        .hints
        .iter()
        .take(MAX_HINTS)
        .map(|((host, project), n)| json!({ "host": host, "project": project, "sessions": n }))
        .collect();
    json!({
        "trigger": trigger.as_str(),
        "projects": projects,
        "live_in_scope": passed.live_in_scope(),
        "reasons": reasons,
        "held": held,
        "hints": hints,
    })
}

/// How a routing attempt judged the sessions it could not use (see [`WakeService::passed`]).
pub(super) struct Judge<'a> {
    pub trigger: WakeTrigger,
    pub exclude: &'a Exclusion,
    /// The new-task fan-out's subscription gate (`takes_new_work`) applies.
    pub subscription: bool,
    /// The router's caps (session caps and the task gap) and its give-up rule apply; the
    /// fan-out checks only the session caps.
    pub router: bool,
}

/// What the routing state of a task already records in this episode (since its latest
/// routing event that is neither `queued` nor `not_routed`).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Marks {
    pub queued: bool,
    pub not_routed: bool,
}

/// The current `not_routed` event of `task`: its latest routing event, past `queued` ones,
/// while the task is still waiting for someone (open, or held with a lapsed lease). `None`
/// once it was routed, claimed, released or otherwise moved on.
pub async fn current_not_routed(
    store: &dyn Store,
    task: &Task,
    now: OffsetDateTime,
) -> StoreResult<Option<TaskEvent>> {
    let waiting = task.status == TaskStatus::Open
        || (matches!(task.status, TaskStatus::Claimed | TaskStatus::Planning)
            && task.lease_expires_at.is_some_and(|l| l <= now));
    if !waiting {
        return Ok(None);
    }
    let mut before = None;
    loop {
        let page = store
            .task_events_page(task.id, None, before, EVENT_PAGE)
            .await?;
        for e in &page {
            if ignored_for_routing(e.kind) || e.kind == TaskEventKind::Queued {
                continue;
            }
            return Ok((e.kind == TaskEventKind::NotRouted).then(|| e.clone()));
        }
        match page.last() {
            Some(last) if page.len() == EVENT_PAGE as usize => before = Some(last.id),
            _ => return Ok(None),
        }
    }
}

impl WakeService {
    /// Who `task` is never routed to (see [`Exclusion`]).
    pub async fn exclusion(&self, task: &Task) -> StoreResult<Exclusion> {
        let mut out = Exclusion::default();
        // Session candidates: the creator's (same project) and the last releaser's.
        let mut creator = None;
        if let Actor::Agent(agent, session) = task.created_by {
            let home = self
                .store
                .get_agent(agent)
                .await?
                .and_then(|a| a.project_id);
            if task.request_depth > 0 || home != Some(task.project_id) {
                out.agent = Some(survivor(&*self.store, agent).await?);
            } else {
                creator = Some(session);
            }
        }
        let released = self
            .store
            .task_events_page(task.id, Some(TaskEventKind::Released), None, 1)
            .await?
            .into_iter()
            .next();
        // Both end at the latest unblock or human Start (a task its creator parked in the
        // backlog is news to it once started), read only when there is a session to exclude.
        // The store's own event order: `at`, then the v7 id when the clock ties.
        let unblocked = if creator.is_some() || released.is_some() {
            let mut latest = None;
            for kind in [TaskEventKind::Unblocked, TaskEventKind::Started] {
                let at = self
                    .store
                    .task_events_page(task.id, Some(kind), None, 1)
                    .await?
                    .first()
                    .map(|e| (e.at, e.id));
                latest = latest.max(at);
            }
            latest
        } else {
            None
        };
        out.creator_session = creator;
        if let Some(session) = creator
            && unblocked.is_none()
        {
            out.sessions.push(session);
        }
        // The session that last gave it back, since the latest unblock: it let go of it.
        if let Some(e) = released
            && unblocked.is_none_or(|u| (e.at, e.id) > u)
            && let Actor::Agent(_, session) = e.actor
        {
            out.released_session = Some(session);
            if !out.sessions.contains(&session) {
                out.sessions.push(session);
            }
        }
        Ok(out)
    }

    /// What this routing episode of `task` already recorded.
    pub(super) async fn routing_marks(&self, task: crate::domain::TaskId) -> StoreResult<Marks> {
        let mut marks = Marks::default();
        let mut before = None;
        loop {
            let page = self
                .store
                .task_events_page(task, None, before, EVENT_PAGE)
                .await?;
            for e in &page {
                match e.kind {
                    k if ignored_for_routing(k) => {}
                    TaskEventKind::Queued => marks.queued = true,
                    TaskEventKind::NotRouted => marks.not_routed = true,
                    _ => return Ok(marks),
                }
            }
            match page.last() {
                Some(last) if page.len() == EVENT_PAGE as usize => before = Some(last.id),
                _ => return Ok(marks),
            }
        }
    }

    /// Judges every session in `task`'s projects (`extra` are the ones it spans besides its
    /// own) the way the caller's routing did, and every live session elsewhere.
    pub(super) async fn passed(
        &self,
        task: &Task,
        extra: &[ProjectId],
        judge: &Judge<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<Passed> {
        let live_since = now - self.presence_stale;
        let mut scope: Vec<ProjectId> = extra.to_vec();
        scope.push(task.project_id);
        scope.sort_unstable();
        scope.dedup();
        let mut passed = Passed::default();
        let mut hosts: HashSet<String> = HashSet::new();
        if let Some(h) = &task.eligibility.host {
            hosts.insert(h.clone());
        }
        for project in &scope {
            for (agent, session) in self.store.list_sessions(Some(*project)).await? {
                hosts.insert(agent.host.clone());
                self.judge(
                    task,
                    extra,
                    judge,
                    &agent,
                    &session,
                    now,
                    live_since,
                    &mut passed,
                )
                .await?;
            }
        }
        // A busy session will take it, so the caller records nothing: skip the wide read.
        if passed.busy > 0 {
            return Ok(passed);
        }
        let all = self.store.list_sessions(None).await?;
        let mut keys: HashMap<ProjectId, String> = HashMap::new();
        for (agent, session) in &all {
            if session.last_heartbeat_at < live_since
                || agent.project_id.is_some_and(|p| scope.contains(&p))
            {
                continue;
            }
            passed.other_project += 1;
            let Some(project) = agent.project_id else {
                continue;
            };
            if !hosts.is_empty() && !hosts.contains(&agent.host) {
                continue;
            }
            let key = match keys.get(&project) {
                Some(k) => k.clone(),
                None => {
                    let k = self.project_key(Some(project)).await?;
                    keys.insert(project, k.clone());
                    k
                }
            };
            if key.starts_with("local/") {
                let hint = (super::flatten(&agent.host, 64), super::flatten(&key, 120));
                if passed.hints.len() < MAX_HINTS || passed.hints.contains_key(&hint) {
                    *passed.hints.entry(hint).or_default() += 1;
                }
            }
        }
        Ok(passed)
    }

    #[allow(clippy::too_many_arguments)]
    async fn judge(
        &self,
        task: &Task,
        extra: &[ProjectId],
        judge: &Judge<'_>,
        agent: &Agent,
        session: &Session,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
        passed: &mut Passed,
    ) -> StoreResult<()> {
        if session.last_heartbeat_at < live_since {
            passed.stale += 1;
        } else if judge.exclude.sessions.contains(&session.id) {
            passed.creator_session += 1;
        } else if judge.exclude.agent == Some(agent.id) {
            passed.creator_agent += 1;
        } else if session.wake_channel == WakeChannel::None {
            passed.no_wake_channel += 1;
        } else if !eligible(task, extra, &super::new_task::claimant(agent, session)) {
            passed.filtered += 1;
        } else if judge.subscription && !self.takes_new_work(task, agent, session, now).await? {
            passed.subscription_held += 1;
        } else if session_busy(session, now, live_since) {
            passed.busy += 1;
        } else if session.turn_state != TurnState::Idle {
            passed.turn_unknown += 1;
        } else if self.capped(session.id, task, judge, now).await? {
            passed.capped += 1;
        } else if judge.router && self.gave_up(session.id, task.id).await? {
            passed.gave_up += 1;
        } else {
            // Free when read, taken since: as good as busy.
            passed.busy += 1;
        }
        Ok(())
    }

    /// Whether `session` is over the caps the routing that judged it applies.
    async fn capped(
        &self,
        session: SessionId,
        task: &Task,
        judge: &Judge<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        Ok(if judge.router {
            self.cap_hold(session, Some(task.id), judge.trigger, now)
                .await?
                .is_some()
        } else {
            self.session_cap(session, judge.trigger, now)
                .await?
                .is_some()
        })
    }

    /// Records a `not_routed` event for `task` unless this episode already has one, or a
    /// busy session in its projects will take it when its turn ends (the router places
    /// queued work on every idle report). `held` is `paused` or `quiet`. Call it under the
    /// routing lock of the task's projects, so two routes cannot both record one.
    pub(super) async fn mark_not_routed(
        &self,
        task: &Task,
        extra: &[ProjectId],
        judge: &Judge<'_>,
        held: Option<&str>,
        marks: Marks,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        if marks.not_routed {
            return Ok(());
        }
        let passed = if held.is_some() {
            Passed::default()
        } else {
            let passed = self.passed(task, extra, judge, now).await?;
            if passed.busy > 0 {
                return Ok(());
            }
            // The fan-out passing over only the creator's own session is no news: it made
            // the task and knows nobody else is there. The router still records it (a
            // sanctioned task waiting in the queue).
            if !judge.router
                && passed.creator_session > 0
                && passed.live_in_scope() == passed.creator_session
                && passed.hints.is_empty()
            {
                return Ok(());
            }
            passed
        };
        let mut ids = extra.to_vec();
        ids.push(task.project_id);
        ids.sort_unstable();
        ids.dedup();
        let mut projects = vec![self.project_key(Some(task.project_id)).await?];
        for id in ids.into_iter().filter(|id| *id != task.project_id) {
            if projects.len() >= MAX_SCOPE_KEYS {
                break;
            }
            projects.push(self.project_key(Some(id)).await?);
        }
        let projects: Vec<String> = projects.iter().map(|p| super::flatten(p, 120)).collect();
        self.note(
            task.id,
            TaskEventKind::NotRouted,
            Some(summary(&projects, &passed, held)),
            Some(payload(judge.trigger, &projects, &passed, held)),
            now,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_names_the_local_hint() {
        let mut passed = Passed {
            other_project: 2,
            ..Passed::default()
        };
        passed
            .hints
            .insert(("MacMini".into(), "local/macmini/iac".into()), 2);
        assert_eq!(
            summary(&["github.com/reyemtech/iac".into()], &passed, None),
            "Not routed: no live session in github.com/reyemtech/iac (2 live sessions on \
             MacMini are registered under local/macmini/iac)"
        );
    }

    #[test]
    fn summary_counts_reasons() {
        let passed = Passed {
            no_wake_channel: 1,
            creator_agent: 2,
            stale: 4,
            ..Passed::default()
        };
        assert_eq!(
            summary(&["p".into()], &passed, None),
            "Not routed: 3 live sessions in p, 2 belong to the agent that asked for it, 1 has \
             no wake channel"
        );
        assert_eq!(
            summary(&["p".into()], &passed, Some("quiet")),
            "Not routed: quiet hours in p"
        );
    }
}
