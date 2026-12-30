//! While a PR is in its merge queue (the **queued** fact, `PrSnapshot::queued`), the engine
//! sends no review requests and no rebase or restack nudges for it: the queue is already
//! testing and merging it, and a push to it (what a nudge asks for) would take it out of the
//! queue. `decide` applies this to every rule, as it applies the open-PR guard.

use super::ActionKind;
use crate::delivery::engine::model::PrSnapshot;

/// Whether `kind` waits while the PR is queued: a review request (or the note asking the
/// owner to request one, or the cap comment), a conflict note (which asks for a rebase or
/// restack), the retarget command note (which asks for a restack) and the stack-order
/// rebase nudge.
pub fn paused_while_queued(kind: &ActionKind) -> bool {
    matches!(
        kind,
        ActionKind::RequestReview { .. }
            | ActionKind::NoteReviewWanted { .. }
            | ActionKind::NoteReviewCap { .. }
            | ActionKind::NoteConflict { .. }
            | ActionKind::NoteRetargetCommand { .. }
            | ActionKind::WakeStackOrder { .. }
    )
}

/// The skip reason for `kind` on `s`, when `s` is queued and `kind` waits for that.
pub fn queue_skip(s: &PrSnapshot, kind: &ActionKind) -> Option<String> {
    let entry = s.queued()?;
    paused_while_queued(kind).then(|| {
        format!(
            "PR is in the merge queue (#{}, {}): no review requests or rebase nudges while \
             queued",
            entry.position,
            entry.state.label()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use time::OffsetDateTime;

    use super::*;
    use crate::delivery::engine::decide::tests::{NOW, ctx};
    use crate::delivery::engine::decide::{Action, Decision, RuleContext, RuleId, decide};
    use crate::delivery::engine::merge_queue::{MergeQueueView, QueueEntry, QueueState};
    use crate::delivery::engine::registry::{Rule, RuleRegistry};
    use crate::delivery::engine::review::tests::snapshot;
    use crate::domain::TaskStatus;
    use crate::store::EngineMark;

    struct Always(ActionKind);

    impl Rule for Always {
        fn id(&self) -> &'static str {
            "acme.always"
        }
        fn label(&self) -> &'static str {
            "Always"
        }
        fn decide(
            &self,
            _: &PrSnapshot,
            _: &[EngineMark],
            _: &RuleContext,
            _: OffsetDateTime,
        ) -> Decision {
            Decision::Act(Action {
                rule: RuleId("acme.always"),
                kind: self.0.clone(),
                idempotency_key: "k".into(),
                reason: "due".into(),
            })
        }
    }

    fn queued() -> PrSnapshot {
        let mut s = snapshot("aaaaaaaa1");
        s.merge_queue = Some(MergeQueueView {
            entry: Some(QueueEntry {
                state: QueueState::AwaitingChecks,
                position: 2,
                enqueued_at: None,
            }),
            removed: None,
        });
        s
    }

    #[test]
    fn review_requests_and_nudges_wait_while_queued() {
        let paused = [
            ActionKind::RequestReview {
                service: "codex",
                round: 2,
                counted: true,
            },
            ActionKind::NoteReviewWanted {
                round: 2,
                counted: true,
                ignored_at: None,
            },
            ActionKind::NoteReviewCap {
                rounds: 3,
                max: 3,
                reviews: None,
            },
            ActionKind::NoteConflict {
                base: "main".into(),
                parent: None,
            },
            ActionKind::NoteRetargetCommand {
                parent: 5,
                base: "main".into(),
            },
        ];
        let go_on = [
            ActionKind::NoteCiFailing { failing: vec![] },
            ActionKind::NoteFindings {
                items: 1,
                changes_requested: false,
            },
            ActionKind::RetargetPr {
                parent: 5,
                base: "main".into(),
            },
            ActionKind::CompleteMerged {
                number: 7,
                merge_sha: None,
            },
        ];
        let c = ctx(TaskStatus::Delivering);
        for (kind, waits) in paused
            .into_iter()
            .map(|k| (k, true))
            .chain(go_on.into_iter().map(|k| (k, false)))
        {
            assert_eq!(paused_while_queued(&kind), waits, "{kind:?}");
            let registry = RuleRegistry::new()
                .with(Arc::new(Always(kind.clone())))
                .unwrap();
            let open = decide(&registry, &snapshot("aaaaaaaa1"), &[], &c, NOW).remove(0);
            assert!(matches!(open, Decision::Act(_)), "not queued: {kind:?}");
            let d = decide(&registry, &queued(), &[], &c, NOW).remove(0);
            if waits {
                assert_eq!(
                    d.reason(),
                    "PR is in the merge queue (#2, awaiting checks): no review requests or \
                     rebase nudges while queued",
                    "{kind:?}"
                );
                assert!(matches!(d, Decision::Skip { .. }));
            } else {
                assert!(matches!(d, Decision::Act(_)), "{kind:?}: {d:?}");
            }
        }
    }

    #[test]
    fn a_dequeued_pr_is_nudged_again() {
        let mut s = queued();
        s.merge_queue.as_mut().unwrap().entry = None;
        let kind = ActionKind::NoteConflict {
            base: "main".into(),
            parent: None,
        };
        assert_eq!(queue_skip(&s, &kind), None);
        assert!(queue_skip(&queued(), &kind).is_some());
    }
}
