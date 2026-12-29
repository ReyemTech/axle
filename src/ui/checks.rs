//! Guardrail checks in the UI (docs/guardrails.md): the task page's Checks panel (the
//! newest `axl check` run, compared with the pushed head) and the metrics page's per-rule
//! anchors. Rule ids and reasons come from the agent's machine and render as escaped text.

use std::collections::HashMap;

use serde_json::Value;
use time::OffsetDateTime;

use super::task_page::Stamp;
use crate::domain::{Task, TaskEvent, TaskEventKind, TaskId, TaskPr, TaskStatus};
use crate::http::AppState;
use crate::service::guardrails::short;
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

fn check_view(now: OffsetDateTime, e: &TaskEvent, metrics: &str) -> CheckView {
    let p = e.payload.as_ref().unwrap_or(&Value::Null);
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let rules = p
        .get("rules")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|r| {
            let id = text(r, "id").unwrap_or_default();
            let (kind, word) = outcome(&text(r, "status").unwrap_or_default());
            RuleOutcome {
                href: format!("{metrics}#{}", rule_anchor(&id)),
                id,
                kind,
                word,
                reason: text(r, "reason").filter(|s| !s.is_empty()),
            }
        })
        .collect();
    CheckView {
        head: short(&text(p, "head").unwrap_or_default()).to_string(),
        base_ref: text(p, "base_ref").unwrap_or_default(),
        at: Stamp::new(now, e.at),
        passed: p.get("passed").and_then(Value::as_bool).unwrap_or(false),
        dirty: p.get("dirty").and_then(Value::as_bool).unwrap_or(false),
        rules,
    }
}

/// The panel for `task`, or `None` when it has neither a push nor a check. Two reads: the
/// task's `checked` events and its last push.
pub async fn panel(
    state: &AppState,
    task: &Task,
    now: OffsetDateTime,
) -> StoreResult<Option<ChecksPanel>> {
    let events = state
        .store
        .task_events_of_kind(&[task.id], TaskEventKind::Checked)
        .await?;
    let push = state.store.task_push(task.id).await?;
    let head_of = |e: &&TaskEvent| {
        e.payload
            .as_ref()
            .and_then(|p| p.get("head"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // Oldest first: the newest check, and the newest of the pushed head.
    let newest = events.last();
    let of_head = push.as_ref().and_then(|p| {
        events
            .iter()
            .rev()
            .find(|e| head_of(e).as_deref() == Some(&p.head))
    });
    let (state, shown) = match (&push, of_head, newest) {
        (None, _, None) => return Ok(None),
        (None, _, Some(e)) => ("unpushed", Some(e)),
        (Some(_), Some(e), _) => ("current", Some(e)),
        (Some(_), None, Some(e)) => ("stale", Some(e)),
        (Some(_), None, None) => ("none", None),
    };
    let metrics = format!("/ui/metrics?project={}", task.project_id);
    Ok(Some(ChecksPanel {
        head: push.map(|p| short(&p.head).to_string()),
        state,
        check: shown.map(|e| check_view(now, e, &metrics)),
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
