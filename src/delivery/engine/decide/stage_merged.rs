//! `stage_merged`: the task reaches Merged once its stack's work landed on the default
//! branch (the old poller's `stack_merge` and `settle_merge`): this PR merged into the
//! default branch, or into a stacked parent's branch whose chain of merged parents reached
//! it, and no PR of the task's stack is still open. Every merged PR of the stack decides; the
//! idempotency key is the task's, so the stage is recorded once.

use super::auto_complete::{landing_commit, sibling_not_landed, stack_landing};
use super::{Action, ActionKind, Decision, RuleContext, RuleId, StackMember, short};
use crate::delivery::engine::model::{CrState, PrSnapshot};
use crate::domain::DeliveryStage;
use crate::store::EngineMark;

pub struct StageMerged;

/// The first other PR of the stack that is open (no snapshot counts as open).
pub fn open_sibling(s: &PrSnapshot, stack: &[StackMember]) -> Option<i64> {
    stack
        .iter()
        .filter(|m| !m.is(s))
        .find(|m| {
            m.snapshot
                .as_ref()
                .is_none_or(|p| p.change.state == CrState::Open)
        })
        .map(|m| m.number)
}

/// A PR closed without merging decides nothing about the task's stage: `Satisfied` when the
/// task reached `stage` through its other PRs, a skip otherwise.
pub fn closed(id: RuleId, ctx: &RuleContext, stage: DeliveryStage) -> Decision {
    match ctx.task.and_then(|t| t.stage).filter(|st| *st >= stage) {
        Some(st) => Decision::satisfied(
            id,
            format!(
                "PR was closed without merging; the task is at {} through its other PRs",
                st.as_str()
            ),
        ),
        None => Decision::skip(id, "PR was closed without merging"),
    }
}

pub fn rule(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    let id = RuleId::STAGE_MERGED;
    let skip = |reason: String| Decision::skip(id, reason);
    if !ctx.delivery.has(DeliveryStage::Merged) {
        return skip("the project has no Merged stage".into());
    }
    match s.change.state {
        CrState::Open => return skip("PR is open".into()),
        CrState::Closed => return closed(id, ctx, DeliveryStage::Merged),
        CrState::Merged => {}
    }
    if let Err(why) = landing_commit(s, ctx.parents) {
        return skip(why);
    }
    if let Some(why) = sibling_not_landed(s, ctx.stack) {
        return skip(why);
    }
    if let Some(o) = open_sibling(s, ctx.stack) {
        return skip(format!("PR #{o} of the task's stack is still open"));
    }
    let Some(task) = ctx.task else {
        return skip("no in-flight task is linked to this PR".into());
    };
    let n = s.change.number;
    // The commit on the default branch the stack's work landed with (a follower's own merge
    // commit went into its parent's branch), which Released and Deployed follow.
    let sha = stack_landing(s, ctx.parents, ctx.stack).and_then(|l| l.sha);
    let at = sha.as_deref().map(short).unwrap_or("an unknown commit");
    let action = Action {
        rule: id,
        idempotency_key: format!("stage_merged:{}", task.task_id),
        reason: format!(
            "PR #{n} merged into the default branch at {at} and no PR of the stack is open: Merged"
        ),
        kind: ActionKind::AdvanceMerged { sha: sha.clone() },
    };
    if let Some(stage) = task.stage.filter(|st| *st >= DeliveryStage::Merged) {
        return Decision::satisfied_replaying(
            id,
            format!(
                "task is already at {}; PR #{n} merged into the default branch at {at}",
                stage.as_str()
            ),
            action,
        );
    }
    Decision::Act(action)
}

impl crate::delivery::engine::registry::Rule for StageMerged {
    fn id(&self) -> &'static str {
        RuleId::STAGE_MERGED.as_str()
    }

    fn label(&self) -> &'static str {
        "Merged stage"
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
    use crate::delivery::engine::decide::tests::ctx;
    use crate::delivery::engine::decide::{DeliveryContext, TaskLink};
    use crate::delivery::engine::review::tests::snapshot;
    use crate::domain::TaskStatus;

    fn merged(number: i64, source: &str, target: &str) -> PrSnapshot {
        let mut s = snapshot("aaaaaaaa1");
        s.change.number = number;
        s.change.state = CrState::Merged;
        s.change.source_branch = source.into();
        s.change.target_branch = target.into();
        s.change.merge_commit_sha = Some(format!("m{number:0>8}"));
        s
    }

    #[test]
    fn merged_into_default_advances() {
        let Decision::Act(a) = rule(&merged(7, "feat", "main"), &ctx(TaskStatus::Claimed)) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.kind,
            ActionKind::AdvanceMerged {
                sha: Some("m00000007".into())
            }
        );
        assert_eq!(
            a.idempotency_key,
            "stage_merged:00000000-0000-0000-0000-000000000000"
        );
    }

    #[test]
    fn merged_through_parent_chain_advances() {
        let parents = [merged(5, "feat/parent", "main")];
        let c = RuleContext {
            parents: &parents,
            ..ctx(TaskStatus::Delivering)
        };
        assert!(matches!(
            rule(&merged(8, "feat/child", "feat/parent"), &c),
            Decision::Act(_)
        ));
        let mut open = merged(5, "feat/parent", "main");
        open.change.state = CrState::Open;
        let parents = [open];
        let c = RuleContext {
            parents: &parents,
            ..ctx(TaskStatus::Delivering)
        };
        assert_eq!(
            rule(&merged(8, "feat/child", "feat/parent"), &c).reason(),
            "merged into PR #5's branch `feat/parent`; it follows that PR until it merges"
        );
    }

    #[test]
    fn merged_elsewhere_and_open_sibling_skip() {
        assert_eq!(
            rule(&merged(7, "feat", "release"), &ctx(TaskStatus::Claimed)).reason(),
            "merged into `release`, not the default branch"
        );
        let mut open = snapshot("bbbbbbbb2");
        open.change.number = 8;
        let stack = [
            StackMember {
                repo: "acme/web".into(),
                number: 7,
                parents: vec![],
                snapshot: None,
                marks: vec![],
            },
            StackMember {
                repo: "acme/web".into(),
                number: 8,
                parents: vec![],
                snapshot: Some(open),
                marks: vec![],
            },
        ];
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&merged(7, "feat", "main"), &c).reason(),
            "PR #8 of the task's stack is still open"
        );
        let no_stage = DeliveryContext {
            stages: vec![DeliveryStage::InPr],
            ..DeliveryContext::default()
        };
        let c = RuleContext {
            delivery: &no_stage,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&merged(7, "feat", "main"), &c).reason(),
            "the project has no Merged stage"
        );
    }

    #[test]
    fn already_merged_is_satisfied() {
        let mut c = ctx(TaskStatus::Delivering);
        c.task = Some(TaskLink {
            stage: Some(DeliveryStage::Released),
            ..c.task.unwrap()
        });
        let Decision::Satisfied { reason, replay, .. } = rule(&merged(7, "feat", "main"), &c)
        else {
            panic!("expected Satisfied")
        };
        assert_eq!(
            reason,
            "task is already at released; PR #7 merged into the default branch at m000000"
        );
        // It names the move, so an unfinished send of it is finished.
        let replay = replay.expect("the Merged move to replay");
        assert_eq!(
            replay.kind,
            ActionKind::AdvanceMerged {
                sha: Some("m00000007".into())
            }
        );
        assert_eq!(
            replay.idempotency_key,
            "stage_merged:00000000-0000-0000-0000-000000000000"
        );
    }

    #[test]
    fn follower_records_the_commit_its_parent_landed() {
        // #8 merged into #5's branch before #5 was squash-merged into main as m00000005:
        // the stage records m00000005, not #8's own merge commit.
        let mut parent = merged(5, "feat/parent", "main");
        parent.change.merged_at = Some(time::macros::datetime!(2026-12-09 12:00 UTC));
        let mut child = merged(8, "feat/child", "feat/parent");
        child.change.merged_at = Some(time::macros::datetime!(2026-12-09 11:00 UTC));
        let parents = [parent];
        let c = RuleContext {
            parents: &parents,
            ..ctx(TaskStatus::Delivering)
        };
        let Decision::Act(a) = rule(&child, &c) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.kind,
            ActionKind::AdvanceMerged {
                sha: Some("m00000005".into())
            }
        );
        // Merged into the parent's branch after the parent merged: stayed on that branch.
        let mut late = merged(8, "feat/child", "feat/parent");
        late.change.merged_at = Some(time::macros::datetime!(2026-12-09 13:00 UTC));
        assert!(
            rule(&late, &c).reason().contains("after that PR merged"),
            "{}",
            rule(&late, &c).reason()
        );
    }

    #[test]
    fn sibling_following_an_open_branch_holds_the_stage() {
        // The task's #9 merged into another task's still-open #4: the task's work has not
        // all landed, so neither Merged nor auto-complete fires from #7.
        let mut open_parent = snapshot("cccccccc3");
        open_parent.change.number = 4;
        open_parent.change.source_branch = "feat/other".into();
        let stack = [
            StackMember {
                repo: "acme/web".into(),
                number: 7,
                snapshot: Some(merged(7, "feat", "main")),
                marks: vec![],
                parents: vec![],
            },
            StackMember {
                repo: "acme/web".into(),
                number: 9,
                snapshot: Some(merged(9, "feat/nine", "feat/other")),
                marks: vec![],
                parents: vec![open_parent],
            },
        ];
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        let d = rule(&merged(7, "feat", "main"), &c);
        assert!(!matches!(d, Decision::Act(_)), "{d:?}");
        assert!(
            d.reason()
                .starts_with("PR #9 of the task's stack merged into PR #4's branch")
        );
        let on = RuleContext {
            stack: &stack,
            auto_complete: true,
            ..ctx(TaskStatus::Claimed)
        };
        let d = crate::delivery::engine::decide::auto_complete::rule(
            &merged(7, "feat", "main"),
            &[],
            &on,
            time::macros::datetime!(2026-12-09 12:00 UTC),
        );
        assert!(d.reason().starts_with("PR #9 of the task's stack"), "{d:?}");
    }

    #[test]
    fn same_number_in_another_repo_is_another_member() {
        // acme/api#7 is open; acme/web#7 merged. The open api#7 holds the stage, and web#7
        // is not mistaken for it.
        let mut api = snapshot("dddddddd4");
        api.repo.path = "acme/api".into();
        api.change.number = 7;
        let stack = [
            StackMember {
                repo: "acme/web".into(),
                number: 7,
                snapshot: None,
                marks: vec![],
                parents: vec![],
            },
            StackMember {
                repo: "acme/api".into(),
                number: 7,
                snapshot: Some(api),
                marks: vec![],
                parents: vec![],
            },
        ];
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&merged(7, "feat", "main"), &c).reason(),
            "PR #7 of the task's stack is still open"
        );
    }
}
