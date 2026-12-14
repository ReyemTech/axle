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

/// The triggers the router wakes a session with for the human's direct mail.
const HUMAN_MAIL_TRIGGERS: [WakeTrigger; 2] = [WakeTrigger::DirectMessage, WakeTrigger::HumanReply];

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
    /// How many of those would wake it but are held for now (wake-ups paused, quiet hours,
    /// peer mail while the session is busy): the watcher reconciles again later, since the
    /// router will not resend a wake it already routed.
    pub held: u32,
    /// The newest message considered, whether or not it wakes: the watcher's next cursor
    /// once it has printed. The caller's own cursor when nothing newer was found.
    pub cursor: Option<MessageId>,
}

/// The time a UUIDv7 id was made at, or `None` for an id of another version (which then
/// limits nothing).
fn v7_time(id: MessageId) -> Option<OffsetDateTime> {
    let (secs, nanos) = id.as_uuid().get_timestamp()?.to_unix();
    let nanos = i128::from(secs) * 1_000_000_000 + i128::from(nanos);
    OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()
}

impl WakeService {
    /// Whether direct mail to `session` (its agent or the session itself) that is neither
    /// delivered nor acked and newer than `after` would wake the session now, by the same
    /// rules the router applies when the mail is sent. It reads only; nothing is logged.
    /// An `after` that is no message's id is read as a time (its UUIDv7 timestamp): mail
    /// created at or after it counts.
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
        // An `after` that names no message (one made up from a time, as a bridge does after
        // an in-place switch, or one since purged) counts by its UUIDv7 time instead.
        let since = match after {
            Some(a) if self.store.get_message(a).await?.is_none() => Some(v7_time(a)),
            _ => None,
        };
        let mut mail = self
            .store
            .undelivered_direct_mail(
                Recipient::Agent {
                    agent: s.agent_id,
                    session,
                },
                if since.is_some() { None } else { after },
            )
            .await?;
        // A made-up id sorts before every message of its millisecond, so mail created in
        // that millisecond counts.
        if let Some(since) = since {
            mail.retain(|m| since.is_none_or(|t| m.created_at >= t));
        }
        let cursor = mail.last().map(|m| m.id).or(after);
        let newer = u32::try_from(mail.len()).unwrap_or(u32::MAX);
        let none = PendingMail {
            wake: false,
            count: 0,
            newer,
            held: 0,
            cursor,
        };
        // The session caps are not applied to mail the router already routed: this replaces a
        // wake it already counted against them (the one lost in the gap), so they would refuse
        // exactly the case it exists for. Never-routed peer mail is a new wake and passes them
        // (see `mail_trigger`); the human's mail is exempt from them.
        if mail.is_empty() {
            return Ok(none);
        }
        if self.store.server_settings().await?.wake_paused {
            return Ok(PendingMail {
                held: newer,
                ..none
            });
        }
        let busy = s.turn_state == TurnState::Busy;
        let home = self
            .store
            .get_agent(recipient)
            .await?
            .and_then(|a| a.project_id);
        let mut count = 0;
        let mut held = 0;
        for m in &mail {
            let Some(trigger) = self.mail_trigger(m, recipient, session, now).await? else {
                continue;
            };
            // Peer mail waits for the turn to end; it never steers.
            if busy && !super::human_trigger(trigger) {
                held += 1;
                continue;
            }
            if self.quiet_hours_hold(home, trigger).await? {
                held += 1;
                continue;
            }
            count += 1;
        }
        Ok(if count == 0 {
            PendingMail { held, ..none }
        } else {
            PendingMail {
                wake: true,
                count,
                newer,
                held,
                cursor,
            }
        })
    }

    /// The trigger `m` would have woken `session` with, or `None` when the router would not
    /// wake this session for it (project or thread mail, the agent's own mail, a peer over
    /// its guards, agent mail the router gave another session).
    ///
    /// Recovery is told apart from admission. A message the router already routed to this
    /// session (a `sent` row of its trigger, from its poster, at or after the message) is a
    /// wake whose event was lost: it is recovered without the peer guards, which that very
    /// row may now exhaust. The row is matched by session, poster, trigger and time, since
    /// the wake log names no message: a later routed message from the same sender also
    /// counts, which can only add to a wake that row already justifies.
    ///
    /// - Session mail only this session can read. Without a row, a human's is admitted as
    ///   the router would, and a peer's must pass the guards (depth, pair and session
    ///   budgets).
    /// - Agent mail the router wakes one of the agent's sessions for, which this one is not
    ///   to second-guess: it is recovered only with a row for this session. Agent mail never
    ///   routed to any session is left to the router's deferred and pending wakes.
    async fn mail_trigger(
        &self,
        m: &crate::domain::Message,
        recipient: crate::domain::AgentId,
        session: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<WakeTrigger>> {
        let to_agent = match m.to {
            Address::Agent(_) => true,
            Address::Session(_) => false,
            Address::Project(_) | Address::Task(_) | Address::Human => return Ok(None),
        };
        match m.from {
            Actor::Human => {
                let trigger = if m.reply_to.is_some() {
                    WakeTrigger::HumanReply
                } else {
                    WakeTrigger::DirectMessage
                };
                if to_agent
                    && !self
                        .routed(session, None, HUMAN_MAIL_TRIGGERS.to_vec(), m.created_at)
                        .await?
                {
                    return Ok(None);
                }
                Ok(Some(trigger))
            }
            Actor::Agent(poster, poster_session) => {
                let poster = survivor(&*self.store, poster).await?;
                if poster == recipient {
                    return Ok(None);
                }
                if self
                    .routed(
                        session,
                        Some(poster),
                        vec![WakeTrigger::PeerMessage],
                        m.created_at,
                    )
                    .await?
                {
                    return Ok(Some(WakeTrigger::PeerMessage));
                }
                if to_agent {
                    return Ok(None);
                }
                let origin = held_origin(&*self.store, poster, poster_session).await?;
                if guards::lineage_of(origin.as_ref()).depth > self.max_depth
                    || self
                        .peer_pair_spent_with(recipient, poster, now, 0)
                        .await?
                        .is_some()
                    || self.peer_session_spent(session, now).await?.is_some()
                    // Never routed, so admitting it is a new wake: the session caps apply.
                    // The human's mail is exempt from them, as in the router.
                    || self.session_cap(session, WakeTrigger::PeerMessage, now)
                        .await?
                        .is_some()
                {
                    return Ok(None);
                }
                Ok(Some(WakeTrigger::PeerMessage))
            }
        }
    }

    /// Whether the router sent `session` a wake for one of `triggers` (from `poster` when
    /// given) at or after `since` (the message's creation).
    async fn routed(
        &self,
        session: SessionId,
        poster: Option<crate::domain::AgentId>,
        triggers: Vec<WakeTrigger>,
        since: OffsetDateTime,
    ) -> StoreResult<bool> {
        Ok(self
            .store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: Some(session),
                task: None,
                from_agent: poster,
                triggers: Some(triggers),
                since,
                per_prompt: false,
            })
            .await?
            > 0)
    }
}
