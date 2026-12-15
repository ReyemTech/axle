//! `ci_note`: CI failing on the head → a note in the task's thread and a wake, once per head
//! (the old poller's `apply_ci`).

use super::{Action, ActionKind, Decision, MAX_FAILING_NAMES, RuleId, pr_label, short};
use crate::delivery::engine::model::{CheckRollup, CheckState, PrSnapshot};

pub fn rule(s: &PrSnapshot) -> Decision {
    let head = &s.change.head_sha;
    if s.checks.rollup != CheckRollup::Failing {
        return Decision::skip(
            RuleId::CI_NOTE,
            format!("CI is {} on head {}", s.checks.rollup.as_str(), short(head)),
        );
    }
    let failing: Vec<String> = s
        .checks
        .items
        .iter()
        .filter(|c| c.state == CheckState::Failing)
        .take(MAX_FAILING_NAMES)
        .map(|c| c.name.clone())
        .collect();
    let names = if failing.is_empty() {
        "the combined status is failing".to_string()
    } else {
        failing.join(", ")
    };
    Decision::Act(Action {
        rule: RuleId::CI_NOTE,
        idempotency_key: format!("ci_note:{}@{head}", pr_label(s)),
        reason: format!("CI failing on head {}: {names}", short(head)),
        kind: ActionKind::NoteCiFailing { failing },
    })
}

/// The `ci_note` rule.
pub struct CiNote;

impl crate::delivery::engine::registry::Rule for CiNote {
    fn id(&self) -> &'static str {
        "ci_note"
    }

    fn label(&self) -> &'static str {
        "CI note"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[State, Head, Base, Checks, Main])
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[crate::store::EngineMark],
        ctx: &super::RuleContext,
        now: time::OffsetDateTime,
    ) -> Decision {
        if let Some(reason) = super::open_skip(s, ctx) {
            return Decision::skip(RuleId("ci_note"), reason);
        }
        if let Some(d) = super::main_red::decide_at(s, marks, super::open_parent(s, ctx), now) {
            return d;
        }
        rule(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::engine::model::Check;
    use crate::delivery::engine::review::tests::snapshot;

    fn check(name: &str, state: CheckState) -> Check {
        Check {
            name: name.into(),
            source: None,
            state,
            required: false,
            url: None,
        }
    }

    #[test]
    fn ci_note_acts_on_failing_with_names() {
        let mut s = snapshot("aaaaaaaa1");
        s.checks.rollup = CheckRollup::Failing;
        s.checks.items = vec![
            check("lint", CheckState::Failing),
            check("build", CheckState::Passing),
            check("test", CheckState::Failing),
        ];
        let Decision::Act(a) = rule(&s) else {
            panic!("expected an action")
        };
        assert_eq!(a.kind.word(), "note_ci_failing");
        assert_eq!(
            a.kind,
            ActionKind::NoteCiFailing {
                failing: vec!["lint".into(), "test".into()]
            }
        );
        assert_eq!(a.idempotency_key, "ci_note:github.com/acme/web#7@aaaaaaaa1");
        assert_eq!(a.reason, "CI failing on head aaaaaaa: lint, test");
    }

    #[test]
    fn ci_note_skips_passing() {
        let s = snapshot("aaaaaaaa1");
        assert_eq!(
            rule(&s),
            Decision::skip(RuleId::CI_NOTE, "CI is passing on head aaaaaaa")
        );
    }

    #[test]
    fn ci_note_without_names_says_combined_status() {
        let mut s = snapshot("aaaaaaaa1");
        s.checks.rollup = CheckRollup::Failing;
        assert!(
            rule(&s)
                .reason()
                .ends_with("the combined status is failing")
        );
    }
}
