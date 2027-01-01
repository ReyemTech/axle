//! Why nobody was woken for a routable task: the `not_routed` history event, and who a
//! queued task is never routed to (its creator's exclusion).
//!
//! A task that is open and claimable but woke and reserved nobody used to wait in silence
//! (production: iac task axl-fdf480ae, unblocked with two idle iac sessions registered under a
//! `local/…` project). Now the router and the new-task fan-out count why each session in the
//! task's projects was passed over and record it once per routing episode, deduped like
//! `queued`. The payload is bounded: counts, the scope's project keys, at most
//! [`MAX_HINTS`] hints and [`MAX_NAMED`] named sessions (host and harness), never peer text.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::json;
use time::OffsetDateTime;

use crate::domain::{
    Actor, Agent, AgentId, ProjectId, Session, SessionId, Task, TaskEvent, TaskEventKind,
    TaskStatus, TurnState, WakeChannel, WakeTrigger,
};
use crate::store::{Store, StoreResult, TaskFilter, eligible};

use super::{EVENT_PAGE, WakeService, ignored_for_routing, session_busy, survivor};

/// The most `local/…` hints one `not_routed` event names.
pub const MAX_HINTS: usize = 3;
/// The most project keys of the task's scope one `not_routed` event lists.
const MAX_SCOPE_KEYS: usize = 4;
/// The most live sessions one `not_routed` event names; past it the note gives counts.
pub const MAX_NAMED: usize = 6;
/// A `not_routed` event younger than this is not replaced (spam guard).
const RENOTE_AFTER: time::Duration = time::Duration::minutes(5);
/// With a busy session in scope, the first `not_routed` waits until the task has been queued
/// this long: a busy session usually takes it when its turn ends.
const BUSY_GRACE: time::Duration = time::Duration::seconds(60);

/// Who a routed task is never offered to. The creator's agent only when it asked across
/// projects (a work request, `request_depth > 0`, or its home project is not the task's);
/// otherwise just the session that created it and every session that released it since its
/// latest progress, so a task an agent made for its own project can go to that agent's other
/// sessions. The creator exclusion ends once the task is unblocked or the human starts it from
/// the backlog: a blocked step its creator queued is that session's own next step, and a
/// started backlog task is the human's ask. The releasers' ends at any progress or reset
/// event ([`super::fruitless::releasers`]: a start, edit, unblock, plan, PR, …); a release
/// after it excludes the releaser again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exclusion {
    pub agent: Option<AgentId>,
    pub sessions: Vec<SessionId>,
    /// Same-project creating session, kept separate so a held NewTask retry can rank it last.
    pub creator_session: Option<SessionId>,
    /// Sessions excluded because they released the task since its latest progress.
    pub released_sessions: Vec<SessionId>,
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
    /// Idle sessions at their build cap (`work.max_parallel_builds` live claims); router only.
    pub live_claims: u32,
    /// Idle sessions at their plan cap (`work.max_parallel_plans` live plans), for a task
    /// that needs a plan; router only.
    pub live_plans: u32,
    /// The first [`MAX_NAMED`] live sessions in the task's projects, each with its reason.
    pub sessions: Vec<Named>,
    /// Live sessions whose agent's home project is not in the task's scope.
    pub other_project: u32,
    /// `(host, project key) -> live sessions` registered under a `local/…` project on a host
    /// the task's projects have agents on.
    pub hints: BTreeMap<(String, String), u32>,
}

/// One live session a `not_routed` event names: Axle's own labels, never peer text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Named {
    pub host: String,
    pub harness: String,
    pub reason: &'static str,
    /// `live_claims` and `live_plans`: "held/cap".
    pub detail: Option<String>,
}

impl Passed {
    /// Counts one session passed over for `reason`, naming it unless it is stale.
    fn add(&mut self, reason: &'static str, agent: &Agent, detail: Option<String>) {
        let n = match reason {
            "stale" => &mut self.stale,
            "creator_session" => &mut self.creator_session,
            "creator_agent" => &mut self.creator_agent,
            "no_wake_channel" => &mut self.no_wake_channel,
            "filtered" => &mut self.filtered,
            "subscription_held" => &mut self.subscription_held,
            "turn_unknown" => &mut self.turn_unknown,
            "capped" => &mut self.capped,
            "gave_up" => &mut self.gave_up,
            "live_claims" => &mut self.live_claims,
            "live_plans" => &mut self.live_plans,
            _ => &mut self.busy,
        };
        *n += 1;
        if reason != "stale" && self.sessions.len() < MAX_NAMED {
            self.sessions.push(Named {
                host: super::flatten(&agent.host, 64),
                harness: super::flatten(&agent.harness, 32),
                reason,
                detail,
            });
        }
    }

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
            + self.live_claims
            + self.live_plans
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
            ("live_claims", self.live_claims),
            ("live_plans", self.live_plans),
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
    format!("{n} {}", phrase(reason, n))
}

/// The verb phrase of a reason for `n` sessions, e.g. "have no wake channel".
fn phrase(reason: &str, n: u32) -> &'static str {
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
        "live_claims" => ("is at its build cap", "are at their build cap"),
        "live_plans" => ("is at its plan cap", "are at their plan cap"),
        _ => ("was passed over", "were passed over"),
    };
    if n == 1 { one } else { many }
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
            } else if passed.sessions.len() == live as usize {
                // Few enough to name each: "Claude (MacMini) is at its build cap (3/3)".
                let parts: Vec<String> = passed
                    .sessions
                    .iter()
                    .map(|s| {
                        let mut part = format!(
                            "{} ({}) {}",
                            crate::service::autonomy::limits::harness_name(&s.harness),
                            s.host,
                            phrase(s.reason, 1)
                        );
                        if let Some(d) = &s.detail {
                            part.push_str(&format!(" ({d})"));
                        }
                        part
                    })
                    .collect();
                format!(
                    "Not routed: {live} live session{} in {scope}: {}",
                    plural(live),
                    parts.join(", ")
                )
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
    let sessions: Vec<serde_json::Value> = passed
        .sessions
        .iter()
        .map(|s| {
            json!({
                "host": s.host,
                "harness": s.harness,
                "reason": s.reason,
                "detail": s.detail,
            })
        })
        .collect();
    json!({
        "trigger": trigger.as_str(),
        "projects": projects,
        "live_in_scope": passed.live_in_scope(),
        "reasons": reasons,
        "held": held,
        "hints": hints,
        "sessions": sessions,
    })
}

/// The reason set of a `not_routed` payload: its reason keys and its hold.
fn reason_set(payload: &serde_json::Value) -> (Vec<String>, serde_json::Value) {
    let mut keys: Vec<String> = payload["reasons"]
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort_unstable();
    (keys, payload["held"].clone())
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
#[derive(Debug, Clone, Default)]
pub(super) struct Marks {
    pub queued: bool,
    /// The episode's first `queued` event.
    pub queued_at: Option<OffsetDateTime>,
    /// The episode's latest `not_routed` event.
    pub not_routed: Option<TaskEvent>,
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
        // The creator's ends at the latest unblock or human Start (a task its creator parked
        // in the backlog is news to it once started), read only when there is a creator.
        let unblocked = if creator.is_some() {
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
        // The sessions that gave it back since its latest progress: they let go of it.
        out.released_sessions = self.released_sessions(task.id).await?;
        for session in &out.released_sessions {
            if !out.sessions.contains(session) {
                out.sessions.push(*session);
            }
        }
        Ok(out)
    }

    /// The sessions that released `task` since its latest progress
    /// ([`super::fruitless::releasers`]), read newest first a page at a time; past ten pages
    /// without a progress event, the releasers seen so far.
    pub async fn released_sessions(
        &self,
        task: crate::domain::TaskId,
    ) -> StoreResult<Vec<SessionId>> {
        let mut events = Vec::new();
        for _ in 0..10 {
            let before = events.last().map(|e: &crate::domain::TaskEvent| e.id);
            let page = self
                .store
                .task_events_page(task, None, before, EVENT_PAGE)
                .await?;
            let more = page.len() == EVENT_PAGE as usize;
            events.extend(page);
            let (sessions, settled) = super::fruitless::releasers(&events);
            if settled || !more {
                return Ok(sessions);
            }
        }
        Ok(super::fruitless::releasers(&events).0)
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
                // Pages run newest first.
                match e.kind {
                    k if ignored_for_routing(k) => {}
                    TaskEventKind::Queued => {
                        marks.queued = true;
                        marks.queued_at = Some(e.at);
                    }
                    TaskEventKind::NotRouted => {
                        if marks.not_routed.is_none() {
                            marks.not_routed = Some(e.clone());
                        }
                    }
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
        // The router's cap, read once: `work.max_parallel_plans` for a task that needs a plan
        // (`true`), else the build cap (`work.max_parallel_builds`).
        let claim_cap = if judge.router {
            let effective =
                crate::service::settings::effective(&*self.store, Some(task.project_id)).await?;
            Some(if task.needs_plan() {
                (true, effective.max_parallel_plans().max(1) as usize)
            } else {
                (false, effective.max_parallel_builds().max(1) as usize)
            })
        } else {
            None
        };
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
                    claim_cap,
                    &mut passed,
                )
                .await?;
            }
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
        claim_cap: Option<(bool, usize)>,
        passed: &mut Passed,
    ) -> StoreResult<()> {
        let mut detail = None;
        let reason = if session.last_heartbeat_at < live_since {
            "stale"
        } else if judge.exclude.sessions.contains(&session.id) {
            "creator_session"
        } else if judge.exclude.agent == Some(agent.id) {
            "creator_agent"
        } else if session.wake_channel == WakeChannel::None {
            "no_wake_channel"
        } else if !eligible(task, extra, &super::new_task::claimant(agent, session)) {
            "filtered"
        } else if judge.subscription && !self.takes_new_work(task, agent, session, now).await? {
            "subscription_held"
        } else if session_busy(session, now, live_since) {
            "busy"
        } else if session.turn_state != TurnState::Idle {
            "turn_unknown"
        } else if self.capped(session.id, task, judge, now).await? {
            "capped"
        } else if judge.router && self.gave_up(session.id, task.id).await? {
            "gave_up"
        } else if let Some((plan, cap)) = claim_cap
            && let held = if plan {
                self.live_plans_held(agent.id, session.id, now).await?
            } else {
                self.live_claims_held(session.id, task, now).await?
            }
            && held >= cap
        {
            detail = Some(format!("{held}/{cap}"));
            if plan { "live_plans" } else { "live_claims" }
        } else {
            // Free when read, taken since: as good as busy.
            "busy"
        };
        passed.add(reason, agent, detail);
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

    /// Records a `not_routed` event for `task`, at most one per [`RENOTE_AFTER`] and only
    /// when its reason set changed since the episode's last one. While a session in its
    /// projects is busy the first one waits until the task has been queued [`BUSY_GRACE`]
    /// (a busy session usually takes it when its turn ends). `held` is `paused` or `quiet`.
    /// Call it under the routing lock of the task's projects, so two routes cannot both
    /// record one.
    pub(super) async fn mark_not_routed(
        &self,
        task: &Task,
        extra: &[ProjectId],
        judge: &Judge<'_>,
        held: Option<&str>,
        marks: Marks,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        if marks
            .not_routed
            .as_ref()
            .is_some_and(|e| now - e.at < RENOTE_AFTER)
        {
            return Ok(());
        }
        let passed = if held.is_some() {
            Passed::default()
        } else {
            // Boxed: judging every session is a large future, and routing runs it inline
            // (a 2 MiB test thread overflowed once).
            let passed = Box::pin(self.passed(task, extra, judge, now)).await?;
            if marks.not_routed.is_none()
                && passed.busy > 0
                && marks.queued_at.is_none_or(|q| now - q < BUSY_GRACE)
            {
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
        let payload = payload(judge.trigger, &projects, &passed, held);
        if marks.not_routed.as_ref().is_some_and(|e| {
            e.payload
                .as_ref()
                .is_some_and(|p| reason_set(p) == reason_set(&payload))
        }) {
            return Ok(());
        }
        self.note(
            task.id,
            TaskEventKind::NotRouted,
            Some(summary(&projects, &passed, held)),
            Some(payload),
            now,
        )
        .await
    }
}

/// Appends to `list` each sanctioned open task of `project` with a current `not_routed`
/// event, its note as the why, unless `list` already has it: `/v1/autonomy` and the
/// autonomy panel's "Waiting for an agent".
pub async fn add_unrouted(
    store: &dyn Store,
    project: ProjectId,
    list: &mut Vec<(Task, String)>,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let open = store
        .list_tasks(&TaskFilter {
            project: Some(project),
            status: Some(TaskStatus::Open),
            ..TaskFilter::default()
        })
        .await?;
    for task in open
        .into_iter()
        .filter(|t| t.sanctioned && t.project_id == project)
    {
        if list.iter().any(|(t, _)| t.id == task.id) {
            continue;
        }
        if let Some(note) = current_not_routed(store, &task, now)
            .await?
            .and_then(|e| e.note)
        {
            list.push((task, note));
        }
    }
    Ok(())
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
    fn summary_names_few_sessions() {
        let named = |host: &str, harness: &str, reason, detail: Option<&str>| Named {
            host: host.into(),
            harness: harness.into(),
            reason,
            detail: detail.map(Into::into),
        };
        let mut passed = Passed {
            live_claims: 1,
            busy: 1,
            sessions: vec![
                named("MacMini", "claude-code", "live_claims", Some("4/3")),
                named("creed", "codex", "busy", None),
            ],
            ..Passed::default()
        };
        assert_eq!(
            summary(&["p".into()], &passed, None),
            "Not routed: 2 live sessions in p: Claude (MacMini) is at its build cap (4/3), \
             Codex (creed) is busy"
        );
        let p = payload(WakeTrigger::Queue, &["p".into()], &passed, None);
        assert_eq!(p["sessions"][0]["detail"], "4/3");
        assert_eq!(p["sessions"][1]["reason"], "busy");
        // More live sessions than are named: counts only.
        passed.busy = 7;
        assert_eq!(
            summary(&["p".into()], &passed, None),
            "Not routed: 8 live sessions in p, 7 are busy, 1 is at its build cap"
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
