//! Guardrail checks in the UI (docs/guardrails.md): the task page's Checks panel (the
//! newest `axl check` run, compared with the pushed head) and the metrics page's per-rule
//! anchors. Rule ids and reasons come from the agent's machine and render as escaped text.

use std::collections::HashMap;

use serde_json::Value;
use time::OffsetDateTime;

use super::task_page::Stamp;
use crate::domain::{Task, TaskEvent, TaskEventKind, TaskId, TaskPr, TaskStatus};
use crate::http::AppState;
use crate::store::StoreResult;

/// Batch the board's spec waits for claimed cards with open PRs.
pub async fn specs_waits(
    store: &dyn crate::store::Store,
    tasks: &[Task],
    prs: &[TaskPr],
    settings: &crate::service::settings::AllEffective,
) -> StoreResult<HashMap<TaskId, Option<String>>> {
    let mut result: HashMap<TaskId, Option<String>> = tasks
        .iter()
        .filter(|task| task.status == TaskStatus::Claimed)
        .map(|task| (task.id, None))
        .collect();
    let mut prs_by_task: HashMap<TaskId, Vec<TaskPr>> = HashMap::new();
    for pr in prs {
        prs_by_task.entry(pr.task_id).or_default().push(pr.clone());
    }
    let heads: HashMap<TaskId, String> = tasks
        .iter()
        .filter(|task| {
            task.status == TaskStatus::Claimed
                && settings.get(Some(task.project_id)).auto_complete()
        })
        .filter_map(|task| {
            let pr = crate::store::current_pr(prs_by_task.get(&task.id)?)?;
            (pr.state == crate::domain::PrState::Open)
                .then_some(pr.head_sha.as_deref())
                .flatten()
                .map(|head| (task.id, head.trim().to_ascii_lowercase()))
        })
        .collect();
    if heads.is_empty() {
        return Ok(result);
    }

    let ids: Vec<TaskId> = heads.keys().copied().collect();
    // What `specs::approved` reads: the plans, their approvals and approved spec changes.
    let mut events = Vec::new();
    for kind in [
        TaskEventKind::PlanSubmitted,
        TaskEventKind::PlanApproved,
        TaskEventKind::SpecChangeProposed,
        TaskEventKind::SpecChangeApproved,
    ] {
        events.extend(store.task_events_of_kind(&ids, kind).await?);
    }
    events.sort_by_key(|event| (event.task_id, event.at, event.id));
    let checks = store
        .task_events_of_kind(&ids, TaskEventKind::Checked)
        .await?;

    for (task, head) in heads {
        let task_events: Vec<TaskEvent> = events
            .iter()
            .filter(|event| event.task_id == task)
            .cloned()
            .collect();
        let approved = crate::service::specs::approved(&task_events)
            .map(crate::service::specs::of)
            .unwrap_or_default();
        if approved.is_empty() {
            continue;
        }
        let check = checks
            .iter()
            .filter(|event| {
                event.task_id == task
                    && event
                        .payload
                        .as_ref()
                        .and_then(|payload| payload.get("head"))
                        .and_then(Value::as_str)
                        .is_some_and(|reported_head| reported_head.eq_ignore_ascii_case(&head))
            })
            .max_by_key(|event| (event.at, event.id));
        let statuses =
            crate::service::specs::outcomes(&approved, &crate::domain::short_id(task), check);
        result.insert(
            task,
            crate::service::specs::pending_with_reason(
                &statuses,
                &crate::domain::short_id(task),
                &head,
                check,
            ),
        );
    }
    Ok(result)
}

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
