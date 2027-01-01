//! Fruitless claim rounds: a task agents keep claiming and giving back without doing any
//! work (`work.fruitless_release_limit`). Pure: the router reads the events and passes them
//! in, newest first.

use time::OffsetDateTime;

use crate::domain::{Actor, SessionId, TaskEvent, TaskEventKind};

/// What a task's recent history says about its fruitless rounds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tally {
    /// Rounds that ended in a release (or a lease that lapsed) with no progress between.
    pub cycles: u32,
    /// When the oldest counted round ended: a human message newer than this resets the count.
    pub oldest: Option<OffsetDateTime>,
    /// The newest counted release's note (agent text).
    pub last_note: Option<String>,
    /// A progress or reset event (or `since`) ended the count; otherwise the events ran out.
    pub settled: bool,
}

/// Counts fruitless rounds in `events` (newest first), stopping at the first progress or
/// reset event, or at the first event at or before `since` (a human message). `lapsed`: the
/// task arrives `claimed` or `planning` with its lease run out, which is one more round.
pub fn tally(events: &[TaskEvent], lapsed: bool, since: Option<OffsetDateTime>) -> Tally {
    let mut t = Tally {
        cycles: u32::from(lapsed),
        ..Tally::default()
    };
    for e in events {
        if since.is_some_and(|s| e.at <= s) || is_progress(e) {
            t.settled = true;
            break;
        }
        if counts(e) {
            t.cycles += 1;
            t.oldest = Some(e.at);
            if t.last_note.is_none() {
                t.last_note = e.note.clone().filter(|n| !n.trim().is_empty());
            }
        }
    }
    t
}

/// The sessions that released the task in `events` (newest first) since its latest progress
/// or reset event ([`tally`]'s boundary), newest first without repeats, and whether that
/// boundary was reached (otherwise the events ran out).
pub fn releasers(events: &[TaskEvent]) -> (Vec<SessionId>, bool) {
    let mut out = Vec::new();
    for e in events {
        if is_progress(e) {
            return (out, true);
        }
        if e.kind == TaskEventKind::Released
            && let Actor::Agent(_, session) = e.actor
            && !out.contains(&session)
        {
            out.push(session);
        }
    }
    (out, false)
}

/// Released by an agent, released by Axle (payload `by`: a stall or a fleet run), or taken
/// over after a lapsed lease. The human's own Force release is neither a round nor progress.
fn counts(e: &TaskEvent) -> bool {
    let by_axle =
        || e.actor == Actor::Human && e.payload.as_ref().is_some_and(|p| p.get("by").is_some());
    match e.kind {
        TaskEventKind::Released => matches!(e.actor, Actor::Agent(..)) || by_axle(),
        TaskEventKind::ForceReleased => by_axle(),
        TaskEventKind::LeaseExpiredTakeover => true,
        _ => false,
    }
}

/// Work on the task, or the human (or its creator) changing it: the count starts again.
fn is_progress(e: &TaskEvent) -> bool {
    use TaskEventKind as K;
    match e.kind {
        // Only a workspace someone set: Axle records one on its own from the session's cwd.
        K::Workspace => e
            .payload
            .as_ref()
            .is_some_and(|p| p.get("source").and_then(|s| s.as_str()) == Some("explicit")),
        K::PrLinked
        | K::PrRelinked
        | K::PrPaths
        | K::PathsDeclared
        | K::PlanSubmitted
        | K::PlanApproved
        | K::Checked
        | K::StageReached
        | K::Blocked
        | K::Edited
        | K::Related
        | K::PriorityChanged
        | K::RequirementsChanged
        | K::Unblocked
        | K::Started
        | K::RequestApproved
        | K::Backlogged => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AgentId, SessionId, TaskId};
    use serde_json::json;
    use time::Duration;
    use uuid::Uuid;

    fn at(min: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + Duration::minutes(min)
    }

    fn ev(
        min: i64,
        kind: TaskEventKind,
        actor: Actor,
        payload: Option<serde_json::Value>,
    ) -> TaskEvent {
        TaskEvent {
            id: Uuid::now_v7(),
            task_id: TaskId::new(),
            at: at(min),
            actor,
            kind,
            note: Some(format!("note {min}")),
            payload,
        }
    }

    fn agent() -> Actor {
        Actor::Agent(AgentId::new(), SessionId::new())
    }

    fn released(min: i64) -> TaskEvent {
        ev(min, TaskEventKind::Released, agent(), None)
    }

    #[test]
    fn counts_releases_newest_first_until_progress() {
        let events = [
            released(50),
            ev(45, TaskEventKind::Claimed, agent(), None),
            ev(
                40,
                TaskEventKind::ForceReleased,
                Actor::Human,
                Some(json!({"by": "stall"})),
            ),
            ev(30, TaskEventKind::LeaseExpiredTakeover, agent(), None),
            ev(20, TaskEventKind::PrLinked, agent(), None),
            released(10),
        ];
        let t = tally(&events, false, None);
        assert_eq!(t.cycles, 3);
        assert_eq!(t.oldest, Some(at(30)));
        assert_eq!(t.last_note.as_deref(), Some("note 50"));
        assert!(t.settled);
    }

    #[test]
    fn human_force_release_and_auto_workspace_are_neither() {
        let events = [
            released(50),
            ev(40, TaskEventKind::ForceReleased, Actor::Human, None),
            ev(
                35,
                TaskEventKind::Workspace,
                agent(),
                Some(json!({"source": "auto"})),
            ),
            released(30),
        ];
        let t = tally(&events, false, None);
        assert_eq!((t.cycles, t.settled), (2, false));
        let explicit = [
            released(50),
            ev(
                40,
                TaskEventKind::Workspace,
                agent(),
                Some(json!({"source": "explicit"})),
            ),
            released(30),
        ];
        assert_eq!(tally(&explicit, false, None).cycles, 1);
    }

    #[test]
    fn releasers_since_progress_newest_first() {
        let (a, b, c) = (SessionId::new(), SessionId::new(), SessionId::new());
        let by = |min, s| {
            ev(
                min,
                TaskEventKind::Released,
                Actor::Agent(AgentId::new(), s),
                None,
            )
        };
        let events = [
            by(50, a),
            ev(45, TaskEventKind::Claimed, agent(), None),
            by(40, b),
            by(30, a),
            ev(20, TaskEventKind::Edited, Actor::Human, None),
            by(10, c),
        ];
        assert_eq!(releasers(&events), (vec![a, b], true));
        assert_eq!(releasers(&events[..2]), (vec![a], false));
    }

    #[test]
    fn a_lapsed_lease_is_a_round_and_since_cuts_the_count() {
        let events = [released(50), released(30), released(10)];
        assert_eq!(tally(&events, true, None).cycles, 4);
        let t = tally(&events, false, Some(at(30)));
        assert_eq!((t.cycles, t.settled), (1, true));
    }
}
