//! Pure admission policy shared by wake producers.
use crate::domain::{AgentId, Priority, ProjectId, SessionId, TaskId, WakeTrigger};
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Human,
    Autonomy,
    System,
    Peer,
}

/// The concrete audience of a wake request; project fan-out and taskless inbox wakes stay
/// distinct from task routing while sharing the policy gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Task(TaskId),
    Session(SessionId),
    Agent(AgentId),
    Project(ProjectId),
    Broadcast,
}

impl WakeIntent {
    pub fn gate(trigger: WakeTrigger, task: Option<TaskId>, session: Option<SessionId>) -> Self {
        Self {
            target: task
                .map(Target::Task)
                .or_else(|| session.map(Target::Session))
                .unwrap_or(Target::Broadcast),
            task,
            trigger,
            priority: None,
            origin: origin(trigger),
            expires_at: None,
            stable_id: None,
            text: None,
            idle_before: None,
        }
    }
}

/// Metadata every producer submits before the channel-specific perform step.
#[derive(Debug, Clone)]
pub struct WakeIntent {
    pub target: Target,
    pub task: Option<TaskId>,
    pub trigger: WakeTrigger,
    pub priority: Option<Priority>,
    pub origin: Origin,
    pub expires_at: Option<OffsetDateTime>,
    pub stable_id: Option<String>,
    pub text: Option<String>,
    pub idle_before: Option<OffsetDateTime>,
}
pub fn origin(trigger: WakeTrigger) -> Origin {
    if super::human_trigger(trigger) {
        Origin::Human
    } else if matches!(
        trigger,
        WakeTrigger::AutonomyResume | WakeTrigger::AutonomyPickup | WakeTrigger::AutonomyChain
    ) {
        Origin::Autonomy
    } else if matches!(trigger, WakeTrigger::PeerPost | WakeTrigger::PeerMessage) {
        Origin::Peer
    } else {
        Origin::System
    }
}
#[derive(Debug, Clone, Copy)]
pub struct Intent {
    pub trigger: WakeTrigger,
    pub origin: Origin,
    pub expires_at: Option<OffsetDateTime>,
}
#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    pub now: OffsetDateTime,
    pub wake_paused: bool,
    pub autonomy_off: bool,
    /// The target session's open subagents reach the cap that applies: any one for a wake
    /// about work it holds, `work.max_parallel_builds` for a new job (pick up, chain).
    pub session_at_subagent_cap: bool,
    pub quiet_until: Option<OffsetDateTime>,
    pub quiet: bool,
    pub session_cap_reached: bool,
    pub session_cap_reason: Option<&'static str>,
    pub claimable_work: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Send,
    Hold {
        until: Option<OffsetDateTime>,
        reason: &'static str,
    },
    Drop {
        reason: &'static str,
    },
}

/// Apply hard gates first, then delay only when work can be retried or is absent.
pub fn decide(intent: Intent, snapshot: Snapshot) -> Decision {
    if intent.expires_at.is_some_and(|at| snapshot.now >= at) {
        return Decision::Drop { reason: "expired" };
    }
    // Autonomy being switched off is terminal for an autonomy-origin intent. It must win
    // over temporary holds so a held row cannot become deliverable after quiet hours or a
    // pause clears.
    if intent.origin == Origin::Autonomy && snapshot.autonomy_off {
        return Decision::Drop {
            reason: "autonomy off",
        };
    }
    if snapshot.wake_paused {
        return Decision::Hold {
            until: None,
            reason: "wake-ups paused",
        };
    }
    if intent.trigger != WakeTrigger::HandoffContinue
        && (snapshot.quiet || snapshot.quiet_until.is_some_and(|at| snapshot.now < at))
    {
        return Decision::Hold {
            until: snapshot.quiet_until,
            reason: "quiet hours",
        };
    }
    if intent.origin == Origin::Autonomy && snapshot.session_at_subagent_cap {
        return Decision::Hold {
            until: None,
            reason: "subagent working",
        };
    }
    if snapshot.session_cap_reached
        && intent.trigger != WakeTrigger::StartNow
        && intent.origin != Origin::Human
    {
        return Decision::Hold {
            until: None,
            reason: snapshot.session_cap_reason.unwrap_or("session cap"),
        };
    }
    if !snapshot.claimable_work {
        return Decision::Hold {
            until: None,
            reason: "no claimable work",
        };
    }
    Decision::Send
}

pub fn decide_intent(intent: WakeIntent, snapshot: Snapshot) -> Decision {
    decide(
        Intent {
            trigger: intent.trigger,
            origin: intent.origin,
            expires_at: intent.expires_at,
        },
        snapshot,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snap() -> Snapshot {
        Snapshot {
            now: OffsetDateTime::UNIX_EPOCH,
            wake_paused: false,
            autonomy_off: false,
            session_at_subagent_cap: false,
            quiet_until: None,
            quiet: false,
            session_cap_reached: false,
            session_cap_reason: None,
            claimable_work: true,
        }
    }
    #[test]
    fn all_triggers_and_origins_have_a_total_decision() {
        for trigger in WakeTrigger::ALL {
            for origin in [
                Origin::Human,
                Origin::Autonomy,
                Origin::System,
                Origin::Peer,
            ] {
                assert_eq!(
                    decide(
                        Intent {
                            trigger,
                            origin,
                            expires_at: None
                        },
                        snap()
                    ),
                    Decision::Send
                );
            }
        }
    }
    #[test]
    fn hard_gates_hold_or_drop_and_human_start_bypasses_caps() {
        let mut s = snap();
        s.wake_paused = true;
        assert_eq!(
            decide(
                Intent {
                    trigger: WakeTrigger::StartNow,
                    origin: Origin::Human,
                    expires_at: None
                },
                s
            ),
            Decision::Hold {
                until: None,
                reason: "wake-ups paused"
            }
        );
        let mut s = snap();
        s.autonomy_off = true;
        assert_eq!(
            decide(
                Intent {
                    trigger: WakeTrigger::AutonomyPickup,
                    origin: Origin::Autonomy,
                    expires_at: None
                },
                s
            ),
            Decision::Drop {
                reason: "autonomy off"
            }
        );
        let mut s = snap();
        s.session_cap_reached = true;
        assert_eq!(
            decide(
                Intent {
                    trigger: WakeTrigger::StartNow,
                    origin: Origin::Human,
                    expires_at: None
                },
                s
            ),
            Decision::Send
        );
    }

    #[test]
    fn gates_are_covered_for_each_origin() {
        for origin in [
            Origin::Human,
            Origin::Autonomy,
            Origin::System,
            Origin::Peer,
        ] {
            let intent = Intent {
                trigger: WakeTrigger::Queue,
                origin,
                expires_at: None,
            };
            let mut paused = snap();
            paused.wake_paused = true;
            assert!(matches!(
                decide(intent, paused),
                Decision::Hold {
                    reason: "wake-ups paused",
                    ..
                }
            ));
            let mut quiet = snap();
            quiet.quiet = true;
            assert!(matches!(
                decide(intent, quiet),
                Decision::Hold {
                    reason: "quiet hours",
                    ..
                }
            ));
            let mut capped = snap();
            capped.session_cap_reached = true;
            assert_eq!(
                decide(intent, capped),
                if origin == Origin::Human {
                    Decision::Send
                } else {
                    Decision::Hold {
                        until: None,
                        reason: "session cap",
                    }
                }
            );
            let mut no_work = snap();
            no_work.claimable_work = false;
            assert!(matches!(
                decide(intent, no_work),
                Decision::Hold {
                    reason: "no claimable work",
                    ..
                }
            ));
            let expired = Intent {
                expires_at: Some(OffsetDateTime::UNIX_EPOCH),
                ..intent
            };
            assert_eq!(
                decide(expired, snap()),
                Decision::Drop { reason: "expired" }
            );
        }
        let mut off = snap();
        off.autonomy_off = true;
        assert_eq!(
            decide(
                Intent {
                    trigger: WakeTrigger::AutonomyPickup,
                    origin: Origin::Autonomy,
                    expires_at: None
                },
                off
            ),
            Decision::Drop {
                reason: "autonomy off"
            }
        );
    }

    #[test]
    fn autonomy_off_drops_before_quiet_hours_and_pause_holds() {
        let intent = Intent {
            trigger: WakeTrigger::AutonomyResume,
            origin: Origin::Autonomy,
            expires_at: None,
        };
        let mut paused = snap();
        paused.autonomy_off = true;
        paused.wake_paused = true;
        assert_eq!(
            decide(intent, paused),
            Decision::Drop {
                reason: "autonomy off"
            }
        );

        let mut quiet = snap();
        quiet.autonomy_off = true;
        quiet.quiet = true;
        assert_eq!(
            decide(intent, quiet),
            Decision::Drop {
                reason: "autonomy off"
            }
        );
    }

    #[test]
    fn handoff_continue_bypasses_quiet_hours_but_not_pause() {
        let intent = Intent {
            trigger: WakeTrigger::HandoffContinue,
            origin: Origin::System,
            expires_at: None,
        };
        let mut quiet = snap();
        quiet.quiet = true;
        assert_eq!(decide(intent, quiet), Decision::Send);

        let mut paused = snap();
        paused.wake_paused = true;
        assert_eq!(
            decide(intent, paused),
            Decision::Hold {
                until: None,
                reason: "wake-ups paused"
            }
        );
    }

    #[test]
    fn an_open_delegation_holds_autonomy_wakes() {
        let mut snapshot = snap();
        snapshot.session_at_subagent_cap = true;
        assert_eq!(
            decide(
                Intent {
                    trigger: WakeTrigger::AutonomyResume,
                    origin: Origin::Autonomy,
                    expires_at: None,
                },
                snapshot,
            ),
            Decision::Hold {
                until: None,
                reason: "subagent working",
            }
        );
    }
}
