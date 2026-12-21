//! The pure rules of a session handoff: when a session is at a safe point, how it is reset,
//! and when the automatic triggers fire. No I/O: the service gathers the inputs.

use time::{Duration, OffsetDateTime};

use crate::domain::{PaneDriver, TurnState};
use crate::service::wake::IDLE_SETTLE;
use crate::store::SessionRuntime;

/// A compose request not answered with a save within this goes back to `requested`.
pub const COMPOSE_TIMEOUT: Duration = Duration::minutes(20);
/// How many times the agent is asked to write it before the handoff expires.
pub const COMPOSE_MAX: u32 = 2;
/// A driver reset with no SessionStart within this falls back to the human.
pub const RESET_CONFIRM: Duration = Duration::minutes(2);
/// How long after its save a handoff can still be matched to a new session.
pub const REKEY_WINDOW: Duration = Duration::minutes(30);
/// An agent may start a handoff for its context (`reason: "context"`) only when the last
/// reading is at least this full. Low on purpose: readings arrive at the Stop hook, so the
/// server's number lags a running turn.
pub const CONTEXT_FLOOR: f64 = 40.0;
/// A context reading older than this does not trigger a handoff.
pub const CONTEXT_FRESH: Duration = Duration::minutes(10);
/// The longest handoff body the agent may save.
pub const BODY_MAX: usize = 32 * 1024;
/// How long after a handoff was consumed its continue prompt may still be sent.
pub const CONTINUE_WINDOW: Duration = Duration::minutes(10);
/// The most of a handoff body SessionStart injects; the rest is read with the tool.
pub const INJECT_MAX: usize = 12 * 1024;
/// How often the ticker looks at due handoffs.
pub const HANDOFF_TICK: std::time::Duration = std::time::Duration::from_secs(15);

/// What the safe-point check needs to know about a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafeInput {
    pub turn: TurnState,
    /// How long the session has been idle (`None`: unknown, or not idle).
    pub idle_for: Option<Duration>,
    /// The turn is known to have ended (the Stop hook of the turn, or a saved handoff's
    /// session idle after its save): that replaces the idle check.
    pub at_stop: bool,
    /// Delegations of the session that are open (`active` or `quiet`).
    pub open_delegations: u32,
    /// A wake is reserved for the session (`wake_until > now`): mid-delivery.
    pub reserved: bool,
    /// The session's subagents keep running through a reset and report to the fresh session
    /// (Claude Code), so open delegations do not hold the safe point.
    pub subagents_survive_clear: bool,
}

/// Why a session is not at a safe point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotSafe {
    /// Its turn is running (or its state is unknown).
    Busy,
    /// Idle for less than `IDLE_SETTLE`.
    Settling,
    /// Subagents of the session are still open.
    Subagents(u32),
    /// A wake is being delivered to it.
    Reserved,
}

/// Whether the session is at a safe point (spec "Safe point", conditions 1–3; the `saved`
/// state and the driver's own idle check are the caller's).
pub fn safe_point(i: &SafeInput) -> Result<(), NotSafe> {
    if !i.at_stop {
        if i.turn != TurnState::Idle {
            return Err(NotSafe::Busy);
        }
        match i.idle_for {
            Some(d) if d >= IDLE_SETTLE => {}
            _ => return Err(NotSafe::Settling),
        }
    }
    if i.open_delegations > 0 && !i.subagents_survive_clear {
        return Err(NotSafe::Subagents(i.open_delegations));
    }
    if i.reserved {
        return Err(NotSafe::Reserved);
    }
    Ok(())
}

/// How a saved handoff's session is reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The bridge clears the session in place through this driver (A).
    Driver(PaneDriver),
    /// The human is asked to type `/clear` (C).
    Human,
}

/// The reset mode: a driver only when the session's runtime names one, reports it usable,
/// and the project allows it (`handoff.driver`: `herdr` allows herdr; `tmux` allows herdr
/// and tmux; `none`, read as `None`, allows nothing).
pub fn mode(setting: Option<PaneDriver>, runtime: Option<&SessionRuntime>) -> Mode {
    let Some(rt) = runtime else {
        return Mode::Human;
    };
    let (Some(driver), true) = (rt.driver, rt.driver_usable) else {
        return Mode::Human;
    };
    let allowed = match (setting, driver) {
        (None, _) => false,
        (Some(PaneDriver::Herdr), d) => d == PaneDriver::Herdr,
        (Some(PaneDriver::Tmux), _) => true,
    };
    if allowed {
        Mode::Driver(driver)
    } else {
        Mode::Human
    }
}

/// What the context trigger looks at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextInput {
    /// `handoff.enabled`.
    pub enabled: bool,
    /// `handoff.on_context`.
    pub on_context: bool,
    /// `handoff.context_percent`.
    pub threshold: u32,
    /// The newest reading: percent and when it was taken.
    pub reading: Option<(f64, OffsetDateTime)>,
    pub now: OffsetDateTime,
    /// The session already had a context handoff since its reading was last below the
    /// threshold (one per episode).
    pub episode_done: bool,
}

/// Whether the context trigger asks for a handoff now.
/// How long a loaded handoff whose session has not started stays on Needs you.
pub const LOADED_SHOWN: Duration = Duration::days(1);

pub fn context_due(i: &ContextInput) -> bool {
    let Some((percent, at)) = i.reading else {
        return false;
    };
    i.enabled
        && i.on_context
        && !i.episode_done
        && i.now - at <= CONTEXT_FRESH
        && percent >= f64::from(i.threshold)
}

/// Whether the task-done trigger asks for a handoff: only where a driver can reset in place
/// (in C it would ask the human to type `/clear` after every task), and only when the
/// session holds no other task.
pub fn task_done_due(enabled: bool, on_task_done: bool, mode: &Mode, holds_other: bool) -> bool {
    enabled && on_task_done && matches!(mode, Mode::Driver(_)) && !holds_other
}

/// Whether a handoff saved at `saved_at` no longer describes its session (the session kept
/// working after the save): its session entered a busy turn after the save (`turn_at` is
/// stamped with server time only when the turn state flips, and the save stamps the saving
/// turn busy, so only a later turn counts), or `wakes_since` wakes other than the handoff's
/// own compose and continue prompts were sent to it since.
pub fn outdated(
    saved_at: OffsetDateTime,
    turn: TurnState,
    turn_at: Option<OffsetDateTime>,
    wakes_since: u32,
) -> bool {
    let new_turn = turn == TurnState::Busy && turn_at.is_some_and(|at| at > saved_at);
    new_turn || wakes_since > 0
}

/// Whether a resetting handoff is no longer wanted when the driver is about to type: its
/// session's turn state changed after the reset began (`reset_at`), it was woken since the
/// save, or one of its subagents finished since the save (its result reaches the session
/// the handoff no longer covers).
pub fn turned_since_reset(
    reset_at: OffsetDateTime,
    turn_at: Option<OffsetDateTime>,
    wakes_since: u32,
    subagent_finished: bool,
) -> bool {
    turn_at.is_some_and(|at| at > reset_at) || wakes_since > 0 || subagent_finished
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::SessionId;
    use crate::store::ContextReading;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-12-01 9:00 UTC);

    fn idle(secs: i64) -> SafeInput {
        SafeInput {
            turn: TurnState::Idle,
            idle_for: Some(Duration::seconds(secs)),
            at_stop: false,
            open_delegations: 0,
            reserved: false,
            subagents_survive_clear: false,
        }
    }

    #[test]
    fn safe_point_conditions() {
        assert_eq!(safe_point(&idle(5)), Ok(()));
        assert_eq!(safe_point(&idle(60)), Ok(()));
        assert_eq!(safe_point(&idle(4)), Err(NotSafe::Settling));
        let no_time = SafeInput {
            idle_for: None,
            ..idle(0)
        };
        assert_eq!(safe_point(&no_time), Err(NotSafe::Settling));
        for turn in [TurnState::Busy, TurnState::Unknown] {
            let busy = SafeInput { turn, ..idle(60) };
            assert_eq!(safe_point(&busy), Err(NotSafe::Busy));
        }
        let subagents = SafeInput {
            open_delegations: 2,
            ..idle(60)
        };
        assert_eq!(safe_point(&subagents), Err(NotSafe::Subagents(2)));
        let reserved = SafeInput {
            reserved: true,
            ..idle(60)
        };
        assert_eq!(safe_point(&reserved), Err(NotSafe::Reserved));
        // The Stop hook of an ending turn replaces the idle check, not the others.
        let at_stop = SafeInput {
            turn: TurnState::Busy,
            idle_for: None,
            at_stop: true,
            ..idle(0)
        };
        assert_eq!(safe_point(&at_stop), Ok(()));
        let stop_with_subagent = SafeInput {
            open_delegations: 1,
            ..at_stop
        };
        assert_eq!(safe_point(&stop_with_subagent), Err(NotSafe::Subagents(1)));
        let stop_reserved = SafeInput {
            reserved: true,
            ..at_stop
        };
        assert_eq!(safe_point(&stop_reserved), Err(NotSafe::Reserved));
    }

    #[test]
    fn subagents_that_survive_clear_do_not_hold_the_safe_point() {
        let survive = SafeInput {
            open_delegations: 3,
            subagents_survive_clear: true,
            ..idle(60)
        };
        assert_eq!(safe_point(&survive), Ok(()));
        let gated = SafeInput {
            subagents_survive_clear: false,
            ..survive
        };
        assert_eq!(safe_point(&gated), Err(NotSafe::Subagents(3)));
        // The other conditions still hold.
        let busy = SafeInput {
            turn: TurnState::Busy,
            ..survive
        };
        assert_eq!(safe_point(&busy), Err(NotSafe::Busy));
        let reserved = SafeInput {
            reserved: true,
            ..survive
        };
        assert_eq!(safe_point(&reserved), Err(NotSafe::Reserved));
        let at_stop = SafeInput {
            turn: TurnState::Busy,
            idle_for: None,
            at_stop: true,
            ..survive
        };
        assert_eq!(safe_point(&at_stop), Ok(()));
    }

    fn runtime(driver: Option<PaneDriver>, usable: bool) -> SessionRuntime {
        SessionRuntime {
            session_id: SessionId::new(),
            harness_session: Some("0123456789abcdef".into()),
            harness_pid: Some(42),
            driver,
            driver_usable: usable,
            pane_id: driver.map(|_| "w1:p1".to_string()),
            context: None::<ContextReading>,
            context_low_at: None,
            updated_at: NOW,
        }
    }

    #[test]
    fn mode_choice() {
        use PaneDriver::{Herdr, Tmux};
        let cases = [
            // (setting, runtime driver, usable, expected)
            (Some(Herdr), Some(Herdr), true, Mode::Driver(Herdr)),
            (Some(Herdr), Some(Herdr), false, Mode::Human),
            (Some(Herdr), Some(Tmux), true, Mode::Human),
            (Some(Herdr), None, true, Mode::Human),
            (Some(Tmux), Some(Herdr), true, Mode::Driver(Herdr)),
            (Some(Tmux), Some(Tmux), true, Mode::Driver(Tmux)),
            (Some(Tmux), Some(Tmux), false, Mode::Human),
            (None, Some(Herdr), true, Mode::Human),
            (None, Some(Tmux), true, Mode::Human),
        ];
        for (setting, driver, usable, want) in cases {
            let rt = runtime(driver, usable);
            assert_eq!(
                mode(setting, Some(&rt)),
                want,
                "{setting:?} {driver:?} {usable}"
            );
        }
        assert_eq!(mode(Some(Herdr), None), Mode::Human);
    }

    fn ctx(percent: f64, age_min: i64) -> ContextInput {
        ContextInput {
            enabled: true,
            on_context: true,
            threshold: 70,
            reading: Some((percent, NOW - Duration::minutes(age_min))),
            now: NOW,
            episode_done: false,
        }
    }

    #[test]
    fn context_due_rules() {
        assert!(context_due(&ctx(70.0, 0)));
        assert!(context_due(&ctx(85.5, 10)));
        assert!(!context_due(&ctx(69.9, 0)), "below the threshold");
        assert!(!context_due(&ctx(80.0, 11)), "stale reading");
        let no_reading = ContextInput {
            reading: None,
            ..ctx(80.0, 0)
        };
        assert!(!context_due(&no_reading));
        let disabled = ContextInput {
            enabled: false,
            ..ctx(80.0, 0)
        };
        assert!(!context_due(&disabled));
        let off = ContextInput {
            on_context: false,
            ..ctx(80.0, 0)
        };
        assert!(!context_due(&off));
        let done = ContextInput {
            episode_done: true,
            ..ctx(80.0, 0)
        };
        assert!(!context_due(&done), "once per episode");
    }

    #[test]
    fn task_done_only_with_driver() {
        let herdr = Mode::Driver(PaneDriver::Herdr);
        assert!(task_done_due(true, true, &herdr, false));
        assert!(!task_done_due(true, true, &Mode::Human, false));
        assert!(!task_done_due(true, true, &herdr, true), "holds another");
        assert!(!task_done_due(false, true, &herdr, false));
        assert!(!task_done_due(true, false, &herdr, false));
    }

    #[test]
    fn turned_since_reset_rules() {
        let later = NOW + Duration::seconds(1);
        assert!(turned_since_reset(NOW, Some(later), 0, false), "a new turn");
        assert!(
            !turned_since_reset(NOW, Some(NOW), 0, false),
            "the idle that reset it"
        );
        assert!(!turned_since_reset(
            NOW,
            Some(NOW - Duration::seconds(5)),
            0,
            false
        ));
        assert!(!turned_since_reset(NOW, None, 0, false));
        assert!(turned_since_reset(NOW, Some(NOW), 1, false), "woken since");
        assert!(
            turned_since_reset(NOW, None, 0, true),
            "a subagent finished"
        );
    }

    #[test]
    fn outdated_rules() {
        let saved = NOW;
        let later = NOW + Duration::seconds(30);
        let earlier = NOW - Duration::seconds(30);
        assert!(
            outdated(saved, TurnState::Busy, Some(later), 0),
            "a new turn"
        );
        assert!(
            !outdated(saved, TurnState::Busy, Some(earlier), 0),
            "the saving turn"
        );
        assert!(
            !outdated(saved, TurnState::Busy, Some(saved), 0),
            "stamped by the save"
        );
        assert!(!outdated(saved, TurnState::Busy, None, 0));
        assert!(
            !outdated(saved, TurnState::Idle, Some(later), 0),
            "the save turn ended"
        );
        assert!(!outdated(saved, TurnState::Unknown, Some(later), 0));
        assert!(
            outdated(saved, TurnState::Idle, Some(later), 1),
            "woken since"
        );
        assert!(outdated(saved, TurnState::Idle, Some(earlier), 2));
    }

    #[test]
    fn constants() {
        assert_eq!(COMPOSE_TIMEOUT, Duration::minutes(20));
        assert_eq!(COMPOSE_MAX, 2);
        assert_eq!(RESET_CONFIRM, Duration::minutes(2));
        assert_eq!(REKEY_WINDOW, Duration::minutes(30));
        assert_eq!(BODY_MAX, 32768);
    }
}
