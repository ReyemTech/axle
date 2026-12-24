//! Wake the owner when a blocked task's open PR becomes clean.

use super::{Action, ActionKind, Decision, RuleContext, RuleId, pr_label};
use crate::delivery::engine::model::PrSnapshot;
use crate::domain::TaskStatus;
use crate::store::EngineMark;

pub struct BlockedCleanNote;

impl crate::delivery::engine::registry::Rule for BlockedCleanNote {
    fn id(&self) -> &'static str {
        "blocked_clean_note"
    }
    fn label(&self) -> &'static str {
        "Blocked task clean PR"
    }
    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[
            State,
            Draft,
            Head,
            Base,
            Meta,
            Checks,
            Mergeability,
            Reviews,
            Threads,
            Conversation,
        ])
    }
    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext,
        _now: time::OffsetDateTime,
    ) -> Decision {
        let id = RuleId::BLOCKED_CLEAN_NOTE;
        if let Some(reason) = super::open_skip(s, ctx) {
            return Decision::skip(id, reason);
        }
        let Some(task) = &ctx.task else {
            return Decision::skip(id, "PR is not linked to a task");
        };
        if task.status != TaskStatus::Blocked {
            return Decision::skip(id, "task is not blocked");
        }
        if let Some(reason) = super::auto_complete::unclean(s, marks, ctx) {
            return Decision::skip(id, format!("PR is not clean: {reason}"));
        }
        Decision::Act(Action {
            rule: id,
            idempotency_key: format!("blocked_clean_note:{}@{}", pr_label(s), s.change.head_sha),
            reason: format!("blocked task has a clean PR at {}", s.change.head_sha),
            kind: ActionKind::NoteBlockedClean,
        })
    }
}
