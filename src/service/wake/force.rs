//! Force-wake: the human owner wakes one session about one task, in any live state, without
//! reassigning it (`POST /v1/operator/tasks/{id}/wake`, the task page's Wake).
//!
//! It never writes a claim, a lease, a status or a reservation for the task. It skips quiet
//! hours, the session caps, the router's claim cap and the subscription gate (the owner
//! asked), not paused wake-ups, and goes at most once per task and session a minute.

use serde_json::json;
use time::{Duration, OffsetDateTime};

use crate::domain::{
    Agent, AgentId, Session, Task, TaskEventKind, TaskStatus, WakeKind, WakeOutcome, WakeTrigger,
};
use crate::service::capacity;
use crate::store::{AttemptQuery, StoreError, StoreResult, eligible};

use super::{IDLE_SETTLE, OFFLINE, SubmitOutcome, WakeService, decide, new_task};

/// The least time between two forced wakes of one session about one task.
pub const FORCE_WAKE_GAP: Duration = Duration::seconds(60);

/// Who the owner asked to wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForceTarget {
    /// The holder when it can be reached, else whoever is available.
    Default,
    /// Only the holder (held for it while it is offline, with holding on).
    Holder,
    /// This agent, which must be eligible for the task and live.
    Agent(AgentId),
}

/// How the woken session was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChosenBy {
    Holder,
    Available,
    You,
}

impl ChosenBy {
    pub fn as_str(self) -> &'static str {
        match self {
            ChosenBy::Holder => "holder",
            ChosenBy::Available => "available",
            ChosenBy::You => "you",
        }
    }
}

/// What became of a forced wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForceOutcome {
    /// The session was idle and woken now.
    Sent,
    /// The session was busy: the wake waits for its turn to end.
    Deferred,
    /// The holder is offline: the wake waits for it to heartbeat again.
    HeldOffline,
}

impl ForceOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ForceOutcome::Sent => "sent",
            ForceOutcome::Deferred => "deferred",
            ForceOutcome::HeldOffline => "held_offline",
        }
    }
}

/// The session a forced wake goes to, and why.
#[derive(Debug, Clone)]
pub struct ForceChoice {
    pub session: Session,
    pub agent: Agent,
    /// The session holds the task.
    pub holder: bool,
    pub chosen_by: ChosenBy,
    /// The task's holder could not be reached, so someone else was chosen.
    pub holder_offline: bool,
}

impl ForceChoice {
    /// `<harness> (<host>)`, as the history note and the confirm name it.
    pub fn label(&self) -> String {
        format!(
            "{} ({})",
            crate::service::autonomy::limits::harness_name(&self.agent.harness),
            super::flatten(&self.agent.host, 64)
        )
    }
}

/// A forced wake that went out (or waits for its session).
#[derive(Debug, Clone)]
pub struct ForceWoken {
    pub choice: ForceChoice,
    pub outcome: ForceOutcome,
}

/// Why a forced wake was refused; nothing was written.
#[derive(Debug, thiserror::Error)]
pub enum ForceWakeError {
    #[error("task_not_wakeable")]
    NotWakeable,
    #[error("wakes_paused")]
    Paused,
    #[error("no_target_available: {0}")]
    NoTarget(String),
    #[error("target_unreachable")]
    Unreachable,
    #[error("target_ineligible")]
    Ineligible,
    #[error("wake_too_recent")]
    TooRecent,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ForceWakeError {
    /// The stable error code an API answers.
    pub fn code(&self) -> &'static str {
        match self {
            ForceWakeError::NotWakeable => "task_not_wakeable",
            ForceWakeError::Paused => "wakes_paused",
            ForceWakeError::NoTarget(_) => "no_target_available",
            ForceWakeError::Unreachable => "target_unreachable",
            ForceWakeError::Ineligible => "target_ineligible",
            ForceWakeError::TooRecent => "wake_too_recent",
            ForceWakeError::Store(_) => "internal",
        }
    }
}

/// Whether a session can take a forced wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Idle (sent now) or busy (deferred to its turn end).
    Yes,
    /// Offline with holding on: deferred until it heartbeats again.
    Held,
    No,
}

/// The `Next:` line of a forced wake about `task`.
pub(super) fn next_line(task: &Task) -> String {
    let id = task.id;
    if task.status == TaskStatus::Open && task.owner_session_id.is_none() {
        format!(
            "Next: call task_get with id {id} and read its newest posts. The owner forced this \
             wake; nobody holds the task, so you may claim it as usual."
        )
    } else {
        format!(
            "Next: call task_get with id {id} and read its newest posts. The owner forced this \
             wake; it does not reassign the task. If you hold it, continue or post what blocks \
             you. If another agent holds it, do not claim it: post what you find with task_post."
        )
    }
}

impl WakeService {
    /// The live, idle sessions eligible for `task`, one per agent, in the router's order
    /// (never woken first, then least recently woken, then idle the longest).
    pub async fn eligible_idle_agents(&self, task: &Task) -> StoreResult<Vec<(Agent, Session)>> {
        let projects = self.store.task_projects(task.id).await?;
        let now = self.clock.now();
        let mut seen = std::collections::HashSet::new();
        Ok(self
            .store
            .wake_candidates(now - self.presence_stale, now - IDLE_SETTLE, now)
            .await?
            .into_iter()
            .filter(|(agent, session)| {
                eligible(task, &projects, &new_task::claimant(agent, session))
                    && seen.insert(agent.id)
            })
            .collect())
    }

    async fn reach(&self, session: &Session, now: OffsetDateTime) -> StoreResult<Reach> {
        if self.busy(session.id, now).await? {
            return Ok(Reach::Yes);
        }
        Ok(match self.unwakeable(session.id, now).await? {
            None => Reach::Yes,
            Some(OFFLINE) if self.holds_offline() => Reach::Held,
            Some(_) => Reach::No,
        })
    }

    /// Who a forced wake of `task` for `target` would wake, without waking anyone: the task
    /// page's confirm reads it, and [`Self::force_wake`] acts on it.
    pub async fn force_choice(
        &self,
        task: &Task,
        target: ForceTarget,
    ) -> Result<ForceChoice, ForceWakeError> {
        if matches!(
            task.status,
            TaskStatus::Done | TaskStatus::Cancelled | TaskStatus::Backlog
        ) {
            return Err(ForceWakeError::NotWakeable);
        }
        if self.store.server_settings().await?.wake_paused {
            return Err(ForceWakeError::Paused);
        }
        let now = self.clock.now();
        let holder = match task.owner_session_id {
            Some(id) => match self.store.get_session(id).await? {
                Some(s) => self.store.get_agent(s.agent_id).await?.map(|a| (a, s)),
                None => None,
            },
            None => None,
        };
        let choice = |agent: Agent, session: Session, chosen_by, holder_offline| ForceChoice {
            holder: task.owner_session_id == Some(session.id),
            session,
            agent,
            chosen_by,
            holder_offline,
        };
        match target {
            ForceTarget::Holder => {
                let Some((agent, session)) = holder else {
                    return Err(ForceWakeError::Unreachable);
                };
                if self.reach(&session, now).await? == Reach::No {
                    return Err(ForceWakeError::Unreachable);
                }
                Ok(choice(agent, session, ChosenBy::Holder, false))
            }
            ForceTarget::Agent(id) => {
                let Some(agent) = self.store.get_agent(id).await? else {
                    return Err(ForceWakeError::Ineligible);
                };
                let projects = self.store.task_projects(task.id).await?;
                let mut sessions: Vec<Session> = self
                    .store
                    .list_sessions(agent.project_id)
                    .await?
                    .into_iter()
                    .filter(|(a, s)| {
                        a.id == agent.id
                            && eligible(task, &projects, &new_task::claimant(&agent, s))
                    })
                    .map(|(_, s)| s)
                    .collect();
                if sessions.is_empty() {
                    return Err(ForceWakeError::Ineligible);
                }
                // The holding session first, then the newest heartbeat.
                sessions.sort_by_key(|s| {
                    (
                        task.owner_session_id != Some(s.id),
                        std::cmp::Reverse(s.last_heartbeat_at),
                    )
                });
                for session in sessions {
                    // Live only: a chosen agent that is offline is not held for.
                    if self.reach(&session, now).await? == Reach::Yes {
                        return Ok(choice(agent, session, ChosenBy::You, false));
                    }
                }
                Err(ForceWakeError::Unreachable)
            }
            ForceTarget::Default => {
                let holder_offline = match holder {
                    Some((agent, session)) => {
                        if self.reach(&session, now).await? == Reach::Yes {
                            return Ok(choice(agent, session, ChosenBy::Holder, false));
                        }
                        true
                    }
                    None => false,
                };
                let candidates = self.eligible_idle_agents(task).await?;
                let headroom = self.headrooms(&candidates, now).await?;
                let mut ranked: Vec<_> = candidates
                    .into_iter()
                    .zip(headroom)
                    .map(|(item, headroom)| capacity::Candidate { item, headroom })
                    .collect();
                // The router's ranking, without its subscription gate or claim cap.
                capacity::rank(&mut ranked);
                match ranked.into_iter().next() {
                    Some(c) => Ok(choice(
                        c.item.0,
                        c.item.1,
                        ChosenBy::Available,
                        holder_offline,
                    )),
                    None => Err(ForceWakeError::NoTarget(
                        self.nobody_available(task, now).await?,
                    )),
                }
            }
        }
    }

    /// Why nobody can take a forced wake of `task`: the router's `not_routed` words.
    async fn nobody_available(&self, task: &Task, now: OffsetDateTime) -> StoreResult<String> {
        let extra = self.store.task_projects(task.id).await?;
        let exclude = super::Exclusion::default();
        let judge = super::not_routed::Judge {
            trigger: WakeTrigger::ForceWake,
            exclude: &exclude,
            subscription: false,
            router: false,
        };
        let passed = Box::pin(self.passed(task, &extra, &judge, now)).await?;
        let mut keys = vec![self.project_key(Some(task.project_id)).await?];
        for id in extra.into_iter().filter(|id| *id != task.project_id) {
            keys.push(self.project_key(Some(id)).await?);
        }
        let keys: Vec<String> = keys.iter().map(|k| super::flatten(k, 120)).collect();
        let summary = super::not_routed::summary(&keys, &passed, None);
        Ok(summary
            .strip_prefix("Not routed: ")
            .unwrap_or(&summary)
            .to_string())
    }

    /// Wakes one session about `task` for the owner ([`Self::force_choice`] picks it), unless
    /// it was force-woken about the task within [`FORCE_WAKE_GAP`], and records a
    /// `wake_forced` history event (carrying `request`, the operator request id, when given,
    /// so a retry of an abandoned request finds its own wake). Never touches the task's claim,
    /// lease or status.
    pub async fn force_wake(
        &self,
        task: &Task,
        target: ForceTarget,
        request: Option<&str>,
    ) -> Result<ForceWoken, ForceWakeError> {
        let choice = self.force_choice(task, target).await?;
        let session = choice.session.id;
        // The pause and the cooldown are checked, and the wake submitted, under the routing
        // lock `submit_intent` takes: of two concurrent forced wakes of one session about
        // one task, exactly one goes.
        let project = self.project_for_session(session).await?;
        let _routing = self.lock_projects([project, Some(task.project_id)]).await?;
        if self.store.server_settings().await?.wake_paused {
            return Err(ForceWakeError::Paused);
        }
        let now = self.clock.now();
        if self
            .forced_since(task, session, now - FORCE_WAKE_GAP, WakeOutcome::Sent)
            .await?
            + self
                .forced_since(task, session, now - FORCE_WAKE_GAP, WakeOutcome::Deferred)
                .await?
            > 0
        {
            return Err(ForceWakeError::TooRecent);
        }
        let intent = decide::WakeIntent {
            target: decide::Target::Session(session),
            task: Some(task.id),
            trigger: WakeTrigger::ForceWake,
            priority: Some(task.priority),
            origin: decide::Origin::Human,
            expires_at: None,
            stable_id: None,
            text: None,
            idle_before: None,
        };
        let outcome = match self
            .submit_session_locked(intent, Some(task), None, session, project)
            .await?
        {
            SubmitOutcome::Session(Some(_)) => ForceOutcome::Sent,
            SubmitOutcome::Session(None)
                if self
                    .forced_since(task, session, now, WakeOutcome::Deferred)
                    .await?
                    > 0 =>
            {
                if self
                    .offline_since(session, self.clock.now())
                    .await?
                    .is_some()
                {
                    ForceOutcome::HeldOffline
                } else {
                    ForceOutcome::Deferred
                }
            }
            // Paused meanwhile: a held forced wake is logged, never left pending.
            SubmitOutcome::Held("wake-ups paused") => return Err(ForceWakeError::Paused),
            // Held for another reason: deferred, as a busy session's is.
            SubmitOutcome::Held(_) => ForceOutcome::Deferred,
            _ if self.store.server_settings().await?.wake_paused => {
                return Err(ForceWakeError::Paused);
            }
            _ => return Err(ForceWakeError::Unreachable),
        };
        let mut note = format!("Owner forced a wake of {}", choice.label());
        if choice.holder_offline {
            note.push_str("; the holder is offline");
        }
        self.note(
            task.id,
            TaskEventKind::WakeForced,
            Some(note),
            Some(json!({
                "session_id": session.to_string(),
                "agent_id": choice.agent.id.to_string(),
                "chosen_by": choice.chosen_by.as_str(),
                "outcome": outcome.as_str(),
                "holder": choice.holder,
                "request_id": request,
            })),
            self.clock.now(),
        )
        .await?;
        Ok(ForceWoken { choice, outcome })
    }

    /// Forced wakes of `session` about `task` logged `outcome` since `since`.
    pub async fn forced_since(
        &self,
        task: &Task,
        session: crate::domain::SessionId,
        since: OffsetDateTime,
        outcome: WakeOutcome,
    ) -> StoreResult<u32> {
        self.store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome,
                session: Some(session),
                task: Some(task.id),
                from_agent: None,
                triggers: Some(vec![WakeTrigger::ForceWake]),
                since,
                per_prompt: false,
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forced_wake_is_human_never_steers_and_says_it_does_not_reassign() {
        assert!(super::super::human_trigger(WakeTrigger::ForceWake));
        assert!(!super::super::steer_ok(WakeTrigger::ForceWake, true));
        assert!(super::super::ignored_for_routing(TaskEventKind::WakeForced));
        assert!(super::super::reason(WakeTrigger::ForceWake).contains("not reassigned to you"));
    }
}
