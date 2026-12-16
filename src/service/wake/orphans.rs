//! Work that must never be dropped on the floor (autonomy "never gives up"):
//!
//! - **Adoption.** A task whose holding session ended (gone, or no heartbeat within
//!   `presence_stale`) while its agent (the same project, host and harness) has a live session
//!   moves to that session: wakes about it reach it, its `whoami` and the SessionStart resume
//!   list it, and its deferred wakes move with it. Ownership by the agent is unchanged. The
//!   move is noted in the task's thread (a system note, not a new history kind, so replicas
//!   that parse history strictly keep reading it).
//! - **Stuck turns.** A live session whose turn has read `busy` for longer than twice its
//!   project's `work.stall_minutes`, with no tool call in that time, lost its turn end (an interrupted
//!   turn fires no Stop hook, and the bridge keeps repeating the last report). It counts as
//!   idle again, so the wakes deferred behind it go out.
//! - **Still needed.** A deferred GitHub wake is sent only while what it reports still holds.

use time::{Duration, OffsetDateTime};

use crate::domain::{
    Actor, Address, FindingState, Importance, MessageId, MessageKind, PrState, SessionId, Task,
    TaskId, TurnState, WakeChannel, WakeTrigger,
};
use crate::store::{OrphanAdoption, PendingWake, StoreResult};

use super::{HELD, WakeService};

impl WakeService {
    /// `task` as it stands after adopting it, when its owner session ended and its agent has a
    /// live session (the newest heartbeat, one with a wake channel first), or when a racing
    /// caller adopted it first; `None` when its owner did not change (the owner is live, the
    /// task is not held, or the agent has no live session).
    pub async fn adopt_task(&self, task: &Task) -> StoreResult<Option<Task>> {
        let (Some(from), Some(agent)) = (task.owner_session_id, task.owner_agent_id) else {
            return Ok(None);
        };
        if !HELD.contains(&task.status) {
            return Ok(None);
        }
        let now = self.clock.now();
        let live_since = now - self.presence_stale;
        if self
            .store
            .get_session(from)
            .await?
            .is_some_and(|s| s.last_heartbeat_at >= live_since)
        {
            return Ok(None);
        }
        let mut live: Vec<_> = self
            .store
            .list_live_sessions(live_since)
            .await?
            .into_iter()
            .filter(|(a, _)| a.id == agent)
            .map(|(_, s)| s)
            .collect();
        live.sort_by_key(|s| {
            (
                s.wake_channel == WakeChannel::None,
                std::cmp::Reverse(s.last_heartbeat_at),
            )
        });
        let Some(to) = live.first() else {
            return Ok(None);
        };
        self.adopt(from, to.id, now).await?;
        // Moved by this call or by a racing one (a heartbeat, another wake): route by the
        // owner it has now.
        Ok(self
            .store
            .get_task(task.id)
            .await?
            .filter(|t| t.owner_session_id != task.owner_session_id))
    }

    /// Adopts for live `session` every task its agent holds through a session that ended:
    /// called when the session asks for its held tasks (`whoami`, a heartbeat, the resume).
    /// Returns the tasks moved.
    pub async fn adopt_orphans(&self, session: SessionId) -> StoreResult<Vec<TaskId>> {
        let Some(me) = self.store.get_session(session).await? else {
            return Ok(Vec::new());
        };
        let now = self.clock.now();
        let live_since = now - self.presence_stale;
        let mut ended: Vec<SessionId> = Vec::new();
        for t in self
            .store
            .list_tasks(&crate::store::TaskFilter {
                owner: Some(me.agent_id),
                ..crate::store::TaskFilter::default()
            })
            .await?
        {
            let Some(owner) = t.owner_session_id.filter(|o| *o != session) else {
                continue;
            };
            if !HELD.contains(&t.status) || ended.contains(&owner) {
                continue;
            }
            let live = self
                .store
                .get_session(owner)
                .await?
                .is_some_and(|s| s.last_heartbeat_at >= live_since);
            if !live {
                ended.push(owner);
            }
        }
        let mut moved = Vec::new();
        for from in ended {
            moved.extend(self.adopt(from, session, now).await?);
        }
        Ok(moved)
    }

    /// One guarded move of `from`'s held tasks to `to`, with a note in each task's thread.
    async fn adopt(
        &self,
        from: SessionId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<TaskId>> {
        let moved = self
            .store
            .adopt_orphaned(&OrphanAdoption {
                from,
                to,
                live_since: now - self.presence_stale,
                now,
            })
            .await?;
        for id in &moved {
            let Some(task) = self.store.get_task(*id).await? else {
                continue;
            };
            let note = crate::domain::Message {
                id: MessageId::new(),
                project_id: Some(task.project_id),
                from: Actor::Human,
                to: Address::Task(task.id),
                subject: Some("Session adopted".into()),
                body: format!(
                    "Adopted: session {} that held this task ended, so it moved to the agent's \
                     live session {}. Wakes about it go there now.",
                    short_session(from),
                    short_session(to)
                ),
                importance: Importance::Normal,
                task_id: Some(task.id),
                reply_to: None,
                created_at: now,
                kind: MessageKind::System,
                options: Vec::new(),
            };
            let note = self.store.insert_message(&note, None).await?;
            self.emit(crate::events::Event::MessageCreated {
                id: note.id,
                to: note.to,
                project_id: note.project_id,
            })
            .await;
        }
        Ok(moved)
    }

    /// Reports idle every live session whose turn has read `busy` for longer than twice its
    /// project's `work.stall_minutes` with no tool call in that time (hooks report every
    /// harness tool use, not only Axle's): its turn end was lost. One tool call running that
    /// long looks the same; the margin makes that rare.
    /// Its deferred wakes go out and queued work is placed, as on any idle report. Returns
    /// the sessions released.
    pub async fn release_stuck_turns(&self) -> StoreResult<Vec<SessionId>> {
        let now = self.clock.now();
        let stuck: Vec<_> = self
            .store
            .list_live_sessions(now - self.presence_stale)
            .await?
            .into_iter()
            .filter(|(_, s)| s.turn_state == TurnState::Busy)
            .collect();
        if stuck.is_empty() {
            return Ok(Vec::new());
        }
        let all = crate::service::settings::all_effective(&*self.store).await?;
        let mut released = Vec::new();
        for (agent, s) in stuck {
            let stall = Duration::minutes(2 * all.get(agent.project_id).stall_minutes());
            let quiet_since = now - stall;
            if s.turn_state_at.is_none_or(|at| at > quiet_since)
                || s.last_tool_call_at > quiet_since
            {
                continue;
            }
            // Guarded: a tool call or a new turn since the read keeps it busy. Its report time
            // becomes the server's now, so the bridge's repeat of the old busy report is
            // refused and the harness's next real report wins.
            if self
                .store
                .release_stuck_turn(s.id, quiet_since, now)
                .await?
            {
                released.push(s.id);
            }
        }
        // As on an idle report: the deferred wakes go once the settle has passed (the ticker
        // sends them), and queued work is placed.
        if !released.is_empty() {
            self.place_queued().await?;
        }
        Ok(released)
    }

    /// Whether the deferred `row` about `task` still reports something true, so it is worth
    /// sending: review feedback on a PR that is still open, unless all of it is known to be
    /// settled (every review finding recorded on the PR answered or outdated, after the row;
    /// the newest review comment Axle saw is one of them; no standing change request); CI
    /// that is still failing; a conflict not known to be gone. Every other trigger stands while
    /// the task is held. A human's row is never replaced by one of these (see `defer`), so
    /// dropping one loses no wake the human caused.
    pub(super) async fn still_needed(&self, row: &PendingWake, task: &Task) -> StoreResult<bool> {
        if !matches!(
            row.trigger,
            WakeTrigger::ReviewActivity | WakeTrigger::CiFailing | WakeTrigger::PrConflict
        ) {
            return Ok(true);
        }
        let Some(pr) = self.store.task_pr(task.id).await? else {
            return Ok(true);
        };
        if pr.state != PrState::Open {
            return Ok(false);
        }
        Ok(match row.trigger {
            WakeTrigger::CiFailing => pr.ci_state == crate::domain::CiState::Failing,
            WakeTrigger::PrConflict => pr.mergeable.as_deref().is_none_or(|m| m == "dirty"),
            // A person's comment is no finding: newer than the last finding, it keeps the row.
            _ => {
                let findings: Vec<_> = self
                    .store
                    .review_findings(task.id)
                    .await?
                    .into_iter()
                    .filter(|f| Some(f.number) == pr.number)
                    .collect();
                let settled = !findings.is_empty()
                    && findings.iter().all(|f| f.state != FindingState::Open)
                    && findings.iter().map(|f| f.updated_at).max() > Some(row.at)
                    && findings.iter().map(|f| f.comment_id).max()
                        >= Some(pr.review_comment_cursor)
                    && pr.review_state != crate::domain::ReviewState::ChangesRequested;
                !settled
            }
        })
    }
}

/// A session's short id for a thread note.
fn short_session(id: SessionId) -> String {
    let full = id.to_string();
    full[full.len() - 8..].to_string()
}
