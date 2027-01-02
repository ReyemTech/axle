//! Guardrail checks in the UI (docs/guardrails.md): the task page's Checks panel (the
//! newest `axl check` run, compared with the pushed head) and the metrics page's per-rule
//! anchors. Rule ids and reasons come from the agent's machine and render as escaped text.

use time::OffsetDateTime;

use super::task_page::Stamp;
use crate::domain::Task;
use crate::http::AppState;
use crate::store::StoreResult;

/// One rule's outcome in a check.
pub struct RuleOutcome {
    pub id: String,
    /// The chip's kind (`check-pass`, `check-block`, …).
    pub kind: String,
    /// The outcome in words: passed, failed, overridden, skipped.
    pub word: String,
    pub reason: Option<String>,
    /// The rule's row on the metrics page.
    pub href: String,
}

/// The check the panel shows.
pub struct CheckView {
    pub head: String,
    pub base_ref: String,
    pub at: Stamp,
    pub passed: bool,
    /// Run on uncommitted changes: it never passes its head.
    pub dirty: bool,
    pub rules: Vec<RuleOutcome>,
}

/// The task page's Checks panel: shown once the task has a push or a recorded check.
pub struct ChecksPanel {
    /// The pushed head (short), when a push is recorded.
    pub head: Option<String>,
    /// `current` (the check is of the pushed head), `stale` (of another head), `none` (no
    /// check at all) or `unpushed` (a check, no push recorded).
    pub state: &'static str,
    pub check: Option<CheckView>,
}

/// The metrics page's anchor for a rule's row: the id with anything but letters, digits,
/// `-` and `_` replaced by `-`.
pub fn rule_anchor(id: &str) -> String {
    let slug: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("rule-{slug}")
}

/// An outcome's chip kind and words. The outcomes are `check::Status`; one this build does
/// not know shows its own word on a neutral chip.
fn outcome(status: &str) -> (String, String) {
    let word = match status {
        "pass" => "passed",
        "block" => "failed",
        "override" => "overridden",
        "skip" => "skipped",
        other => return ("check-other".into(), other.to_string()),
    };
    (format!("check-{status}"), word.to_string())
}

fn check_view(
    now: OffsetDateTime,
    c: crate::service::task_page::CheckRun,
    metrics: &str,
) -> CheckView {
    CheckView {
        head: c.head,
        base_ref: c.base_ref,
        at: Stamp::new(now, c.at),
        passed: c.passed,
        dirty: c.dirty,
        rules: c
            .rules
            .into_iter()
            .map(|r| {
                let (kind, word) = outcome(&r.status);
                RuleOutcome {
                    href: format!("{metrics}#{}", rule_anchor(&r.id)),
                    id: r.id,
                    kind,
                    word,
                    reason: r.reason,
                }
            })
            .collect(),
    }
}

/// The panel for `task`, or `None` when it has neither a push nor a check
/// (`service::task_page::checks`).
pub async fn panel(
    state: &AppState,
    task: &Task,
    now: OffsetDateTime,
) -> StoreResult<Option<ChecksPanel>> {
    let Some(c) = crate::service::task_page::checks(&*state.store, task.id).await? else {
        return Ok(None);
    };
    let metrics = format!("/ui/metrics?project={}", task.project_id);
    Ok(Some(ChecksPanel {
        head: c.head,
        state: c.state,
        check: c.check.map(|k| check_view(now, k, &metrics)),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_and_outcomes() {
        assert_eq!(rule_anchor("store_matrix"), "rule-store_matrix");
        assert_eq!(rule_anchor("a b/\"c\""), "rule-a-b--c-");
        assert_eq!(
            outcome("override"),
            ("check-override".into(), "overridden".into())
        );
        assert_eq!(outcome("asked"), ("check-other".into(), "asked".into()));
    }
}
