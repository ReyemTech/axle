//! `stack_retarget`: a stacked PR whose parent merged is retargeted onto the branch the
//! parent merged into (the old poller's `retarget_merged_children`). A chain of merged
//! parents is followed to the first branch that still has an open PR, or the last merged
//! parent's target. With `delivery.retarget_stacked` and a write credential the engine would
//! retarget the PR; otherwise it tells the owner the command.
//!
//! "Already done" is proven from GitHub: once retargeted, the PR targets the branch a merged
//! PR of its own task's stack merged into, earlier in the stack (`Satisfied`). A retarget
//! across tasks that already happened is not recognised and shows as a plain skip.

use super::stack_register::{noting, unlinked_base};
use super::{Action, ActionKind, Decision, RuleContext, RuleId, open_skip, pr_label};
use crate::delivery::engine::model::{CrState, PrSnapshot};
use crate::store::EngineMark;

pub struct StackRetarget;

/// Where a PR stacked on `parents[0]` (merged) belongs: follow merged parents while each
/// one's target is the next one's source.
pub fn landing_branch(parents: &[PrSnapshot]) -> String {
    let mut base = parents[0].change.target_branch.clone();
    for p in &parents[1..] {
        if p.change.source_branch != base || p.change.state != CrState::Merged {
            break;
        }
        base = p.change.target_branch.clone();
    }
    base
}

pub fn rule(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    noting(retarget(s, ctx), unlinked_base(s, ctx))
}

fn retarget(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::STACK_RETARGET, reason);
    if let Some(reason) = open_skip(s, ctx) {
        return skip(reason);
    }
    let number = s.change.number;
    let target = s.change.target_branch.as_str();
    let Some(parent) = ctx
        .parents
        .first()
        .filter(|p| p.change.source_branch == target)
    else {
        // Retargeted already? A merged PR earlier in this task's stack merged into the
        // branch this PR targets now.
        let position = ctx.stack.iter().position(|m| m.is(s));
        let earlier = position.map_or(&[][..], |i| &ctx.stack[..i]);
        if let Some(p) = earlier.iter().rev().find_map(|m| {
            m.snapshot
                .as_ref()
                .filter(|p| p.change.state == CrState::Merged && p.change.target_branch == target)
        }) {
            let reason = format!(
                "already targets `{target}`, where its parent PR #{} merged",
                p.change.number
            );
            // The retarget it took (same key): a send that retargeted the PR and then failed
            // to post its note is finished by replaying it (the PATCH is skipped, the PR is on
            // `target` already).
            if ctx.retarget_stacked && ctx.can_write {
                let parent = p.change.number;
                return Decision::satisfied_replaying(
                    RuleId::STACK_RETARGET,
                    reason,
                    Action {
                        rule: RuleId::STACK_RETARGET,
                        idempotency_key: format!(
                            "stack_retarget:{}:{parent}->{target}",
                            pr_label(s)
                        ),
                        reason: format!(
                            "parent PR #{parent} merged: retarget PR #{number} to `{target}`"
                        ),
                        kind: ActionKind::RetargetPr {
                            parent,
                            base: target.to_string(),
                        },
                    },
                );
            }
            return Decision::satisfied(RuleId::STACK_RETARGET, reason);
        }
        return skip(format!(
            "PR targets `{target}`, which is no linked PR's branch: not stacked"
        ));
    };
    let p = parent.change.number;
    match parent.change.state {
        CrState::Open => return skip(format!("parent PR #{p} is open; nothing to retarget yet")),
        CrState::Closed => {
            return skip(format!(
                "parent PR #{p} was closed without merging; the owner decides"
            ));
        }
        CrState::Merged => {}
    }
    let base = landing_branch(ctx.parents);
    let key = format!("stack_retarget:{}:{p}->{base}", pr_label(s));
    let (kind, reason) = if ctx.retarget_stacked && ctx.can_write {
        (
            ActionKind::RetargetPr {
                parent: p,
                base: base.clone(),
            },
            format!("parent PR #{p} merged: retarget PR #{number} from `{target}` to `{base}`"),
        )
    } else {
        let why = if ctx.retarget_stacked {
            "no write credential"
        } else {
            "delivery.retarget_stacked is off"
        };
        (
            ActionKind::NoteRetargetCommand {
                parent: p,
                base: base.clone(),
            },
            format!(
                "parent PR #{p} merged; {why}: tell the owner to retarget PR #{number} onto `{base}`"
            ),
        )
    };
    Decision::Act(Action {
        rule: RuleId::STACK_RETARGET,
        idempotency_key: key,
        reason,
        kind,
    })
}

impl crate::delivery::engine::registry::Rule for StackRetarget {
    fn id(&self) -> &'static str {
        RuleId::STACK_RETARGET.as_str()
    }

    fn label(&self) -> &'static str {
        "Stack retarget"
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        _marks: &[EngineMark],
        ctx: &RuleContext,
        _now: time::OffsetDateTime,
    ) -> Decision {
        rule(s, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::engine::decide::StackMember;
    use crate::delivery::engine::decide::tests::ctx;
    use crate::delivery::engine::review::tests::snapshot;
    use crate::domain::TaskStatus;

    fn pr(number: i64, source: &str, target: &str, state: CrState) -> PrSnapshot {
        let mut s = snapshot(&format!("{number:0>9}"));
        s.change.number = number;
        s.change.source_branch = source.into();
        s.change.target_branch = target.into();
        s.change.state = state;
        s
    }

    fn child() -> PrSnapshot {
        pr(8, "feat/child", "feat/parent", CrState::Open)
    }

    #[test]
    fn retarget_acts_after_parent_merge() {
        let parents = [pr(5, "feat/parent", "main", CrState::Merged)];
        let c = RuleContext {
            parents: &parents,
            ..ctx(TaskStatus::Claimed)
        };
        let Decision::Act(a) = rule(&child(), &c) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.kind,
            ActionKind::RetargetPr {
                parent: 5,
                base: "main".into()
            }
        );
        assert_eq!(
            a.idempotency_key,
            "stack_retarget:github.com/acme/web#8:5->main"
        );
        assert_eq!(
            a.reason,
            "parent PR #5 merged: retarget PR #8 from `feat/parent` to `main`"
        );
    }

    #[test]
    fn retarget_without_write_is_command_note() {
        let parents = [pr(5, "feat/parent", "main", CrState::Merged)];
        for (write, setting, why) in [
            (false, true, "no write credential"),
            (true, false, "delivery.retarget_stacked is off"),
        ] {
            let c = RuleContext {
                parents: &parents,
                can_write: write,
                retarget_stacked: setting,
                ..ctx(TaskStatus::Claimed)
            };
            let Decision::Act(a) = rule(&child(), &c) else {
                panic!("expected an action")
            };
            assert_eq!(a.kind.word(), "note_retarget_command");
            assert!(a.reason.contains(why), "{}", a.reason);
        }
    }

    #[test]
    fn retarget_follows_merged_chain() {
        let parents = [
            pr(5, "feat/parent", "feat/grand", CrState::Merged),
            pr(4, "feat/grand", "main", CrState::Merged),
        ];
        let c = RuleContext {
            parents: &parents,
            ..ctx(TaskStatus::Claimed)
        };
        let Decision::Act(a) = rule(&child(), &c) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.kind,
            ActionKind::RetargetPr {
                parent: 5,
                base: "main".into()
            }
        );
        // An open grandparent stops the chain at its branch.
        let parents = [
            pr(5, "feat/parent", "feat/grand", CrState::Merged),
            pr(4, "feat/grand", "main", CrState::Open),
        ];
        let c = RuleContext {
            parents: &parents,
            ..ctx(TaskStatus::Claimed)
        };
        let Decision::Act(a) = rule(&child(), &c) else {
            panic!("expected an action")
        };
        assert!(a.idempotency_key.ends_with("5->feat/grand"));
    }

    #[test]
    fn retarget_skips_open_and_closed_parent() {
        for (state, want) in [
            (
                CrState::Open,
                "parent PR #5 is open; nothing to retarget yet",
            ),
            (
                CrState::Closed,
                "parent PR #5 was closed without merging; the owner decides",
            ),
        ] {
            let parents = [pr(5, "feat/parent", "main", state)];
            let c = RuleContext {
                parents: &parents,
                ..ctx(TaskStatus::Claimed)
            };
            assert_eq!(rule(&child(), &c).reason(), want);
        }
        assert_eq!(
            rule(&child(), &ctx(TaskStatus::Claimed)).reason(),
            "PR targets `feat/parent`, which is no linked PR's branch: not stacked"
        );
    }

    #[test]
    fn retarget_names_an_unlinked_base() {
        let parents = [pr(5, "feat/parent", "main", CrState::Open)];
        let c = RuleContext {
            parents: &parents,
            unlinked_parents: &[5],
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&child(), &c).reason(),
            "parent PR #5 is open; nothing to retarget yet; base is #5 (not linked to a task)"
        );
        // A merged unlinked base (read before it merged) still retargets, named.
        let parents = [pr(5, "feat/parent", "main", CrState::Merged)];
        let c = RuleContext {
            parents: &parents,
            unlinked_parents: &[5],
            ..ctx(TaskStatus::Claimed)
        };
        let Decision::Act(a) = rule(&child(), &c) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.reason,
            "parent PR #5 merged: retarget PR #8 from `feat/parent` to `main`; base is #5 (not \
             linked to a task)"
        );
    }

    #[test]
    fn retarget_already_on_base_is_satisfied() {
        let done = pr(8, "feat/child", "main", CrState::Open);
        let stack = [
            StackMember {
                repo: "acme/web".into(),
                number: 5,
                parents: vec![],
                snapshot: Some(pr(5, "feat/parent", "main", CrState::Merged)),
                marks: vec![],
            },
            StackMember {
                repo: "acme/web".into(),
                number: 8,
                parents: vec![],
                snapshot: Some(done.clone()),
                marks: vec![],
            },
        ];
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        let d = rule(&done, &c);
        assert_eq!(
            d.reason(),
            "already targets `main`, where its parent PR #5 merged"
        );
        // With a write credential it names the retarget it took, so a send that retargeted
        // the PR and then failed to post the note is finished by a replay.
        if c.retarget_stacked && c.can_write {
            let Decision::Satisfied {
                replay: Some(a), ..
            } = d
            else {
                panic!("expected a replaying Satisfied, got {d:?}")
            };
            assert_eq!(
                a.idempotency_key,
                "stack_retarget:github.com/acme/web#8:5->main"
            );
            assert_eq!(
                a.kind,
                ActionKind::RetargetPr {
                    parent: 5,
                    base: "main".into()
                }
            );
        }
        let off = RuleContext {
            retarget_stacked: false,
            ..c
        };
        assert_eq!(
            rule(&done, &off),
            Decision::satisfied(
                RuleId::STACK_RETARGET,
                "already targets `main`, where its parent PR #5 merged"
            )
        );
    }
}
