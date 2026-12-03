//! What an `axl watch` reconciles from after a gap in its event stream (harness adapters
//! design, "Receiver lease"). A `WakeRequested` lost in the gap is gone (the router dropped
//! its pending wake when it published), so the watcher asks the server whether direct mail
//! sent since its cursor would wake the session now. The answer applies the router's rules,
//! so they stay in this service: paused wake-ups, quiet hours, the peer
//! guards, project-wide mail waking nobody, and peer mail never pushed into a busy turn.

use time::OffsetDateTime;

use crate::domain::{
    Actor, Address, MessageId, SessionId, TurnState, WakeKind, WakeOutcome, WakeTrigger,
};
use crate::store::{AttemptQuery, Recipient, StoreError, StoreResult};

use super::{WakeService, guards, held_origin, survivor};

/// The answer to a watcher's reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMail {
    /// Whether the session should be woken now for mail since the cursor.
    pub wake: bool,
    /// How many messages since the cursor would wake it (0 when `wake` is false).
    pub count: u32,
    /// How many undelivered direct messages are newer than the cursor, whatever the rules
    /// say: 0 means a mail wake from the stream has nothing left to announce.
    pub newer: u32,
    /// The newest message considered, whether or not it wakes: the watcher's next cursor
    /// once it has printed. The caller's own cursor when nothing newer was found.
    pub cursor: Option<MessageId>,
}

impl WakeService {
    /// Whether direct mail to `session` (its agent or the session itself) that is neither
    /// delivered nor acked and newer than `after` would wake the session now, by the same
    /// rules the router applies when the mail is sent. It reads only; nothing is logged.
    /// Project-wide and task-thread mail are never considered: project mail wakes nobody,
    /// and task wakes are not mail (they come back with the next hook or nudge).
    pub async fn receiver_pending(
        &self,
        session: SessionId,
        after: Option<MessageId>,
    ) -> StoreResult<PendingMail> {
        let Some(s) = self.store.get_session(session).await? else {
            return Err(StoreError::NotFound("session"));
        };
        let now = self.clock.now();
        let recipient = survivor(&*self.store, s.agent_id).await?;
        let mail = self
            .store
            .undelivered_direct_mail(
                Recipient::Agent {
                    agent: s.agent_id,
                    session,
                },
                after,
            )
            .await?;
        let cursor = mail.last().map(|m| m.id).or(after);
        let newer = u32::try_from(mail.len()).unwrap_or(u32::MAX);
        let none = PendingMail {
            wake: false,
            count: 0,
            newer,
            cursor,
        };
        // The session caps are not applied: this replaces a wake the router already counted
        // against them (the one lost in the gap), so they would refuse exactly the case it
        // exists for. Mail the caps deferred comes back as the deferred wake, at least once.
        if mail.is_empty() || self.store.server_settings().await?.wake_paused {
            return Ok(none);
        }
        let busy = s.turn_state == TurnState::Busy;
        let home = self
            .store
            .get_agent(recipient)
            .await?
            .and_then(|a| a.project_id);
        let mut count = 0;
        for m in &mail {
            let Some(trigger) = self.mail_trigger(m, recipient, session, now).await? else {
                continue;
            };
            // Peer mail waits for the turn to end; it never steers.
            if busy && !super::human_trigger(trigger) {
                continue;
            }
            if self.quiet_hours_hold(home, trigger).await? {
                continue;
            }
            count += 1;
        }
        Ok(if count == 0 {
            none
        } else {
            PendingMail {
                wake: true,
                count,
                newer,
                cursor,
            }
        })
    }

    /// The trigger `m` would have woken `session` with, or `None` when the router would not
    /// wake for it (project or thread mail, the agent's own mail, a peer over its guards).
    ///
    /// Recovery is told apart from admission. A peer message the router already routed to
    /// this session (a `sent` `PeerMessage` row from its poster at or after the message) is a
    /// wake whose event was lost: it is recovered without the peer guards, which that very
    /// row may now exhaust. A peer message with no such row is a new admission and must pass
    /// the guards (depth, pair and session budgets) as the router would. The row is matched
    /// by session, poster, trigger and time, since the wake log names no message: a later
    /// routed message from the same poster also counts, which can only add to a wake that
    /// row already justifies.
    async fn mail_trigger(
        &self,
        m: &crate::domain::Message,
        recipient: crate::domain::AgentId,
        session: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<WakeTrigger>> {
        if !matches!(m.to, Address::Agent(_) | Address::Session(_)) {
            return Ok(None);
        }
        match m.from {
            Actor::Human => Ok(Some(if m.reply_to.is_some() {
                WakeTrigger::HumanReply
            } else {
                WakeTrigger::DirectMessage
            })),
            Actor::Agent(poster, poster_session) => {
                let poster = survivor(&*self.store, poster).await?;
                if poster == recipient {
                    return Ok(None);
                }
                if self.routed(session, poster, m.created_at).await? {
                    return Ok(Some(WakeTrigger::PeerMessage));
                }
                let origin = held_origin(&*self.store, poster, poster_session).await?;
                if guards::lineage_of(origin.as_ref()).depth > self.max_depth
                    || self
                        .peer_pair_spent_with(recipient, poster, now, 0)
                        .await?
                        .is_some()
                    || self.peer_session_spent(session, now).await?.is_some()
                {
                    return Ok(None);
                }
                Ok(Some(WakeTrigger::PeerMessage))
            }
        }
    }

    /// Whether the router sent `session` a `PeerMessage` wake from `poster` at or after
    /// `since` (the message's creation).
    async fn routed(
        &self,
        session: SessionId,
        poster: crate::domain::AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<bool> {
        Ok(self
            .store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: Some(session),
                task: None,
                from_agent: Some(poster),
                triggers: Some(vec![WakeTrigger::PeerMessage]),
                since,
                per_prompt: false,
            })
            .await?
            > 0)
    }
}
