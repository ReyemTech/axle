//! Wakes for new work and direct messages: a new open task wakes every live session that
//! may claim it (the first claim wins), and a peer's direct message wakes the recipient
//! within the peer guards.

use std::collections::HashMap;

use time::OffsetDateTime;

use crate::domain::{
    Agent, AgentId, Session, SessionId, Task, TaskId, TaskStatus, TurnState, WakeChannel, WakeKind,
    WakeOutcome, WakeTrigger,
};
use crate::service::capacity;
use crate::store::{AttemptQuery, Claimant, PendingWake, StoreResult, eligible};

use super::guards::{self, GuardError};
use super::not_routed::{Exclusion, Judge};
use super::{
    Attempt, DEFERRED_BUSY, RESERVATION, SteerResult, WakeService, cap_hold_of, held_origin,
    session_busy, survivor,
};

/// What [`WakeService::announce_new_task`] did: sessions woken now, and sessions given a
/// pending wake sent when their turn ends (busy or over their caps).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Announced {
    pub woken: u32,
    pub deferred: u32,
}

impl Announced {
    /// Whether anyone was woken or will be.
    pub fn reached(self) -> bool {
        self.woken + self.deferred > 0
    }
}

/// Whether `t` can still be claimed by whoever a new-task wake reached: open and unheld.
pub(super) fn claimable(t: &Task) -> bool {
    t.status == TaskStatus::Open && t.owner_session_id.is_none()
}

/// The wake-log detail of a new-task wake held while the session with the most headroom,
/// woken first, has [`RESERVATION`] to claim the task (see [`WakeService::staggered`]).
pub(super) const DEFERRED_STAGGER: &str = "waiting for the session with the most headroom";

/// The `Next:` line of a new-task wake.
pub(super) fn next_line(id: TaskId, project: &str, plan_only: bool) -> String {
    if plan_only {
        format!(
            "Plan requested for task {id} in {project}: `task_claim` it to write the plan. \
             This task is plan-only; do not start implementation. If the claim fails, someone \
             else has it, so stop."
        )
    } else {
        format!(
            "New task {id} in {project}: `task_claim` it if you can take it. If the claim fails, \
             someone else has it, so stop."
        )
    }
}

impl WakeService {
    /// Announces `task`, just created, to the agents that may claim it
    /// (`work.wake_on_new_task`, on by default): every live, wakeable session eligible for it
    /// (its project or one it spans, its host and harness filters), with the creator session
    /// ranked last, staggered by subscription headroom: the first idle session
    /// within its caps, most headroom first ([`capacity::rank`]), is woken now (`NewTask`, a
    /// task-less reservation); every other one gets a pending wake, held for [`RESERVATION`]
    /// ([`Self::staggered`]). With nobody woken now, a busy one, or one over its caps, gets a
    /// pending wake sent when its turn ends. Pending wakes are dropped once the task is
    /// claimed. Whoever claims first wins: the
    /// claim is the guarded truth, the others are told "already claimed".
    ///
    /// Nothing is announced for a task that is not open and unheld (a work request still
    /// `requested`), one an unsatisfied `blocked-by` blocker gates, a subtask of a task in `planning`, while wake-ups are paused or in the
    /// project's quiet hours. Returns how many sessions were woken now and how many will be.
    ///
    /// When nobody was woken nor given a pending wake (paused, quiet hours, or no session in
    /// the task's projects could take it), a `not_routed` event says why, once per routing
    /// episode (see `not_routed`).
    pub async fn announce_new_task(
        &self,
        task: &Task,
        creator: Option<SessionId>,
    ) -> StoreResult<Announced> {
        let intent = super::decide::WakeIntent {
            target: super::decide::Target::Project(task.project_id),
            task: Some(task.id),
            trigger: WakeTrigger::NewTask,
            priority: Some(task.priority),
            origin: super::decide::Origin::System,
            expires_at: None,
            stable_id: None,
            text: None,
            idle_before: None,
        };
        match self
            .submit_intent(
                intent,
                Some(task),
                None,
                creator,
                &super::RouteOpts::default(),
            )
            .await?
        {
            super::SubmitOutcome::Project(out) => Ok(out),
            _ => Ok(Announced::default()),
        }
    }

    pub(super) async fn perform_project_fanout(
        &self,
        task: &Task,
        creator: Option<SessionId>,
        decision: super::decide::Decision,
    ) -> StoreResult<Announced> {
        let none = Announced::default();
        if !claimable(task) {
            return Ok(none);
        }
        // Gated by an unsatisfied blocker: announced when the last one is satisfied. A
        // plan-only task is planned past its blockers (axl-8e68901f).
        if !task.plan_only && !self.store.unsatisfied_blockers(task.id).await?.is_empty() {
            return Ok(none);
        }
        if let Some(parent) = task.parent_id
            && self
                .store
                .get_task(parent)
                .await?
                .is_some_and(|p| p.status == TaskStatus::Planning)
        {
            return Ok(none);
        }
        if !crate::service::settings::effective(&*self.store, Some(task.project_id))
            .await?
            .wake_on_new_task()
        {
            return Ok(none);
        }
        let trigger = WakeTrigger::NewTask;
        let extra = self.store.task_projects(task.id).await?;
        let mut project_ids = extra.clone();
        project_ids.push(task.project_id);
        project_ids.sort_unstable();
        project_ids.dedup();
        let _routing = self
            .lock_projects(project_ids.iter().copied().map(Some))
            .await?;
        let now = self.clock.now();
        // The creator remains a fallback candidate, ranked last below. This exclusion only
        // judges why nobody was reached (`not_routed`): passing over the creator alone is no
        // news, since it made the task.
        let exclude = Exclusion {
            agent: None,
            sessions: creator.into_iter().collect(),
            ..Exclusion::default()
        };
        let judge = Judge {
            trigger,
            exclude: &exclude,
            subscription: true,
            router: false,
        };
        // Paused wake-ups and quiet hours defer this project intent. The queued task is
        // reconsidered by the wake tick after the hold clears.
        let held = match decision {
            super::decide::Decision::Hold {
                reason: "wake-ups paused",
                ..
            } => Some("paused"),
            super::decide::Decision::Hold {
                reason: "quiet hours",
                ..
            } => Some("quiet"),
            _ => None,
        };
        if held.is_some() {
            self.mark_queued(task, &extra, &judge, held, now).await?;
            return Ok(none);
        }
        let live_since = now - self.presence_stale;
        let mut sessions = Vec::new();
        for project in project_ids {
            sessions.extend(self.store.list_sessions(Some(project)).await?);
        }
        sessions.retain(|(agent, session)| {
            session.last_heartbeat_at >= live_since
                && session.wake_channel != WakeChannel::None
                && eligible(task, &extra, &claimant(agent, session))
        });
        // The subscription gate, then the most headroom first: the first idle session in
        // this order is woken now, the others wait for it (`DEFERRED_STAGGER`).
        let headroom = self.headrooms(&sessions, now).await?;
        let model_holds = self.model_limit_holds(task, &sessions, now).await?;
        let has_headroom = headroom.iter().any(Option::is_some);
        let mut candidates = sessions
            .into_iter()
            .zip(headroom)
            .zip(model_holds)
            .filter_map(|((item, headroom), held)| (!held).then_some((item, headroom)))
            .collect::<Vec<_>>();
        sessions = candidates.iter().map(|(item, _)| item.clone()).collect();
        if has_headroom {
            let limit = self.limit_percent(task).await?;
            let all = candidates
                .drain(..)
                .map(|(item, headroom)| capacity::Candidate { item, headroom })
                .collect();
            let mut kept = capacity::gate(all, limit, trigger);
            capacity::rank(&mut kept);
            sessions = kept.into_iter().map(|c| c.item).collect();
        }
        sessions.sort_by_key(|(_, session)| Some(session.id) == creator);
        let ids: Vec<SessionId> = sessions.iter().map(|(_, s)| s.id).collect();
        let caps = self.caps_of(&ids, None, now).await?;
        // The pending wakes and the log rows are written together after the loop, one store
        // call each; a reservation made before an error is still logged and woken.
        let mut out = Announced::default();
        let mut deferred = Vec::new();
        let mut attempts = Vec::new();
        let mut woken = Vec::new();
        let looped: StoreResult<()> = async {
            for (_, session) in &sessions {
                let why = if session_busy(session, now, live_since) {
                    DEFERRED_BUSY
                } else if session.turn_state != TurnState::Idle {
                    continue;
                } else if let Some(why) = cap_hold_of(caps.get(&session.id), false, trigger) {
                    why
                } else if out.woken > 0 {
                    DEFERRED_STAGGER
                } else if !self
                    .store
                    .reserve_session(&self.reservation(session.id, None, now, false))
                    .await?
                {
                    // It went busy (or was reserved) since it was read.
                    DEFERRED_BUSY
                } else {
                    attempts.push(Attempt {
                        trigger,
                        task: Some(task.id),
                        session: Some(session.id),
                        from: None,
                        outcome: WakeOutcome::Sent,
                        detail: None,
                        at: now,
                    });
                    woken.push(session.id);
                    out.woken += 1;
                    continue;
                };
                // A pending new-task wake (no history event: one per session would flood
                // the task's history) and a `deferred` attempt with why.
                deferred.push(PendingWake {
                    session: session.id,
                    task: Some(task.id),
                    trigger,
                    from: None,
                    at: now,
                });
                attempts.push(Attempt {
                    trigger,
                    task: Some(task.id),
                    session: Some(session.id),
                    from: None,
                    outcome: WakeOutcome::Deferred,
                    detail: Some(why.into()),
                    at: now,
                });
                out.deferred += 1;
            }
            Ok(())
        }
        .await;
        // A failed pending-wake write drops only the deferred rows' log: the sessions
        // already reserved are still logged.
        let deferred_written = if deferred.is_empty() {
            Ok(())
        } else {
            self.store.defer_wakes(&deferred).await.map(drop)
        };
        if deferred_written.is_err() {
            attempts.retain(|a| a.outcome == WakeOutcome::Sent);
        }
        // Reserved sessions are woken even when the log write fails: a reservation left
        // without its wake would hold the session until it lapses.
        let logged = self.log_all(attempts).await;
        for session in woken {
            self.request_wake(session, Some(task), trigger, false).await;
        }
        logged?;
        looped?;
        deferred_written?;
        if !out.reached() {
            let marks = self.routing_marks(task.id).await?;
            self.mark_not_routed(task, &extra, &judge, None, marks, now)
                .await?;
        }
        Ok(out)
    }

    /// Whether `session` may be offered new work: not when the autonomy subscription gate
    /// holds its harness account at the task's project's `work.autonomy_limit_percent` (a
    /// usable 5-hour or weekly reading at or above it), so new-task fan-out never spends a
    /// subscription near its limit. An API-key session, or one with no usable reading, is
    /// not held here: a new-task wake is not autonomous, and missing data must not cut a
    /// session off from work it was already offered before autonomy existed.
    pub(super) async fn takes_new_work(
        &self,
        task: &Task,
        agent: &Agent,
        session: &Session,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let one = [(agent.clone(), session.clone())];
        Ok(self.take_new_work(task, &one, now).await?[0])
    }

    /// [`Self::takes_new_work`] for each of `sessions`, in order: [`capacity::over_limit`]
    /// on their [`Self::headrooms`].
    pub(super) async fn take_new_work(
        &self,
        task: &Task,
        sessions: &[(Agent, Session)],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<bool>> {
        let headroom = self.headrooms(sessions, now).await?;
        let model_holds = self.model_limit_holds(task, sessions, now).await?;
        let limit = if headroom.iter().any(Option::is_some) {
            Some(self.limit_percent(task).await?)
        } else {
            None
        };
        Ok(headroom
            .into_iter()
            .zip(model_holds)
            .map(|(h, held)| !held && limit.is_none_or(|limit| !capacity::over_limit(h, limit)))
            .collect())
    }

    /// A model-weekly stop only excludes work whose configured model belongs to the stopped
    /// family. Other hard stop windows remain account-wide, independent of percentage
    /// snapshots. We resolve the project model once per agent family and only read this
    /// session's stops, so an unrelated session on the same account cannot inherit a stop.
    async fn model_limit_holds(
        &self,
        task: &Task,
        sessions: &[(Agent, Session)],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<bool>> {
        let mut out = Vec::with_capacity(sessions.len());
        for (agent, session) in sessions {
            let model =
                crate::service::settings::planning_model(&*self.store, task.project_id, agent)
                    .await?;
            let waits = self.store.limit_waits_for_session(session.id).await?;
            out.push(waits.iter().any(|wait| {
                wait.cooldown_until > now
                    && crate::service::autonomy::limits::stop_applies_to_model(
                        &wait.stop,
                        model.as_deref(),
                    )
            }));
        }
        Ok(out)
    }

    /// Whether the pending new-task wake `row` still waits for the session woken first: a
    /// new-task wake for its task was sent since the task was announced (`row.at`), and
    /// [`RESERVATION`] has not passed since then. With nobody woken at once (every session
    /// busy), whoever is free first is sent it and the rest wait out the same window, counted
    /// from the announcement. A first wake that was logged sent but not delivered still holds
    /// the others for that window: a bounded delay.
    pub(super) async fn staggered(
        &self,
        row: &PendingWake,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        if row.trigger != WakeTrigger::NewTask || now >= row.at + RESERVATION {
            return Ok(false);
        }
        let sent = AttemptQuery {
            kind: WakeKind::Wake,
            outcome: WakeOutcome::Sent,
            session: None,
            task: row.task,
            from_agent: None,
            triggers: Some(vec![WakeTrigger::NewTask]),
            since: row.at,
            per_prompt: false,
        };
        Ok(self.store.count_wake_attempts(&sent).await? > 0)
    }

    /// The subscription headroom of `session`'s harness account ([`Self::headrooms`]).
    pub async fn session_headroom(
        &self,
        agent: &Agent,
        session: &Session,
    ) -> StoreResult<Option<capacity::Headroom>> {
        let one = [(agent.clone(), session.clone())];
        Ok(self.headrooms(&one, self.clock.now()).await?[0])
    }

    /// `work.autonomy_limit_percent` of `task`'s project.
    pub(super) async fn limit_percent(&self, task: &Task) -> StoreResult<u32> {
        Ok(
            crate::service::settings::effective(&*self.store, Some(task.project_id))
                .await?
                .autonomy()
                .limit_percent,
        )
    }

    /// The subscription headroom ([`capacity::headroom_of`]) of each of `sessions`' harness
    /// accounts, in order, with one read of their billing and of their accounts, and one of
    /// the account limits per host. `None` for an API-key session, one whose account is
    /// unknown (no account of its own and not exactly one of its harness on its machine),
    /// and one without a usable reading.
    pub(super) async fn headrooms(
        &self,
        sessions: &[(Agent, Session)],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<Option<capacity::Headroom>>> {
        use crate::domain::Billing;
        let mut out = vec![None; sessions.len()];
        if sessions.is_empty() {
            return Ok(out);
        }
        let ids: Vec<SessionId> = sessions.iter().map(|(_, s)| s.id).collect();
        let billing: HashMap<_, _> = self
            .store
            .session_billing(&ids)
            .await?
            .into_iter()
            .collect();
        let judged: Vec<SessionId> = ids
            .into_iter()
            .filter(|id| billing.get(id) != Some(&Billing::Api))
            .collect();
        if judged.is_empty() {
            return Ok(out);
        }
        let accounts: HashMap<_, _> = self
            .store
            .session_accounts(&judged)
            .await?
            .into_iter()
            .collect();
        let mut limits_by_host = HashMap::new();
        for (i, (agent, session)) in sessions.iter().enumerate() {
            if !judged.contains(&session.id) {
                continue;
            }
            if !limits_by_host.contains_key(&agent.host) {
                let rows = self.store.account_limits(Some(&agent.host)).await?;
                limits_by_host.insert(agent.host.clone(), rows);
            }
            let rows = &limits_by_host[&agent.host];
            let key = match accounts.get(&session.id) {
                Some(k) => k.clone(),
                None => {
                    // The only account of its harness seen on the machine, else none to judge.
                    let mut keys: Vec<_> = rows
                        .iter()
                        .filter(|l| l.key.harness == agent.harness)
                        .map(|l| l.key.clone())
                        .collect();
                    keys.sort();
                    keys.dedup();
                    match keys.as_slice() {
                        [only] => only.clone(),
                        _ => continue,
                    }
                }
            };
            let mine: Vec<_> = rows.iter().filter(|l| l.key == key).cloned().collect();
            out[i] = capacity::headroom_of(&mine, now);
        }
        Ok(out)
    }

    /// A peer's direct message (`send_message` to an agent or one of its sessions): wakes
    /// one idle session of `recipient` (`PeerMessage`, as [`Self::wake_agent`], a busy one
    /// later) only within the peer guards. The poster's chain of requests must be within the
    /// depth limit, and the peer budgets hold, counted together with peers' task posts: a
    /// session takes at most 6 peer wakes an hour and one agent at most 3 wakes an hour of
    /// another, so two agents messaging each other cannot keep waking each other. A refused
    /// wake is logged `skipped` with why; the message is delivered either way.
    ///
    /// A message addressed to one `session` wakes that session only (no other session of
    /// the agent can read it): now if it is idle, else when its turn ends.
    pub async fn peer_message(
        &self,
        recipient: AgentId,
        session: Option<SessionId>,
        poster: AgentId,
        poster_session: SessionId,
    ) -> StoreResult<Option<SessionId>> {
        let recipient = survivor(&*self.store, recipient).await?;
        let poster = survivor(&*self.store, poster).await?;
        if recipient == poster {
            return Ok(None);
        }
        let origin = held_origin(&*self.store, poster, poster_session).await?;
        let lineage = guards::lineage_of(origin.as_ref());
        let mut projects = vec![
            self.store
                .get_agent(recipient)
                .await?
                .and_then(|agent| agent.project_id),
        ];
        if let Some(session) = session {
            projects.push(self.project_for_session(session).await?);
        }
        let _routing = self.lock_projects(projects).await?;
        let now = self.clock.now();
        let refusal = if lineage.depth > self.max_depth {
            Some(GuardError::DepthLimit(self.max_depth).to_string())
        } else {
            self.peer_pair_spent_with(recipient, poster, now, 0).await?
        };
        if let Some(detail) = refusal {
            self.log(Attempt {
                trigger: WakeTrigger::PeerMessage,
                task: None,
                session: None,
                from: Some(poster),
                outcome: WakeOutcome::Skipped,
                detail: Some(detail),
                at: now,
            })
            .await?;
            return Ok(None);
        }
        let intent = match session {
            Some(s) => super::decide::WakeIntent::gate(WakeTrigger::PeerMessage, None, Some(s)),
            None => super::decide::WakeIntent {
                target: super::decide::Target::Agent(recipient),
                task: None,
                trigger: WakeTrigger::PeerMessage,
                priority: None,
                origin: super::decide::Origin::Peer,
                expires_at: None,
                stable_id: None,
                text: None,
                idle_before: None,
            },
        };
        self.submit_locked_inbox_intent(intent, None, Some(poster))
            .await
    }

    /// Wakes `session` itself, with no task, to read its inbox: mail addressed to that
    /// session, which only it can read. Idle and within its caps: woken now. Otherwise a
    /// steerable busy turn is steered (for human mail), else the wake waits as a taskless
    /// pending wake sent when its turn ends (or its caps allow). Paused wake-ups and quiet
    /// hours refuse it, logged `skipped`.
    pub async fn wake_session(
        &self,
        session: SessionId,
        trigger: WakeTrigger,
    ) -> StoreResult<Option<SessionId>> {
        self.wake_session_stable(session, trigger, None).await
    }

    /// Sends a session wake with a durable delivery id, so a retry after an uncertain store
    /// write can be deduplicated by the bridge.
    pub async fn wake_session_stable(
        &self,
        session: SessionId,
        trigger: WakeTrigger,
        stable_id: Option<String>,
    ) -> StoreResult<Option<SessionId>> {
        let mut intent = super::decide::WakeIntent::gate(trigger, None, Some(session));
        intent.stable_id = stable_id;
        match self
            .submit_intent(intent, None, None, None, &super::RouteOpts::default())
            .await?
        {
            super::SubmitOutcome::Session(sent) => Ok(sent),
            _ => Ok(None),
        }
    }

    /// `wake_session` once the routing lock is held, for a wake `from` a peer (then the
    /// session must also be within its per-session peer budget, else it is `skipped`) or not.
    pub(super) async fn wake_session_locked(
        &self,
        session: SessionId,
        trigger: WakeTrigger,
        from: Option<AgentId>,
        now: OffsetDateTime,
        stable_id: Option<&str>,
    ) -> StoreResult<Option<SessionId>> {
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(None);
        };
        if self.paused(trigger, None, Some(session), from, now).await? {
            return Ok(None);
        }
        let home = self
            .store
            .get_agent(s.agent_id)
            .await?
            .and_then(|a| a.project_id);
        if self
            .quiet(home, trigger, None, Some(session), from, now)
            .await?
        {
            return Ok(None);
        }
        if from.is_some()
            && let Some(detail) = self.peer_session_spent(session, now).await?
        {
            self.log(Attempt {
                trigger,
                task: None,
                session: Some(session),
                from,
                outcome: WakeOutcome::Skipped,
                detail: Some(detail),
                at: now,
            })
            .await?;
            return Ok(None);
        }
        let live_since = now - self.presence_stale;
        if session_busy(&s, now, live_since) {
            let why = match self.steer_agent(session, trigger, now).await? {
                SteerResult::Sent => return Ok(Some(session)),
                SteerResult::Capped(why) => why,
                SteerResult::Reserved | SteerResult::NotSteerable => DEFERRED_BUSY,
            };
            if trigger != WakeTrigger::LimitResetContinue {
                self.defer_inbox(session, trigger, from, why, now).await?;
            }
            return Ok(None);
        }
        if let Some(why) = self.unwakeable(session, now).await? {
            // Generic wakes wait for the next turn end; a durable limit continuation retries
            // from its own row so cancellation and delivery keep the same stop identity.
            if trigger != WakeTrigger::LimitResetContinue {
                self.defer_inbox(session, trigger, from, why, now).await?;
            }
            return Ok(None);
        }
        if let Some(why) = self.session_cap(session, trigger, now).await? {
            if trigger != WakeTrigger::LimitResetContinue {
                self.defer_inbox(session, trigger, from, why, now).await?;
            }
            return Ok(None);
        }
        let reservation = self.reservation(session, None, now, false);
        if !self.store.reserve_session(&reservation).await? {
            if trigger != WakeTrigger::LimitResetContinue {
                self.defer_inbox(session, trigger, from, DEFERRED_BUSY, now)
                    .await?;
            }
            return Ok(None);
        }
        self.log(Attempt {
            trigger,
            task: None,
            session: Some(session),
            from,
            outcome: WakeOutcome::Sent,
            detail: None,
            at: now,
        })
        .await?;
        self.store.drop_pending_wake(session, None).await?;
        self.request_wake_stable(session, None, trigger, false, stable_id)
            .await;
        Ok(Some(session))
    }
}

pub(super) fn claimant(agent: &Agent, session: &Session) -> Claimant {
    Claimant {
        agent: agent.id,
        session: session.id,
        token: session.token_id,
        project: agent.project_id,
        harness: agent.harness.clone(),
        host: agent.host.clone(),
    }
}
