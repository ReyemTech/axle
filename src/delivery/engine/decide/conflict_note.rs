//! `conflict_note`: the PR conflicts with its base → a note in the task's thread and a wake,
//! once per head (the old poller's `track_conflict`). Only while the task is `claimed` or
//! `delivering`; GitHub's "unknown" (still computing) says nothing either way. A PR stacked
//! on an open parent is told to restack onto the parent, not to rebase onto the default
//! branch.

use super::{
    Action, ActionKind, Decision, RuleContext, RuleId, open_parent, open_skip, pr_label, short,
};
use crate::delivery::engine::model::{MergeState, PrSnapshot};
use crate::domain::TaskStatus;
use crate::store::EngineMark;

pub struct ConflictNote;

pub fn rule(s: &PrSnapshot, ctx: &RuleContext) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::CONFLICT_NOTE, reason);
    if let Some(reason) = open_skip(s, ctx) {
        return skip(reason);
    }
    let status = ctx.task.as_ref().map(|t| t.status);
    if !matches!(status, Some(TaskStatus::Claimed | TaskStatus::Delivering)) {
        return skip(format!(
            "task is {}; conflicts are noted only while it is claimed or delivering",
            status.map_or("unlinked", |s| s.as_str())
        ));
    }
    let head = s.change.head_sha.as_str();
    let base = s.change.target_branch.as_str();
    match s.change.merge_state {
        MergeState::Conflict => {}
        MergeState::Unknown => {
            return skip(format!(
                "GitHub has not worked out whether head {} conflicts with `{base}`",
                short(head)
            ));
        }
        other => {
            return skip(format!(
                "head {} does not conflict with `{base}` (merge state {})",
                short(head),
                other.as_str()
            ));
        }
    }
    let parent = open_parent(s, ctx);
    let reason = match parent {
        Some(p) => format!(
            "head {} conflicts with its open parent PR #{p} (`{base}`): restack onto it",
            short(head)
        ),
        None => format!("head {} conflicts with `{base}`", short(head)),
    };
    Decision::Act(Action {
        rule: RuleId::CONFLICT_NOTE,
        idempotency_key: format!("conflict_note:{}@{head}", pr_label(s)),
        reason,
        kind: ActionKind::NoteConflict {
            base: base.to_string(),
            parent,
        },
    })
}

impl crate::delivery::engine::registry::Rule for ConflictNote {
    fn id(&self) -> &'static str {
        RuleId::CONFLICT_NOTE.as_str()
    }

    fn label(&self) -> &'static str {
        "Conflict note"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[State, Head, Base, Mergeability])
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
    use crate::delivery::engine::review::tests::snapshot;

    fn conflicting() -> PrSnapshot {
        let mut s = snapshot("aaaaaaaa1");
        s.change.merge_state = MergeState::Conflict;
        s
    }

    #[test]
    fn conflict_acts_on_conflict() {
        let Decision::Act(a) = rule(&conflicting(), &ctx(TaskStatus::Claimed)) else {
            panic!("expected an action")
        };
        assert_eq!(a.kind.word(), "note_conflict");
        assert_eq!(
            a.idempotency_key,
            "conflict_note:github.com/acme/web#7@aaaaaaaa1"
        );
        assert_eq!(a.reason, "head aaaaaaa conflicts with `main`");
        assert_eq!(
            a.kind,
            ActionKind::NoteConflict {
                base: "main".into(),
                parent: None
            }
        );
    }

    #[test]
    fn conflict_unknown_and_clean_skip() {
        let mut s = conflicting();
        s.change.merge_state = MergeState::Unknown;
        assert!(
            rule(&s, &ctx(TaskStatus::Claimed))
                .reason()
                .starts_with("GitHub has not worked out")
        );
        s.change.merge_state = MergeState::Behind;
        assert_eq!(
            rule(&s, &ctx(TaskStatus::Claimed)).reason(),
            "head aaaaaaa does not conflict with `main` (merge state behind)"
        );
    }

    #[test]
    fn conflict_skips_blocked_task_and_merged_pr() {
        assert_eq!(
            rule(&conflicting(), &ctx(TaskStatus::Blocked)).reason(),
            "task is blocked; conflicts are noted only while it is claimed or delivering"
        );
        let mut s = conflicting();
        s.change.state = crate::delivery::engine::model::CrState::Merged;
        assert_eq!(rule(&s, &ctx(TaskStatus::Claimed)).reason(), "PR is merged");
    }

    #[test]
    fn conflict_names_open_parent() {
        let mut s = conflicting();
        s.change.target_branch = "feat/parent".into();
        let mut parent = snapshot("ppppppp1");
        parent.change.number = 5;
        parent.change.source_branch = "feat/parent".into();
        let parents = [parent];
        let c = RuleContext {
            parents: &parents,
            ..ctx(TaskStatus::Delivering)
        };
        let Decision::Act(a) = rule(&s, &c) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.kind,
            ActionKind::NoteConflict {
                base: "feat/parent".into(),
                parent: Some(5)
            }
        );
        assert!(a.reason.contains("open parent PR #5"), "{}", a.reason);
    }
}
