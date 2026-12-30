//! Guardrail results (docs/guardrails.md): what the server records for an `axl check` run
//! (`POST /v1/checks`, a `checked` task event) and whether a recorded one lets
//! `task_complete` through under `guardrails.enforce`. `TaskService::record_check` and
//! `TaskService::complete` apply these rules.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::check::{Report, Status};
use crate::domain::TaskEvent;

/// The most rules one posted report may carry.
pub const MAX_RULES: usize = 200;
/// The longest rule id accepted.
const MAX_ID_CHARS: usize = 100;
/// The longest override reason accepted.
const MAX_REASON_CHARS: usize = 2000;
/// The longest `base_ref` accepted.
const MAX_REF_CHARS: usize = 200;

/// Why a local PR review record is refused.
pub fn validate_review(review: &Value) -> Result<(), &'static str> {
    let Some(object) = review.as_object() else {
        return Err("review must be an object");
    };
    if object.len() != 2 || !object.contains_key("reviewer") || !object.contains_key("outcome") {
        return Err("review must have reviewer and outcome");
    }
    if !matches!(
        object.get("reviewer").and_then(Value::as_str),
        Some("codex" | "claude")
    ) {
        return Err("reviewer must be codex or claude");
    }
    if !matches!(
        object.get("outcome").and_then(Value::as_str),
        Some("clean" | "findings")
    ) {
        return Err("outcome must be clean or findings");
    }
    Ok(())
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Why a posted report is refused (a trust boundary: the body comes from the agent's
/// machine), or `Ok` with its head in lower case.
pub fn validate(report: &Report) -> Result<String, &'static str> {
    let head = report.head.trim();
    if !is_sha(head) {
        return Err("head must be a full hex commit id");
    }
    if !is_sha(report.base.trim()) {
        return Err("base must be a full hex commit id");
    }
    if report.base_ref.chars().count() > MAX_REF_CHARS {
        return Err("base_ref is too long");
    }
    if report.rules.len() > MAX_RULES {
        return Err("too many rules");
    }
    for r in &report.rules {
        if r.id.trim().is_empty() || r.id.chars().count() > MAX_ID_CHARS {
            return Err("a rule id is empty or too long");
        }
        let reason = r.reason.as_deref().map(str::trim).unwrap_or("");
        if r.status == Status::Override && reason.is_empty() {
            return Err("an overridden rule needs a reason");
        }
        if reason.chars().count() > MAX_REASON_CHARS {
            return Err("a reason is too long");
        }
    }
    Ok(head.to_ascii_lowercase())
}

/// Whether the run lets `task_complete` through: no rule blocks, on a clean tree (a run on
/// uncommitted changes checked a tree that no push carries).
pub fn passes(report: &Report, dirty: bool) -> bool {
    !dirty && !report.blocked()
}

/// Each overridden rule's reason, by rule id.
pub fn reasons(report: &Report) -> BTreeMap<&str, &str> {
    report
        .rules
        .iter()
        .filter(|r| r.status == Status::Override)
        .filter_map(|r| Some((r.id.as_str(), r.reason.as_deref()?.trim())))
        .collect()
}

/// The `checked` event's payload: the report without its changed files and rule output.
pub fn payload(head: &str, report: &Report, dirty: bool) -> Value {
    let rules: Vec<Value> = report
        .rules
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "status": r.status,
                "exit_code": r.exit_code,
                "timed_out": r.timed_out,
                "duration_ms": r.duration_ms,
                "reason": r.reason.as_deref().map(str::trim),
            })
        })
        .collect();
    json!({
        "head": head,
        "base": report.base,
        "base_ref": report.base_ref,
        "dirty": dirty,
        "passed": passes(report, dirty),
        "rules": rules,
        "reasons": reasons(report),
    })
}

/// The `checked` event's note: the result in one line.
pub fn note(head: &str, report: &Report, dirty: bool) -> String {
    let count = |s: Status| report.rules.iter().filter(|r| r.status == s).count();
    format!(
        "axl check on {}{}: {} pass, {} overridden, {} blocking, {} skipped",
        short(head),
        if dirty {
            " with uncommitted changes"
        } else {
            ""
        },
        count(Status::Pass),
        count(Status::Override),
        count(Status::Block),
        count(Status::Skip)
    )
}

/// Whether a recorded `checked` event lets `task_complete` through.
pub fn event_passed(event: &TaskEvent) -> bool {
    event
        .payload
        .as_ref()
        .and_then(|p| p.get("passed"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub use crate::shared::text::short;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::RuleResult;

    fn report(rules: Vec<(&str, Status, Option<&str>)>) -> Report {
        Report {
            head: "A".repeat(40),
            base: "b".repeat(40),
            base_ref: "origin/main".into(),
            changed_files: vec!["src/x.rs".into()],
            rules: rules
                .into_iter()
                .map(|(id, status, reason)| RuleResult {
                    id: id.into(),
                    status,
                    exit_code: None,
                    timed_out: false,
                    duration_ms: 5,
                    reason: reason.map(str::to_string),
                    output: "noise".into(),
                    note: None,
                })
                .collect(),
        }
    }

    #[test]
    fn a_block_fails_and_an_override_passes_with_its_reason() {
        let r = report(vec![
            ("a", Status::Pass, None),
            ("b", Status::Override, Some(" docs only ")),
        ]);
        let head = validate(&r).unwrap();
        assert_eq!(head, "a".repeat(40));
        let p = payload(&head, &r, false);
        assert_eq!(p["passed"], true);
        assert_eq!(p["reasons"], json!({"b": "docs only"}));
        assert_eq!(p["rules"][1]["status"], "override");
        assert!(p["rules"][0].get("output").is_none());
        assert!(
            note(&head, &r, false).ends_with("1 pass, 1 overridden, 0 blocking, 0 skipped"),
            "{}",
            note(&head, &r, false)
        );
        // A run on uncommitted changes never passes its head.
        assert_eq!(payload(&head, &r, true)["passed"], false);
        let blocked = report(vec![("a", Status::Block, None)]);
        assert!(!passes(&blocked, false));
        assert_eq!(payload(&head, &blocked, false)["passed"], false);
    }

    #[test]
    fn bad_reports_are_refused() {
        let mut r = report(vec![("a", Status::Override, Some("  "))]);
        assert!(validate(&r).is_err());
        r.rules[0].reason = Some("why".into());
        assert!(validate(&r).is_ok());
        r.base = "main".into();
        assert!(validate(&r).is_err());
        r.base = "b".repeat(40);
        r.head = "abc".into();
        assert!(validate(&r).is_err());
        let r = report(vec![("", Status::Pass, None)]);
        assert!(validate(&r).is_err());
    }

    #[test]
    fn review_records_only_known_reviewers_and_outcomes() {
        assert!(validate_review(&json!({"reviewer":"codex","outcome":"clean"})).is_ok());
        assert!(validate_review(&json!({"reviewer":"claude","outcome":"findings"})).is_ok());
        assert!(validate_review(&json!({"reviewer":"other","outcome":"clean"})).is_err());
        assert!(validate_review(&json!({"reviewer":"codex","outcome":"unknown"})).is_err());
    }
}
