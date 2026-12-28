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

/// How long a busy turn may go without its own report (the bridge repeats the turn file every
/// 30 s) before it is released despite subagent tool calls.
pub const OWN_TURN_QUIET: Duration = Duration::minutes(15);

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
        let tasks = self
            .store
            .list_tasks(&crate::store::TaskFilter {
                owner: Some(me.agent_id),
                ..crate::store::TaskFilter::default()
            })
            .await?;
        self.adopt_orphans_among(session, &tasks).await
    }

    /// [`Self::adopt_orphans`] over `tasks`, the tasks of `session`'s agent the caller already
    /// read: no store call at all unless one of them is held through another session.
    pub async fn adopt_orphans_among(
        &self,
        session: SessionId,
        tasks: &[Task],
    ) -> StoreResult<Vec<TaskId>> {
        let now = self.clock.now();
        let live_since = now - self.presence_stale;
        let mut ended: Vec<SessionId> = Vec::new();
        for t in tasks {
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
    /// long looks the same; the margin makes that rare. Subagents' tool calls count there, so
    /// a second rule also releases a turn whose own report (the bridge repeats it every 30 s)
    /// and state are older than [`OWN_TURN_QUIET`], unless a foreground subagent runs.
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
            let own_quiet_since = now - OWN_TURN_QUIET;
            // The own-turn report time and delegations are checked by the guarded write.
            let Some(at) = s.turn_state_at else { continue };
            if at > own_quiet_since && (at > quiet_since || s.last_tool_call_at > quiet_since) {
                continue;
            }
            // Guarded: a tool call or a new turn since the read keeps it busy. Its report time
            // becomes the server's now, so the bridge's repeat of the old busy report is
            // refused and the harness's next real report wins.
            if self
                .store
                .release_stuck_turn(s.id, quiet_since, own_quiet_since, now)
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
    /// sending. Only a GitHub row ([`droppable`]) can be stale, and only once every reason it
    /// may carry is gone on every open PR of the task's stack (a wake can be about any of
    /// them): CI failing, a conflict not known to be gone, and for a review row, review
    /// feedback not known to be settled (every finding recorded on that PR answered or
    /// outdated after the row, the newest review comment Axle saw one of them, no standing
    /// change request). `defer` keeps the reasons: a GitHub trigger never replaces another
    /// kind, and CI or a conflict never replaces review feedback. A task whose PRs are all
    /// merged or closed needs none of them.
    pub(super) async fn still_needed(&self, row: &PendingWake, task: &Task) -> StoreResult<bool> {
        if !droppable(row.trigger) {
            return Ok(true);
        }
        let prs = self.store.task_prs(&[task.id]).await?;
        if prs.is_empty() {
            return Ok(true);
        }
        let findings = if row.trigger == WakeTrigger::ReviewActivity {
            self.store.review_findings(task.id).await?
        } else {
            Vec::new()
        };
        for pr in prs.iter().filter(|p| p.state == PrState::Open) {
            // A conflict wake was sent at a `dirty` reading; an unread one counts only for a
            // conflict row itself.
            let conflict = match pr.mergeable.as_deref() {
                None => row.trigger == WakeTrigger::PrConflict,
                Some(m) => m == "dirty",
            };
            if pr.ci_state == crate::domain::CiState::Failing || conflict {
                return Ok(true);
            }
            if row.trigger != WakeTrigger::ReviewActivity {
                continue;
            }
            // A person's comment is no finding: newer than the last finding, it keeps the row.
            let mine: Vec<_> = findings
                .iter()
                .filter(|f| Some(f.number) == pr.number)
                .collect();
            let settled = !mine.is_empty()
                && mine.iter().all(|f| f.state != FindingState::Open)
                && mine.iter().map(|f| f.updated_at).max() > Some(row.at)
                && mine.iter().map(|f| f.comment_id).max() >= Some(pr.review_comment_cursor)
                && pr.review_state != crate::domain::ReviewState::ChangesRequested;
            if !settled {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// A trigger whose deferred wake is dropped once what it reports is gone (`still_needed`).
pub(super) fn droppable(t: WakeTrigger) -> bool {
    matches!(
        t,
        WakeTrigger::ReviewActivity
            | WakeTrigger::CiFailing
            | WakeTrigger::BlockedClean
            | WakeTrigger::PrConflict
    )
}

/// Whether a deferred wake for `new` must leave the pending row of `old` (same session and
/// task) as it is, so the row keeps every reason it was deferred for: the human's wake is
/// never replaced by one they did not cause, a GitHub wake never replaces another kind, and
/// CI or a conflict never replaces review feedback.
pub(super) fn keeps(old: WakeTrigger, new: WakeTrigger) -> bool {
    (super::human_trigger(old) && !super::human_trigger(new))
        || (droppable(new) && !droppable(old))
        || (old == WakeTrigger::ReviewActivity && droppable(new) && new != old)
}

/// A session's short id for a thread note.
fn short_session(id: SessionId) -> String {
    let full = id.to_string();
    full[full.len() - 8..].to_string()
}
