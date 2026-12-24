//! "Main is red": `ci_note`'s hold. When every check failing on a PR's head also fails on
//! the default branch's head (`PrSnapshot::main`, read in the same query as the PR), the
//! failure is main's, not the PR's: instead of a CI-failing note and wake, the engine holds
//! it (`HoldCiMainRed`, which leaves a hold mark on the PR's head). Once main's head is
//! green again, a PR still failing on the held head gets one "main is fixed" nudge
//! (`NoteMainFixed`) to update its branch and run CI again. An unsettled hold expires after
//! [`MAX_HOLD`] so it returns to normal CI escalation.
//!
//! Everything here is a pure function of the snapshot and the PR's marks. Main's state is
//! never carried between reads: a snapshot shows main as it was when the PR was read.

use serde_json::json;

use super::{
    Action, ActionKind, Decision, MAX_FAILING_NAMES, RuleId, fingerprint, pr_label, short,
};
use crate::delivery::engine::model::{CheckRollup, CheckState, PrSnapshot};
use crate::store::EngineMark;

/// The mark rule a hold is recorded under (the `ci_note` rule's own word).
pub const MARK_RULE: &str = "ci_note";
/// The hold mark's detail: the main head that was red, its branch, and the PR's failing
/// checks then. Active details also carry `active: true`; stopped details retain the same
/// fields plus `active: false`, `stopped_at`, and `stop_reason`.
pub const MAIN_RED: &str = "main_red";
pub const BRANCH: &str = "branch";
pub const FAILING: &str = "failing";
/// Whether the same-head hold is still active. Missing on historical marks, which remain
/// active until their normal six-hour expiry.
pub const ACTIVE: &str = "active";
/// When the hold first became active and its fixed expiry, both RFC3339 strings.
pub const SINCE: &str = "since";
pub const EXPIRES_AT: &str = "expires_at";
pub const STOPPED_AT: &str = "stopped_at";
pub const STOP_REASON: &str = "stop_reason";
pub const MAIN_FIXED: &str = "main_fixed";
pub const FAILURE_DIVERGED: &str = "failure_diverged";
pub const HOLD_EXPIRED: &str = "expired";
/// Return held PR failures to normal CI escalation if main has not settled in this window.
pub const MAX_HOLD: time::Duration = time::Duration::hours(6);

/// The hold mark on `head`, if any: the main head that was red when it was held.
pub fn held_on<'a>(marks: &'a [EngineMark], head: &str) -> Option<&'a EngineMark> {
    marks.iter().find(|m| {
        m.rule == MARK_RULE
            && m.head_sha.eq_ignore_ascii_case(head)
            && m.detail.get(MAIN_RED).and_then(|v| v.as_str()).is_some()
            && m.detail.get(ACTIVE).and_then(|v| v.as_bool()) != Some(false)
    })
}

fn stopped_on<'a>(marks: &'a [EngineMark], head: &str) -> Option<&'a EngineMark> {
    marks.iter().find(|m| {
        m.rule == MARK_RULE
            && m.head_sha.eq_ignore_ascii_case(head)
            && m.detail.get(MAIN_RED).and_then(|v| v.as_str()).is_some()
            && m.detail.get(ACTIVE).and_then(|v| v.as_bool()) == Some(false)
    })
}

fn mark_str<'a>(m: &'a EngineMark, field: &str) -> Option<&'a str> {
    m.detail.get(field).and_then(|v| v.as_str())
}

/// The check names a hold mark holds.
fn held_names(m: &EngineMark) -> Vec<&str> {
    m.detail
        .get(FAILING)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default()
}

/// On a held head, failures the hold does not cover yet that fail on main too (a rerun
/// added them) join the hold, so main counts as fixed only once they pass there as well.
/// `None`: nothing new to add.
fn extend_hold(
    s: &PrSnapshot,
    m: &EngineMark,
    failing: &[String],
    red_on_main: &[&str],
) -> Option<Decision> {
    let held = held_names(m);
    let added: Vec<&str> = failing
        .iter()
        .map(String::as_str)
        .filter(|f| !held.contains(f) && red_on_main.contains(f))
        .collect();
    if added.is_empty() {
        return None;
    }
    let merged: Vec<String> = held
        .iter()
        .chain(added.iter())
        .map(|n| n.to_string())
        .collect();
    let branch = mark_str(m, BRANCH).unwrap_or_default();
    let held_main = mark_str(m, MAIN_RED).unwrap_or_default();
    let head = &s.change.head_sha;
    let shown: Vec<&str> = added.iter().copied().take(MAX_FAILING_NAMES).collect();
    Some(Decision::Act(Action {
        rule: RuleId::CI_NOTE,
        idempotency_key: format!(
            "ci_note:main_red:{}@{head}:main:{held_main}:holds:{}",
            pr_label(s),
            fingerprint(merged.iter().map(String::as_str))
        ),
        reason: format!(
            "held: main is red; {} also fails there now, added to the hold (held since {} at {})",
            shown.join(", "),
            branch,
            short(held_main)
        ),
        kind: ActionKind::HoldCiMainRed {
            branch: branch.to_string(),
            main_sha: held_main.to_string(),
            failing: merged,
        },
    }))
}

/// The hold mark's detail for a hold on main head `main_sha` of `branch`.
pub fn mark_detail(
    branch: &str,
    main_sha: &str,
    failing: &[String],
    since: time::OffsetDateTime,
) -> serde_json::Value {
    let format = time::format_description::well_known::Rfc3339;
    let since_text = since.format(&format).unwrap_or_else(|_| since.to_string());
    let expires = since + MAX_HOLD;
    let expires_text = expires
        .format(&format)
        .unwrap_or_else(|_| expires.to_string());
    json!({ MAIN_RED: main_sha, BRANCH: branch, FAILING: failing, ACTIVE: true,
        SINCE: since_text, EXPIRES_AT: expires_text })
}

/// Detail for a stopped hold, retaining its original hold evidence for the UI and history.
pub fn stopped_detail(
    mut detail: serde_json::Value,
    reason: &str,
    at: time::OffsetDateTime,
) -> serde_json::Value {
    let at = at
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| at.to_string());
    if let Some(object) = detail.as_object_mut() {
        object.insert(ACTIVE.into(), json!(false));
        object.insert(STOPPED_AT.into(), json!(at));
        object.insert(STOP_REASON.into(), json!(reason));
    }
    detail
}

fn stop_hold(s: &PrSnapshot, held_main: &str, reason: &str) -> Decision {
    let head = &s.change.head_sha;
    Decision::Act(Action {
        rule: RuleId::CI_NOTE,
        idempotency_key: format!(
            "ci_note:main_red:{}@{head}:main:{held_main}:stop:{reason}",
            pr_label(s)
        ),
        reason: format!("stopped main-red hold on head {head}: {reason}"),
        kind: ActionKind::StopCiMainRed {
            stop_reason: reason.to_string(),
        },
    })
}

/// Time-neutral adapter used by the inline pure-decision tests.
#[cfg(test)]
pub fn decide(s: &PrSnapshot, marks: &[EngineMark], parent: Option<i64>) -> Option<Decision> {
    let now = held_on(marks, &s.change.head_sha)
        .map(|mark| mark.created_at)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    decide_at(s, marks, parent, now)
}

/// `ci_note`'s decision when main's state changes it; `None`: the plain CI note rule
/// decides. Only for a PR whose CI is failing on its head. `parent`: the PR's open stacked
/// parent (`open_parent`), which the "main is fixed" nudge restacks onto instead of main.
pub fn decide_at(
    s: &PrSnapshot,
    marks: &[EngineMark],
    parent: Option<i64>,
    now: time::OffsetDateTime,
) -> Option<Decision> {
    let head = &s.change.head_sha;
    if s.checks.rollup != CheckRollup::Failing {
        let m = held_on(marks, head)?;
        if matches!(s.checks.rollup, CheckRollup::Pending | CheckRollup::None) {
            return None;
        }
        return Some(stop_hold(
            s,
            mark_str(m, MAIN_RED).unwrap_or_default(),
            FAILURE_DIVERGED,
        ));
    }
    let held = held_on(marks, head);
    // A hold is a short grace period for a transient main failure, not a permanent way to
    // suppress CI escalation. Falling through lets the ordinary CI-note effect stop the
    // expired mark and post its note in the same pass.
    if held.is_some_and(|mark| now - mark.created_at >= MAX_HOLD) {
        return None;
    }
    // A stopped same-head hold never re-enters the initial-hold path. Main-fixed already
    // sent its one nudge; other stop reasons fall through to the ordinary CI note.
    if held.is_none()
        && let Some(mark) = stopped_on(marks, head)
    {
        if mark_str(mark, STOP_REASON) == Some(MAIN_FIXED) {
            let held_names = held_names(mark);
            let new_pr_failure = s.checks.items.iter().any(|check| {
                check.state == CheckState::Failing
                    && !held_names.contains(&check.name.as_str())
                    && s.main
                        .as_ref()
                        .is_some_and(|main| main.settled_ok(&check.name))
            });
            if new_pr_failure {
                return None;
            }
            return Some(Decision::satisfied(
                RuleId::CI_NOTE,
                "held CI failure was already reported as fixed on main",
            ));
        }
        return None;
    }
    let main = s.main.as_ref()?;
    let failing: Vec<String> = s
        .checks
        .items
        .iter()
        .filter(|c| c.state == CheckState::Failing)
        .map(|c| c.name.clone())
        .collect();
    let red_on_main = main.failing();
    // Every failing check is named, read in full, and failing on main too.
    let all_main = s.checks.complete
        && !failing.is_empty()
        && failing.iter().all(|f| red_on_main.contains(&f.as_str()));
    // Matched on every failing check (a PR's own failure past the first few must still
    // wake) and held on every one (main is fixed only once all of them pass there), but
    // shown and carried in the nudge as the first `MAX_FAILING_NAMES`, like the CI note.
    let all_failing = failing.clone();
    let failing: Vec<String> = failing.into_iter().take(MAX_FAILING_NAMES).collect();
    if main.is_red() && all_main {
        let names = failing.join(", ");
        if let Some(m) = held {
            if let Some(d) = extend_hold(s, m, &all_failing, &red_on_main) {
                return Some(d);
            }
            return Some(Decision::satisfied(
                RuleId::CI_NOTE,
                format!(
                    "held: main is red ({} at {}); {names} also fails there (held since {} at {})",
                    main.branch,
                    short(&main.sha),
                    mark_str(m, BRANCH).unwrap_or(&main.branch),
                    short(mark_str(m, MAIN_RED).unwrap_or_default()),
                ),
            ));
        }
        return Some(Decision::Act(Action {
            rule: RuleId::CI_NOTE,
            idempotency_key: format!("ci_note:main_red:{}@{head}:main:{}", pr_label(s), main.sha),
            reason: format!(
                "held: main is red ({} at {}); {names} also fails there",
                main.branch,
                short(&main.sha)
            ),
            kind: ActionKind::HoldCiMainRed {
                branch: main.branch.clone(),
                main_sha: main.sha.clone(),
                failing: all_failing,
            },
        }));
    }
    let m = held?;
    let held_main = mark_str(m, MAIN_RED).unwrap_or_default();
    let held_names = held_names(m);
    if main.is_red() {
        // Main is still red, but the PR now fails a check main settled without failing:
        // its own failure. A check main has not reported, or is still running, is no
        // evidence either way, so the hold stays.
        if all_failing.iter().any(|f| main.settled_ok(f)) {
            return None;
        }
        if let Some(d) = extend_hold(s, m, &all_failing, &red_on_main) {
            return Some(d);
        }
        return Some(Decision::satisfied(
            RuleId::CI_NOTE,
            format!(
                "held: main is red ({} at {}); waiting for main's result on the PR's other \
                 failing checks (held since {} at {})",
                main.branch,
                short(&main.sha),
                mark_str(m, BRANCH).unwrap_or(&main.branch),
                short(held_main),
            ),
        ));
    }
    // A failure the hold does not cover that main clearly does not have (the check settled
    // without failing on main's head) is the PR's own: it gets the usual note while main's
    // other checks still run.
    if all_failing
        .iter()
        .any(|f| !held_names.contains(&f.as_str()) && main.settled_ok(f))
    {
        return None;
    }
    if !main.is_fixed(&held_names) {
        return Some(Decision::skip(
            RuleId::CI_NOTE,
            format!(
                "held: main was red at {}; waiting for CI on {} at {} to pass",
                short(held_main),
                main.branch,
                short(&main.sha)
            ),
        ));
    }
    let base = s.change.target_branch.clone();
    let restack = match parent {
        Some(p) => format!("; stacked on open parent PR #{p} (`{base}`): restack onto it"),
        None => String::new(),
    };
    Some(Decision::Act(Action {
        rule: RuleId::CI_NOTE,
        idempotency_key: format!("ci_note:main_fixed:{}@{head}:main:{held_main}", pr_label(s)),
        reason: format!(
            "main is fixed ({} green at {}): the held failure on head {} needs an update and \
             a CI run{restack}",
            main.branch,
            short(&main.sha),
            short(head)
        ),
        kind: ActionKind::NoteMainFixed {
            branch: main.branch.clone(),
            main_sha: main.sha.clone(),
            failing,
            base,
            parent,
        },
    }))
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;
    use uuid::Uuid;

    use super::*;
    use crate::delivery::engine::decide::tests::{NOW, ctx};
    use crate::delivery::engine::decide::{RuleContext, TaskLink, decide as decide_all};
    use crate::delivery::engine::model::{Check, Checks, MainView};
    use crate::delivery::engine::registry::RuleRegistry;
    use crate::delivery::engine::review::tests::snapshot;
    use crate::domain::TaskStatus;
    use crate::store::PrKey;

    const HEAD: &str = "aaaaaaaa1";

    /// `decide` for a PR without an open stacked parent.
    fn decide(s: &PrSnapshot, marks: &[EngineMark]) -> Option<Decision> {
        super::decide(s, marks, None)
    }

    fn check(name: &str, state: CheckState, required: bool) -> Check {
        Check {
            name: name.into(),
            source: None,
            state,
            required,
            url: None,
        }
    }

    fn main_at(sha: &str, rollup: CheckRollup, items: Vec<Check>) -> MainView {
        MainView {
            branch: "main".into(),
            sha: sha.into(),
            required: items
                .iter()
                .filter(|c| c.required)
                .map(|c| c.name.clone())
                .collect(),
            checks: Checks {
                rollup,
                items,
                complete: true,
            },
        }
    }

    fn red_main() -> MainView {
        main_at(
            "mmmmmmmm1",
            CheckRollup::Failing,
            vec![
                check("test", CheckState::Failing, false),
                check("lint", CheckState::Passing, false),
            ],
        )
    }

    fn green_main() -> MainView {
        main_at(
            "mmmmmmmm2",
            CheckRollup::Passing,
            vec![
                check("test", CheckState::Passing, false),
                check("lint", CheckState::Passing, false),
            ],
        )
    }

    /// PR #7 at `HEAD`, CI failing on `failing`, with `main`.
    fn pr(failing: &[&str], main: Option<MainView>) -> PrSnapshot {
        let mut s = snapshot(HEAD);
        s.checks.rollup = CheckRollup::Failing;
        s.checks.items = failing
            .iter()
            .map(|n| check(n, CheckState::Failing, false))
            .chain([check("build", CheckState::Passing, false)])
            .collect();
        s.main = main;
        s
    }

    fn hold_mark(s: &PrSnapshot, head: &str, main_sha: &str) -> EngineMark {
        EngineMark {
            key: s.key(),
            head_sha: head.into(),
            rule: MARK_RULE.into(),
            detail: mark_detail(
                "main",
                main_sha,
                &["test".into()],
                datetime!(2026-12-09 11:00 UTC),
            ),
            created_at: datetime!(2026-12-09 11:00 UTC),
        }
    }

    fn ci_note(s: &PrSnapshot, marks: &[EngineMark], c: &RuleContext) -> Decision {
        decide_all(&RuleRegistry::builtin(), s, marks, c, NOW)
            .into_iter()
            .find(|d| d.rule() == RuleId::CI_NOTE)
            .unwrap()
    }

    #[test]
    fn a_failure_main_also_has_is_held_not_noted() {
        let s = pr(&["test"], Some(red_main()));
        let Some(Decision::Act(a)) = decide(&s, &[]) else {
            panic!("expected a hold")
        };
        assert_eq!(
            a.kind,
            ActionKind::HoldCiMainRed {
                branch: "main".into(),
                main_sha: "mmmmmmmm1".into(),
                failing: vec!["test".into()],
            }
        );
        assert!(!a.kind.forge_write() && a.kind.needs_open_pr());
        assert_eq!(
            a.idempotency_key,
            "ci_note:main_red:github.com/acme/web#7@aaaaaaaa1:main:mmmmmmmm1"
        );
        assert_eq!(
            a.reason,
            "held: main is red (main at mmmmmmm); test also fails there"
        );
        // Through the rule: no CI-failing note.
        let d = ci_note(&s, &[], &ctx(TaskStatus::Claimed));
        assert!(
            matches!(&d, Decision::Act(a) if a.kind.word() == "hold_ci_main_red"),
            "{d:?}"
        );
    }

    #[test]
    fn a_failure_in_a_check_green_on_main_still_wakes() {
        for failing in [&["lint"][..], &["test", "lint"][..]] {
            let s = pr(failing, Some(red_main()));
            assert_eq!(decide(&s, &[]), None, "{failing:?}");
            let d = ci_note(&s, &[], &ctx(TaskStatus::Claimed));
            assert!(
                matches!(&d, Decision::Act(a) if a.kind.word() == "note_ci_failing"),
                "{failing:?}: {d:?}"
            );
        }
        // A failure with no check names, or a check list cut short, cannot be matched.
        let mut s = pr(&[], Some(red_main()));
        s.checks.items.clear();
        assert_eq!(decide(&s, &[]), None);
        let mut s = pr(&["test"], Some(red_main()));
        s.checks.complete = false;
        assert_eq!(decide(&s, &[]), None);
    }

    #[test]
    fn every_failing_check_is_held_but_only_the_first_few_are_shown() {
        let names = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let main = main_at(
            "mmmmmmmm1",
            CheckRollup::Failing,
            names
                .iter()
                .map(|n| check(n, CheckState::Failing, false))
                .collect(),
        );
        let Some(Decision::Act(a)) = decide(&pr(&names, Some(main.clone())), &[]) else {
            panic!("expected a hold")
        };
        let ActionKind::HoldCiMainRed { failing, .. } = &a.kind else {
            panic!("{a:?}")
        };
        // The hold keeps every name; the reason shows the first few.
        assert_eq!(failing.len(), names.len());
        assert!(!a.reason.contains("t6"), "{}", a.reason);
        // A sixth failure main does not have is the PR's own: it wakes.
        let mut seven = names.to_vec();
        seven.push("own");
        assert_eq!(decide(&pr(&seven, Some(main)), &[]), None);
        // Main is not fixed while a held check past the first few has not reported there.
        let s = pr(&names, None);
        let mark = EngineMark {
            detail: mark_detail("main", "mmmmmmmm1", failing, NOW),
            ..hold_mark(&s, HEAD, "mmmmmmmm1")
        };
        let partial = main_at(
            "mmmmmmmm2",
            CheckRollup::Pending,
            names[..MAX_FAILING_NAMES]
                .iter()
                .map(|n| check(n, CheckState::Passing, false))
                .collect(),
        );
        let d = decide(&pr(&names, Some(partial)), std::slice::from_ref(&mark)).unwrap();
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
    }

    #[test]
    fn without_main_or_with_main_green_nothing_is_held() {
        assert_eq!(decide(&pr(&["test"], None), &[]), None);
        assert_eq!(decide(&pr(&["test"], Some(green_main())), &[]), None);
        // Passing CI on the PR: nothing to hold.
        let mut s = pr(&[], Some(red_main()));
        s.checks.rollup = CheckRollup::Passing;
        assert_eq!(decide(&s, &[]), None);
    }

    #[test]
    fn only_required_checks_make_main_red_when_some_are_required() {
        let main = main_at(
            "mmmmmmmm1",
            CheckRollup::Failing,
            vec![
                check("test", CheckState::Failing, false),
                check("build", CheckState::Passing, true),
            ],
        );
        assert!(!main.is_red() && main.is_green());
        assert_eq!(decide(&pr(&["test"], Some(main)), &[]), None);
        let main = main_at(
            "mmmmmmmm1",
            CheckRollup::Failing,
            vec![check("test", CheckState::Failing, true)],
        );
        assert!(main.is_red());
    }

    #[test]
    fn incomplete_main_check_or_ruleset_evidence_is_not_green_even_if_rollup_passes() {
        let s = pr(&["test"], None);
        let marks = [hold_mark(&s, HEAD, "mmmmmmmm1")];
        let mut cut = main_at(
            "mmmmmmmm2",
            CheckRollup::Failing,
            vec![check("test", CheckState::Passing, true)],
        );
        cut.checks.complete = false;
        assert!(!cut.is_red() && !cut.is_green());
        let d = decide(&pr(&["test"], Some(cut.clone())), &marks).unwrap();
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        cut.checks.rollup = CheckRollup::Passing;
        assert!(!cut.is_green());
    }

    #[test]
    fn a_main_head_without_ci_yet_is_not_fixed() {
        // Main moved to a commit whose CI has not reported anything: no rollup, no checks.
        // That is not evidence that main is fixed, so the hold continues.
        let s = pr(&["test"], None);
        let marks = [hold_mark(&s, HEAD, "mmmmmmmm1")];
        let empty = main_at("mmmmmmmm2", CheckRollup::None, vec![]);
        assert!(!empty.is_green());
        let d = decide(&pr(&["test"], Some(empty)), &marks).unwrap();
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert!(d.reason().contains("waiting for CI on main"), "{d:?}");
        // Checks that started but have not settled are not evidence either.
        let running = main_at(
            "mmmmmmmm2",
            CheckRollup::Pending,
            vec![check("build", CheckState::Passing, false)],
        );
        let d = decide(&pr(&["test"], Some(running)), &marks).unwrap();
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
    }

    #[test]
    fn main_is_fixed_on_positive_evidence_only() {
        let s = pr(&["test"], None);
        let marks = [hold_mark(&s, HEAD, "mmmmmmmm1")];
        let nudged = |main: MainView| {
            matches!(
                decide(&pr(&["test"], Some(main)), &marks),
                Some(Decision::Act(Action {
                    kind: ActionKind::NoteMainFixed { .. },
                    ..
                }))
            )
        };
        // The combined status settled to success.
        assert!(nudged(green_main()));
        // Every required check passes, though an optional one still runs.
        assert!(nudged(main_at(
            "mmmmmmmm2",
            CheckRollup::Pending,
            vec![
                check("test", CheckState::Passing, true),
                check("docs", CheckState::Pending, false),
            ],
        )));
        // No required checks: the check that failed before passes now, the rest still run.
        assert!(nudged(main_at(
            "mmmmmmmm2",
            CheckRollup::Pending,
            vec![
                check("test", CheckState::Passing, false),
                check("docs", CheckState::Pending, false),
            ],
        )));
        // ... but not when that check has not reported on the new head.
        assert!(!nudged(main_at(
            "mmmmmmmm2",
            CheckRollup::Pending,
            vec![check("docs", CheckState::Pending, false)],
        )));
        // Protection requires `build` and `test`: `build` passing alone is not enough while
        // the held `test` has not reported on the new head.
        let mut partial = main_at(
            "mmmmmmmm2",
            CheckRollup::Pending,
            vec![check("build", CheckState::Passing, true)],
        );
        partial.required = vec!["build".into(), "test".into()];
        assert!(!partial.is_green());
        assert!(!nudged(partial.clone()));
        // ... nor a held check passing while a required one still has not reported.
        partial
            .checks
            .items
            .push(check("test", CheckState::Passing, false));
        partial.required = vec!["build".into(), "deploy".into()];
        assert!(!nudged(partial.clone()));
        // Once every required check reported and passed, main is fixed.
        partial
            .checks
            .items
            .push(check("deploy", CheckState::Passing, true));
        assert!(partial.is_green());
        assert!(nudged(partial));
    }

    #[test]
    fn a_failure_main_passes_gets_through_a_hold() {
        // `test` is held as main's; a rerun adds `lint`, which main passes while its `test`
        // is still running: `lint` is the PR's own, so the usual CI note goes out.
        let s = pr(&["test", "lint"], None);
        let marks = [hold_mark(&s, HEAD, "mmmmmmmm1")];
        let pending = main_at(
            "mmmmmmmm2",
            CheckRollup::Pending,
            vec![
                check("test", CheckState::Pending, false),
                check("lint", CheckState::Passing, false),
            ],
        );
        let s = pr(&["test", "lint"], Some(pending.clone()));
        assert_eq!(decide(&s, &marks), None);
        let d = ci_note(&s, &marks, &ctx(TaskStatus::Claimed));
        assert!(
            matches!(&d, Decision::Act(a) if a.kind.word() == "note_ci_failing"),
            "{d:?}"
        );
        // Only shared or still-running failures: held.
        let s = pr(&["test"], Some(pending));
        assert!(matches!(decide(&s, &marks), Some(Decision::Skip { .. })));
    }

    #[test]
    fn newly_shared_failures_join_an_existing_hold() {
        // `test` is held; a rerun on the same head also fails `lint`, which main fails too.
        let both = |sha: &str, test: CheckState, lint: CheckState, rollup| {
            main_at(
                sha,
                rollup,
                vec![check("test", test, false), check("lint", lint, false)],
            )
        };
        let red = both(
            "mmmmmmmm2",
            CheckState::Failing,
            CheckState::Failing,
            CheckRollup::Failing,
        );
        let s = pr(&["test", "lint"], Some(red));
        let marks = [hold_mark(&s, HEAD, "mmmmmmmm1")];
        let Some(Decision::Act(a)) = decide(&s, &marks) else {
            panic!("expected the hold to grow")
        };
        assert_eq!(
            a.kind,
            ActionKind::HoldCiMainRed {
                branch: "main".into(),
                main_sha: "mmmmmmmm1".into(),
                failing: vec!["test".into(), "lint".into()],
            },
            "keeps the original main head, adds `lint`"
        );
        assert!(
            a.reason.contains("lint also fails there now"),
            "{}",
            a.reason
        );
        // Once grown, the same reads add nothing.
        let grown = [EngineMark {
            detail: mark_detail("main", "mmmmmmmm1", &["test".into(), "lint".into()], NOW),
            ..hold_mark(&s, HEAD, "mmmmmmmm1")
        }];
        assert!(matches!(
            decide(&s, &grown),
            Some(Decision::Satisfied { .. })
        ));
        // Main passes `test` but `lint` still runs: not fixed while `lint` is held.
        let half = both(
            "mmmmmmmm3",
            CheckState::Passing,
            CheckState::Pending,
            CheckRollup::Pending,
        );
        let d = decide(&pr(&["test", "lint"], Some(half)), &grown).unwrap();
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        // Both pass: the nudge.
        let fixed = both(
            "mmmmmmmm3",
            CheckState::Passing,
            CheckState::Passing,
            CheckRollup::Passing,
        );
        assert!(matches!(
            decide(&pr(&["test", "lint"], Some(fixed)), &grown),
            Some(Decision::Act(Action {
                kind: ActionKind::NoteMainFixed { .. },
                ..
            }))
        ));
    }

    #[test]
    fn a_held_head_stays_held_while_main_is_red() {
        let s = pr(&["test"], Some(red_main()));
        let marks = [hold_mark(&s, HEAD, "mmmmmmmm0")];
        let d = decide(&s, &marks).unwrap();
        assert!(matches!(d, Decision::Satisfied { .. }), "{d:?}");
        assert!(d.reason().starts_with("held: main is red"), "{d:?}");
        // Main's CI is running on a new head: still held, waiting.
        let pending = main_at(
            "mmmmmmmm2",
            CheckRollup::Pending,
            vec![check("test", CheckState::Pending, false)],
        );
        let s = pr(&["test"], Some(pending));
        let d = decide(&s, &marks).unwrap();
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert!(d.reason().contains("waiting for CI on main"), "{d:?}");
        // Main still red, but the PR now fails a check main passes: its own note.
        let s = pr(&["test", "lint"], Some(red_main()));
        assert_eq!(decide(&s, &marks), None);
        // ... but not a check main has not reported or is still running: still held.
        let s = pr(&["test", "e2e"], Some(red_main()));
        let d = decide(&s, &marks).unwrap();
        assert!(matches!(d, Decision::Satisfied { .. }), "{d:?}");
        assert!(d.reason().starts_with("held: main is red"), "{d:?}");
        let mut running = red_main();
        running
            .checks
            .items
            .push(check("e2e", CheckState::Pending, false));
        let s = pr(&["test", "e2e"], Some(running));
        assert!(matches!(
            decide(&s, &marks),
            Some(Decision::Satisfied { .. })
        ));
    }

    #[test]
    fn main_turning_green_nudges_the_held_head_once_per_red_spell() {
        let s = pr(&["test"], Some(green_main()));
        let marks = [hold_mark(&s, HEAD, "mmmmmmmm1")];
        let Some(Decision::Act(a)) = decide(&s, &marks) else {
            panic!("expected the nudge")
        };
        assert_eq!(
            a.kind,
            ActionKind::NoteMainFixed {
                branch: "main".into(),
                main_sha: "mmmmmmmm2".into(),
                failing: vec!["test".into()],
                base: "main".into(),
                parent: None,
            }
        );
        // Keyed on the held main head, so a later green main head is the same nudge.
        assert_eq!(
            a.idempotency_key,
            "ci_note:main_fixed:github.com/acme/web#7@aaaaaaaa1:main:mmmmmmmm1"
        );
        let mut later = green_main();
        later.sha = "mmmmmmmm3".into();
        let s2 = pr(&["test"], Some(later));
        let Some(Decision::Act(b)) = decide(&s2, &marks) else {
            panic!("expected the nudge")
        };
        assert_eq!(a.idempotency_key, b.idempotency_key);
        // A mark on another head (the PR moved on) does not hold or nudge this one.
        let other = [hold_mark(&s, "bbbbbbbb2", "mmmmmmmm1")];
        assert_eq!(decide(&s, &other), None);
        // Nor does another rule's mark at the head.
        let mut review = hold_mark(&s, HEAD, "mmmmmmmm1");
        review.rule = "review_round".into();
        assert_eq!(decide(&s, &[review]), None);
    }

    #[test]
    fn a_stacked_pr_is_told_to_restack_onto_its_open_parent() {
        // PR #7 is stacked on open PR #5 (`feat/parent`); main was red and is green now.
        let mut s = pr(&["test"], Some(green_main()));
        s.change.target_branch = "feat/parent".into();
        let marks = [hold_mark(&s, HEAD, "mmmmmmmm1")];
        let mut parent = snapshot("ppppppp1");
        parent.change.number = 5;
        parent.change.source_branch = "feat/parent".into();
        let nudge = |parents: &[PrSnapshot]| {
            let c = RuleContext {
                parents,
                ..ctx(TaskStatus::Claimed)
            };
            match ci_note(&s, &marks, &c) {
                Decision::Act(a) => a,
                d => panic!("{d:?}"),
            }
        };
        let a = nudge(std::slice::from_ref(&parent));
        let ActionKind::NoteMainFixed {
            base, parent: p, ..
        } = &a.kind
        else {
            panic!("{a:?}")
        };
        assert_eq!((base.as_str(), *p), ("feat/parent", Some(5)));
        assert!(a.reason.contains("open parent PR #5"), "{}", a.reason);
        // A merged parent is no longer one to restack onto.
        parent.change.state = crate::delivery::engine::model::CrState::Merged;
        let a = nudge(std::slice::from_ref(&parent));
        assert!(
            matches!(a.kind, ActionKind::NoteMainFixed { parent: None, .. }),
            "{a:?}"
        );
    }

    #[test]
    fn keys_carry_the_task_and_repo_identity() {
        let s = pr(&["test"], Some(red_main()));
        let key_for = |task_id: Uuid, s: &PrSnapshot| {
            let c = RuleContext {
                task: Some(TaskLink {
                    task_id,
                    status: TaskStatus::Claimed,
                    stage: None,
                    completed_at: None,
                    live_children: 0,
                    expected_prs: None,
                    specs_pending: None,
                }),
                ..ctx(TaskStatus::Claimed)
            };
            match ci_note(s, &[], &c) {
                Decision::Act(a) => a.idempotency_key,
                d => panic!("{d:?}"),
            }
        };
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        assert_eq!(
            key_for(a, &s),
            format!("ci_note:main_red:github.com/acme/web#7@aaaaaaaa1:main:mmmmmmmm1:task:{a}")
        );
        assert_ne!(key_for(a, &s), key_for(b, &s));
        let mut other_repo = s.clone();
        other_repo.repo.path = "acme/api".into();
        assert_ne!(key_for(a, &s), key_for(a, &other_repo));
    }

    #[test]
    fn one_repos_red_main_never_holds_anothers_pr() {
        // Two repositories (two projects), the same check name: acme/web's main is red,
        // acme/api's is green. Each PR is decided on its own snapshot's main only, and a
        // hold mark is keyed by its PR, so the api PR is noted as usual.
        let web = pr(&["test"], Some(red_main()));
        let mut api = pr(&["test"], Some(green_main()));
        api.repo.path = "acme/api".into();
        assert!(matches!(decide(&web, &[]), Some(Decision::Act(_))));
        assert_eq!(decide(&api, &[]), None);
        let d = ci_note(&api, &[], &ctx(TaskStatus::Claimed));
        assert!(
            matches!(&d, Decision::Act(a) if a.kind.word() == "note_ci_failing"),
            "{d:?}"
        );
        // A mark rules read is the decided PR's own (`engine_marks` is per PR key); the
        // matcher also checks the head, so even a stray one for another PR's head is ignored.
        let stray = EngineMark {
            key: PrKey {
                repo_path: "acme/web".into(),
                ..api.key()
            },
            ..hold_mark(&web, "ffffffff9", "mmmmmmmm1")
        };
        assert_eq!(decide(&api, &[stray]), None);
    }

    #[test]
    fn main_view_round_trips_and_old_snapshots_decode_without_it() {
        let s = pr(&["test"], Some(red_main()));
        let back: PrSnapshot = serde_json::from_value(s.to_json()).unwrap();
        assert_eq!(back, s);
        let mut old = s.to_json();
        old.as_object_mut().unwrap().remove("main");
        let back: PrSnapshot = serde_json::from_value(old).unwrap();
        assert_eq!(back.main, None);
        assert!(
            !pr(&["test"], None)
                .to_json()
                .as_object()
                .unwrap()
                .contains_key("main")
        );
    }
}
