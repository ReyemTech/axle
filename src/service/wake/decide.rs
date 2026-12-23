//! Pure admission policy shared by wake producers.
use crate::domain::WakeTrigger;
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Human,
    Autonomy,
    System,
    Peer,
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
    pub quiet_until: Option<OffsetDateTime>,
    pub quiet: bool,
    pub session_cap_reached: bool,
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
    if snapshot.wake_paused {
        return Decision::Hold {
            until: None,
            reason: "wake-ups paused",
        };
    }
    if snapshot.quiet || snapshot.quiet_until.is_some_and(|at| snapshot.now < at) {
        return Decision::Hold {
            until: snapshot.quiet_until,
            reason: "quiet hours",
        };
    }
    if intent.origin == Origin::Autonomy && snapshot.autonomy_off {
        return Decision::Drop {
            reason: "autonomy off",
        };
    }
    if snapshot.session_cap_reached
        && intent.trigger != WakeTrigger::StartNow
        && intent.origin != Origin::Human
    {
        return Decision::Hold {
            until: None,
            reason: "session cap",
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

#[cfg(test)]
mod tests {
    use super::*;
    fn snap() -> Snapshot {
        Snapshot {
            now: OffsetDateTime::UNIX_EPOCH,
            wake_paused: false,
            autonomy_off: false,
            quiet_until: None,
            quiet: false,
            session_cap_reached: false,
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
}
