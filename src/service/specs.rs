//! Acceptance specs: the behaviours a plan promises, each with the command that checks it.
//! They ride in the `plan_submitted` event's payload (`{"plan", "model", "specs"}`), so a new
//! plan replaces them and the human approves them with the plan. No table of their own.
//!
//! `axl check` reports each spec's result with the commit it ran on (`POST /v1/checks`,
//! kept in the `checked` event). [`status`] joins the approved specs with the latest
//! report for a head; `task_complete` and auto-complete wait until each is `pass` or `xfail`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::check::specs::Expect;
use crate::domain::{MessageId, TaskEvent, TaskEventKind, TaskId};
use crate::store::{Store, StoreResult};

/// At most this many specs on one plan.
pub const MAX_SPECS: usize = 20;

pub use crate::shared::checks::Reported;
pub use crate::shared::text::{
    SPEC_MAX_REPORTED as MAX_REPORTED, SPEC_NAME_MAX as NAME_MAX, SPEC_TEXT_MAX as TEXT_MAX,
};

/// One acceptance spec: a behaviour in Given/When/Then and the command that checks it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Spec {
    /// Its id: lowercase letters, digits and `-`, at most 60 characters, unique in the plan.
    pub name: String,
    /// The starting state. One line, at most 500 characters.
    pub given: String,
    /// The action. One line, at most 500 characters.
    pub when: String,
    /// The expected outcome. One line, at most 500 characters.
    pub then: String,
    /// The shell command that checks it: exit 0 means it holds. One line, at most 500
    /// characters.
    pub run: String,
}

/// `specs` trimmed, or why they are refused: more than `MAX_SPECS`, a name outside
/// `[a-z0-9-]` or longer than `NAME_MAX`, a repeated name, or a blank, multi-line or too
/// long `given`/`when`/`then`/`run` (one line: no control or invisible characters, so no
/// hidden escapes or reordering).
pub fn validate(specs: Vec<Spec>) -> Result<Vec<Spec>, String> {
    if specs.len() > MAX_SPECS {
        return Err(format!("at most {MAX_SPECS} specs (got {})", specs.len()));
    }
    let mut out: Vec<Spec> = Vec::with_capacity(specs.len());
    for s in specs {
        let name = s.name.trim().to_string();
        if name.is_empty()
            || name.chars().count() > NAME_MAX
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(format!(
                "spec name `{}` must be 1 to {NAME_MAX} of a-z, 0-9 and -",
                s.name.escape_debug()
            ));
        }
        if out.iter().any(|o| o.name == name) {
            return Err(format!("spec name `{name}` is used twice"));
        }
        let line = |field: &str, text: String| {
            let text = text.trim().to_string();
            if text.is_empty()
                || text.chars().count() > TEXT_MAX
                || text
                    .chars()
                    .any(|c| c.is_control() || crate::mcp::invisible(c))
            {
                Err(format!(
                    "spec `{name}`: `{field}` must be one line of 1 to {TEXT_MAX} characters"
                ))
            } else {
                Ok(text)
            }
        };
        out.push(Spec {
            given: line("given", s.given)?,
            when: line("when", s.when)?,
            then: line("then", s.then)?,
            run: line("run", s.run)?,
            name,
        });
    }
    Ok(out)
}

/// The specs a `plan_submitted` event recorded (none for a plan without, or an event from
/// before specs).
pub fn of(event: &TaskEvent) -> Vec<Spec> {
    event
        .payload
        .as_ref()
        .and_then(|p| p.get("specs"))
        .and_then(|s| serde_json::from_value(s.clone()).ok())
        .unwrap_or_default()
}

/// The specs of plan `plan` from `event` (the task's newest `plan_submitted`), or none when
/// the event is about another plan.
pub fn of_plan(event: Option<&TaskEvent>, plan: MessageId) -> Vec<Spec> {
    event
        .filter(|e| e.payload.as_ref().and_then(|p| p["plan"].as_str()) == Some(&plan.to_string()))
        .map(of)
        .unwrap_or_default()
}

/// The event whose specs are the approved ones, from a task's history (oldest first): the
/// `spec_change_proposed` event the human approved last after the last `plan_approved`, else
/// the `plan_submitted` event of that plan (the last one before it). An approval always names
/// the newest plan (`approve_plan_with` refuses a stale one), so this is the plan approved; a
/// later re-plan's approval starts over from its own specs. `None` when no plan was approved.
/// Its specs are `of(event)`.
pub fn approved(events: &[TaskEvent]) -> Option<&TaskEvent> {
    let at = events
        .iter()
        .rposition(|e| e.kind == TaskEventKind::PlanApproved)?;
    let base = events[..at]
        .iter()
        .rev()
        .find(|e| e.kind == TaskEventKind::PlanSubmitted)?;
    let after = &events[at..];
    let change = after
        .iter()
        .rev()
        .find(|e| e.kind == TaskEventKind::SpecChangeApproved)
        .and_then(proposal_of)
        .and_then(|p| {
            after
                .iter()
                .find(|e| e.kind == TaskEventKind::SpecChangeProposed && e.id == p)
        });
    Some(change.unwrap_or(base))
}

/// The `spec_change_proposed` event waiting on the human: the newest one since the last plan
/// was submitted or approved and the last claim or release, unless a decision names it. A
/// newer proposal replaces an older one; a new plan or a new holder drops it.
pub fn pending_change(events: &[TaskEvent]) -> Option<&TaskEvent> {
    let from = events
        .iter()
        .rposition(|e| {
            matches!(
                e.kind,
                TaskEventKind::PlanApproved
                    | TaskEventKind::PlanSubmitted
                    | TaskEventKind::Claimed
                    | TaskEventKind::LeaseExpiredTakeover
                    | TaskEventKind::Released
                    | TaskEventKind::ForceReleased
            )
        })
        .map_or(0, |i| i + 1);
    let after = &events[from..];
    let i = after
        .iter()
        .rposition(|e| e.kind == TaskEventKind::SpecChangeProposed)?;
    let proposal = &after[i];
    let decided = after[i..].iter().any(|e| {
        matches!(
            e.kind,
            TaskEventKind::SpecChangeApproved | TaskEventKind::SpecChangeRejected
        ) && proposal_of(e) == Some(proposal.id)
    });
    (!decided).then_some(proposal)
}

/// The proposal a `spec_change_approved` or `spec_change_rejected` event decided.
pub fn proposal_of(event: &TaskEvent) -> Option<uuid::Uuid> {
    event
        .payload
        .as_ref()?
        .get("proposal")?
        .as_str()?
        .parse()
        .ok()
}

/// The reason a `spec_change_proposed` event gave (agent-written).
pub fn reason_of(event: &TaskEvent) -> String {
    event
        .payload
        .as_ref()
        .and_then(|p| p.get("reason"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// One spec that a change touches: both sides when it changed, only `new` when added, only
/// `old` when removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub name: String,
    pub old: Option<Spec>,
    pub new: Option<Spec>,
}

/// What `new` changes against `old`, matched by name: changed and added specs in `new`'s
/// order, then removed ones in `old`'s. Unchanged specs are left out.
pub fn diff(old: &[Spec], new: &[Spec]) -> Vec<Change> {
    let mut out: Vec<Change> = new
        .iter()
        .filter_map(|n| match old.iter().find(|o| o.name == n.name) {
            Some(o) if o == n => None,
            o => Some(Change {
                name: n.name.clone(),
                old: o.cloned(),
                new: Some(n.clone()),
            }),
        })
        .collect();
    out.extend(
        old.iter()
            .filter(|o| !new.iter().any(|n| n.name == o.name))
            .map(|o| Change {
                name: o.name.clone(),
                old: Some(o.clone()),
                new: None,
            }),
    );
    out
}

/// The longest reported `run` accepted, in characters.
const REPORTED_RUN_MAX: usize = 2000;

/// Why posted spec results are refused (they come from the agent's machine), or `Ok`.
pub fn validate_reported(specs: &[Reported]) -> Result<(), &'static str> {
    if specs.len() > MAX_REPORTED {
        return Err("too many specs");
    }
    for s in specs {
        if s.name.trim().is_empty() || s.name.chars().count() > NAME_MAX {
            return Err("a spec name is empty or too long");
        }
        if s.run.chars().count() > REPORTED_RUN_MAX {
            return Err("a spec run is too long");
        }
        if s.reason.as_ref().is_some_and(|r| r.chars().count() > 500) {
            return Err("a spec failure reason is too long");
        }
        if s.file
            .as_ref()
            .is_some_and(|f| f.chars().count() > NAME_MAX)
        {
            return Err("a spec file is too long");
        }
    }
    Ok(())
}

/// An approved spec's state at one head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// No mark, and it passes.
    Pass,
    /// Marked `expect = "fail"`, and it fails: not built yet, honestly marked.
    Xfail,
    /// Marked, but it passes: the mark is stale.
    Xpass,
    /// No mark, and it fails (or it timed out).
    Fail,
    /// The reported `run` is not the approved one.
    Drift,
    /// No clean `axl check` report of it for this head.
    Unreported,
}

impl Status {
    /// Whether it lets the task complete.
    pub fn ok(self) -> bool {
        matches!(self, Status::Pass | Status::Xfail)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Xfail => "xfail",
            Status::Xpass => "xpass",
            Status::Fail => "fail",
            Status::Drift => "drift",
            Status::Unreported => "unreported",
        }
    }
}

/// Each of `approved`'s state from `check`, the task's latest `checked` event for the head
/// (`Store::latest_check`); `file` is the task's short id. A run on uncommitted changes
/// reports nothing for the head.
pub fn outcomes(approved: &[Spec], file: &str, check: Option<&TaskEvent>) -> Vec<(String, Status)> {
    outcomes_for_file(approved, file, check, true)
}

/// [`outcomes`] for `file`; `allow_fileless` counts a report that names no file.
pub(crate) fn outcomes_for_file(
    approved: &[Spec],
    file: &str,
    check: Option<&TaskEvent>,
    allow_fileless: bool,
) -> Vec<(String, Status)> {
    let payload = check.and_then(|e| e.payload.as_ref());
    let reported: Vec<Reported> = payload
        .filter(|p| p.get("dirty").and_then(serde_json::Value::as_bool) != Some(true))
        .and_then(|p| p.get("specs"))
        .and_then(|s| serde_json::from_value(s.clone()).ok())
        .unwrap_or_default();
    approved
        .iter()
        .map(|spec| {
            let r = reported.iter().find(|r| {
                r.name == spec.name && r.file.as_deref().map_or(allow_fileless, |f| f == file)
            });
            let status = match r {
                None => Status::Unreported,
                Some(r) if r.run.trim() != spec.run.trim() => Status::Drift,
                Some(r) if r.timed_out || r.no_tests_matched => Status::Fail,
                Some(r) => match (r.expect, r.passed) {
                    (Expect::Pass, true) => Status::Pass,
                    (Expect::Pass, false) => Status::Fail,
                    (Expect::Fail, false) => Status::Xfail,
                    (Expect::Fail, true) => Status::Xpass,
                },
            };
            (spec.name.clone(), status)
        })
        .collect()
}

/// The first spec of `statuses` that holds the task back, as "spec `x` is fail at <head>".
pub fn pending(statuses: &[(String, Status)], head: &str) -> Option<String> {
    statuses.iter().find(|(_, s)| !s.ok()).map(|(name, s)| {
        format!(
            "spec `{name}` is {} at {}",
            s.as_str(),
            crate::service::guardrails::short(head)
        )
    })
}

/// `pending`, with the reported failure explanation when a failed check supplied one.
pub fn pending_with_reason(
    statuses: &[(String, Status)],
    file: &str,
    head: &str,
    check: Option<&TaskEvent>,
) -> Option<String> {
    let mut pending = pending(statuses, head)?;
    let name = statuses.iter().find(|(_, status)| !status.ok())?.0.as_str();
    let Some(reason) = check
        .and_then(|check| check.payload.as_ref())
        .and_then(|payload| payload.get("specs"))
        .and_then(serde_json::Value::as_array)
        .and_then(|specs| {
            specs.iter().find(|spec| {
                spec.get("name").and_then(serde_json::Value::as_str) == Some(name)
                    && spec
                        .get("file")
                        .and_then(serde_json::Value::as_str)
                        .is_none_or(|reported_file| reported_file == file)
            })
        })
        .and_then(|spec| spec.get("reason"))
        .and_then(serde_json::Value::as_str)
    else {
        return Some(pending);
    };
    if !reason.trim().is_empty() {
        pending.push_str(&format!(": {}", reason.trim()));
    }
    Some(pending)
}

/// The task's approved specs, each with its state at `head` (empty: no approved specs).
pub async fn status(
    store: &dyn Store,
    task: TaskId,
    head: &str,
) -> StoreResult<Vec<(String, Status)>> {
    let events = store.task_events(task).await?;
    let approved = approved(&events).map(of).unwrap_or_default();
    if approved.is_empty() {
        return Ok(Vec::new());
    }
    let head = head.trim().to_ascii_lowercase();
    let check = store.latest_check(task, &head).await?;
    Ok(outcomes(
        &approved,
        &crate::domain::short_id(task),
        check.as_ref(),
    ))
}

/// The explicit completion's spec gate. A parent push, when present, is authoritative.
pub(super) enum CompletionEvidence {
    OwnPush(String),
    Children {
        guards: Vec<crate::store::ChildSpecGuard>,
        sources: std::collections::BTreeMap<String, serde_json::Value>,
    },
}

pub(super) async fn completion_evidence(
    store: &dyn Store,
    task: TaskId,
) -> Result<Option<CompletionEvidence>, super::tasks::TaskError> {
    use super::tasks::TaskError;
    use crate::domain::{TaskStatus, short_id};
    use crate::store::{ChildSpecGuard, TaskFilter};

    let approved = approved(&store.task_events(task).await?)
        .map(of)
        .unwrap_or_default();
    if approved.is_empty() {
        return Ok(None);
    }
    let file = short_id(task);
    if let Some(push) = store.task_push(task).await? {
        let check = store.latest_check(task, &push.head).await?;
        let statuses = outcomes(&approved, &file, check.as_ref());
        if let Some(why) = pending(&statuses, &push.head) {
            return Err(TaskError::SpecsPending(why));
        }
        return Ok(Some(CompletionEvidence::OwnPush(push.head)));
    }
    let mut children = store
        .list_tasks(&TaskFilter {
            parent: Some(task),
            ..Default::default()
        })
        .await?;
    if children.is_empty() {
        return Err(TaskError::SpecsPending(
            "the task has approved acceptance specs and no recorded push".into(),
        ));
    }
    if let Some(child) = children
        .iter()
        .find(|child| !matches!(child.status, TaskStatus::Done | TaskStatus::Cancelled))
    {
        return Err(TaskError::SpecsPending(format!(
            "direct child {} is still {}",
            short_id(child.id),
            child.status.as_str()
        )));
    }
    children.sort_by_key(|child| child.id);
    let mut guards = Vec::with_capacity(children.len());
    let mut sources = std::collections::BTreeMap::new();
    for child in children {
        let push = store.task_push(child.id).await?;
        let check = match &push {
            Some(push) => store.latest_check(child.id, &push.head).await?,
            None => None,
        };
        if child.status == TaskStatus::Done
            && let (Some(push), Some(check)) = (&push, &check)
            && !push.unpushed
            && child_branch_matches_parent(&push.branch, &short_id(child.id), &file)
            && super::guardrails::event_passed(check)
        {
            // File-less reports can satisfy the reporting task itself, but cannot
            // identify another task's approved spec.
            for (name, status) in outcomes_for_file(&approved, &file, Some(check), false) {
                if status.ok() {
                    sources.entry(name).or_insert_with(|| serde_json::json!({
                        "child": child.id, "head": push.head, "check": check.id, "status":status,
                    }));
                }
            }
        }
        guards.push(ChildSpecGuard {
            child: child.id,
            status: child.status,
            version: child.version,
            push,
            check: check.map(|event| event.id),
        });
    }
    if let Some(missing) = approved
        .iter()
        .find(|spec| !sources.contains_key(&spec.name))
    {
        return Err(TaskError::SpecsPending(format!(
            "spec `{}` has no current passing evidence on a done direct child",
            missing.name
        )));
    }
    Ok(Some(CompletionEvidence::Children { guards, sources }))
}

fn child_branch_matches_parent(branch: &str, child: &str, parent: &str) -> bool {
    let Some((_, name)) = branch.rsplit_once('/') else {
        return false;
    };
    let prefix = format!("{child}-{parent}");
    name.strip_prefix(&prefix)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_branch_identity_is_exact_and_child_first() {
        assert!(child_branch_matches_parent(
            "feat/axl-00000001-axl-00000002-build",
            "axl-00000001",
            "axl-00000002"
        ));
        assert!(!child_branch_matches_parent(
            "feat/axl-00000002-axl-00000001-build",
            "axl-00000001",
            "axl-00000002"
        ));
        assert!(!child_branch_matches_parent(
            "feat/xaxl-00000001-axl-00000002-build",
            "axl-00000001",
            "axl-00000002"
        ));
        assert!(!child_branch_matches_parent(
            "feat/axl-00000001x-axl-00000002-build",
            "axl-00000001",
            "axl-00000002"
        ));
    }

    fn spec(name: &str) -> Spec {
        Spec {
            name: name.into(),
            given: "a task".into(),
            when: "it runs".into(),
            then: "it passes".into(),
            run: "cargo test".into(),
        }
    }

    #[test]
    fn validates_names_lines_and_count() {
        assert_eq!(validate(vec![spec(" ok-1 ")]).unwrap()[0].name, "ok-1");
        assert!(validate(vec![spec("Bad")]).is_err());
        assert!(validate(vec![spec("")]).is_err());
        assert!(validate(vec![spec(&"a".repeat(61))]).is_err());
        assert!(validate(vec![spec(&"a".repeat(60))]).is_ok());
        assert!(validate(vec![spec("a"), spec("a")]).is_err());
        let many: Vec<Spec> = (0..21).map(|i| spec(&format!("s{i}"))).collect();
        assert!(validate(many[..20].to_vec()).is_ok());
        assert!(validate(many).is_err());
        let mut two_lines = spec("x");
        two_lines.then = "a\nb".into();
        assert!(validate(vec![two_lines]).is_err());
        let mut long = spec("x");
        long.run = "é".repeat(501);
        assert!(validate(vec![long]).is_err());
        let mut escape = spec("x");
        escape.run = "ls\x1b[2K".into();
        assert!(validate(vec![escape]).is_err());
        let mut bidi = spec("x");
        bidi.run = "rm -rf \u{202e}/ tmp".into();
        assert!(validate(vec![bidi]).is_err());
        let mut blank = spec("x");
        blank.given = "  ".into();
        assert!(validate(vec![blank]).is_err());
    }

    #[test]
    fn approved_specs_come_from_the_approved_plan() {
        let task = crate::domain::TaskId::new();
        let event = |kind, specs: &[&str]| TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at: time::OffsetDateTime::UNIX_EPOCH,
            actor: crate::domain::Actor::Human,
            kind,
            note: None,
            payload: Some(serde_json::json!({
                "plan": MessageId::new(),
                "specs": specs.iter().map(|n| spec(n)).collect::<Vec<_>>(),
            })),
        };
        let names = |e: Option<&TaskEvent>| {
            e.map(|e| of(e).into_iter().map(|s| s.name).collect::<Vec<_>>())
        };
        let mut events = vec![event(TaskEventKind::PlanSubmitted, &["a"])];
        assert_eq!(names(approved(&events)), None);
        events.push(event(TaskEventKind::PlanSubmitted, &["b"]));
        events.push(event(TaskEventKind::PlanApproved, &[]));
        // A later plan under review does not change what was approved.
        events.push(event(TaskEventKind::PlanSubmitted, &["c"]));
        assert_eq!(names(approved(&events)), Some(vec!["b".to_string()]));
        // An event from before specs has none.
        events[1].payload = None;
        assert_eq!(names(approved(&events)), Some(vec![]));
    }

    #[test]
    fn approved_specs_follow_an_approved_change() {
        let task = crate::domain::TaskId::new();
        let event = |kind, payload: serde_json::Value| TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at: time::OffsetDateTime::UNIX_EPOCH,
            actor: crate::domain::Actor::Human,
            kind,
            note: None,
            payload: Some(payload),
        };
        let specs = |names: &[&str]| -> serde_json::Value {
            serde_json::json!(names.iter().map(|n| spec(n)).collect::<Vec<_>>())
        };
        let names = |events: &[TaskEvent]| {
            approved(events).map(|e| of(e).into_iter().map(|s| s.name).collect::<Vec<_>>())
        };
        let plan = |names: &[&str]| {
            event(
                TaskEventKind::PlanSubmitted,
                serde_json::json!({"plan": MessageId::new(), "specs": specs(names)}),
            )
        };
        let propose = |names: &[&str]| {
            event(
                TaskEventKind::SpecChangeProposed,
                serde_json::json!({"specs": specs(names), "reason": "the run was wrong"}),
            )
        };
        let decide = |kind, p: &TaskEvent| event(kind, serde_json::json!({"proposal": p.id}));
        let mut events = vec![
            plan(&["a"]),
            event(TaskEventKind::PlanApproved, serde_json::json!({})),
        ];
        // Pending: the plan's specs hold.
        let first = propose(&["a", "b"]);
        events.push(first.clone());
        assert_eq!(pending_change(&events).map(|e| e.id), Some(first.id));
        assert_eq!(names(&events), Some(vec!["a".to_string()]));
        // Rejected: still the plan's.
        events.push(decide(TaskEventKind::SpecChangeRejected, &first));
        assert!(pending_change(&events).is_none());
        assert_eq!(names(&events), Some(vec!["a".to_string()]));
        // A newer proposal replaces an older one; the approved one wins.
        let stale = propose(&["x"]);
        let second = propose(&["c"]);
        events.extend([stale, second.clone()]);
        assert_eq!(pending_change(&events).map(|e| e.id), Some(second.id));
        events.push(decide(TaskEventKind::SpecChangeApproved, &second));
        assert!(pending_change(&events).is_none());
        assert_eq!(names(&events), Some(vec!["c".to_string()]));
        // A later re-plan resets to that plan's specs once approved.
        events.push(plan(&["d"]));
        assert_eq!(names(&events), Some(vec!["c".to_string()]));
        events.push(event(TaskEventKind::PlanApproved, serde_json::json!({})));
        assert_eq!(names(&events), Some(vec!["d".to_string()]));
        // A new plan drops a pending proposal, and so does a new holder.
        events.push(propose(&["e"]));
        events.push(plan(&["f"]));
        assert!(pending_change(&events).is_none());
        events.push(event(TaskEventKind::PlanApproved, serde_json::json!({})));
        events.push(propose(&["g"]));
        assert!(pending_change(&events).is_some());
        events.push(event(
            TaskEventKind::LeaseExpiredTakeover,
            serde_json::json!({}),
        ));
        assert!(pending_change(&events).is_none());
    }

    #[test]
    fn diff_names_changed_added_and_removed_specs() {
        let mut changed = spec("b");
        changed.run = "cargo test other".into();
        let got = diff(
            &[spec("a"), spec("b"), spec("c")],
            &[spec("a"), changed.clone(), spec("d")],
        );
        let shape: Vec<_> = got
            .iter()
            .map(|c| (c.name.as_str(), c.old.is_some(), c.new.is_some()))
            .collect();
        assert_eq!(
            shape,
            [("b", true, true), ("d", false, true), ("c", true, false)]
        );
        assert_eq!(got[0].new.as_ref().unwrap().run, "cargo test other");
        assert!(diff(&[spec("a")], &[spec("a")]).is_empty());
    }

    #[test]
    fn outcomes_join_the_approved_specs_with_the_report() {
        let task = crate::domain::TaskId::new();
        let mut drifted = spec("drifted");
        drifted.run = "cargo test other".into();
        let approved = [
            spec("a"),
            spec("b"),
            spec("c"),
            spec("d"),
            spec("e"),
            spec("zero-tests"),
            drifted,
            spec("gone"),
        ];
        let r = |name: &str, expect: &str, passed: bool| serde_json::json!({"name": name, "run": " cargo test ", "expect": expect, "passed": passed});
        let mut timed_out = r("e", "fail", false);
        timed_out["timed_out"] = serde_json::json!(true);
        let mut zero_tests = r("zero-tests", "fail", false);
        zero_tests["no_tests_matched"] = serde_json::json!(true);
        let mut other_file = r("gone", "pass", true);
        other_file["file"] = serde_json::json!("axl-00000000");
        let check = |dirty: bool| TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at: time::OffsetDateTime::UNIX_EPOCH,
            actor: crate::domain::Actor::Human,
            kind: TaskEventKind::Checked,
            note: None,
            payload: Some(serde_json::json!({
                "dirty": dirty,
                "specs": [r("a", "pass", true), r("b", "fail", false), r("c", "fail", true),
                          r("d", "pass", false), timed_out, zero_tests, r("drifted", "pass", true), other_file],
            })),
        };
        let file = crate::domain::short_id(task);
        let got: Vec<Status> = outcomes(&approved, &file, Some(&check(false)))
            .into_iter()
            .map(|(_, s)| s)
            .collect();
        use Status::*;
        assert_eq!(
            got,
            [Pass, Xfail, Xpass, Fail, Fail, Fail, Drift, Unreported]
        );
        let statuses = outcomes(&approved, &file, Some(&check(false)));
        assert_eq!(
            pending(&statuses, &"f".repeat(40)).as_deref(),
            Some("spec `c` is xpass at ffffffffffff")
        );
        assert!(pending(&statuses[..2], "f").is_none());
        // A dirty run, or none, reports nothing.
        assert!(
            outcomes(&approved, &file, Some(&check(true)))
                .iter()
                .all(|(_, s)| *s == Unreported)
        );
        assert!(
            outcomes(&approved, &file, None)
                .iter()
                .all(|(_, s)| *s == Unreported)
        );
    }

    #[test]
    fn failure_reason_must_match_the_current_task_file() {
        let task = crate::domain::TaskId::new();
        let check = TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at: time::OffsetDateTime::UNIX_EPOCH,
            actor: crate::domain::Actor::Human,
            kind: TaskEventKind::Checked,
            note: None,
            payload: Some(serde_json::json!({
                "specs": [{
                    "file": "axl-87654321",
                    "name": "same-name",
                    "reason": "belongs to another task"
                }]
            })),
        };

        let pending = pending_with_reason(
            &[("same-name".into(), Status::Unreported)],
            "axl-12345678",
            &"a".repeat(40),
            Some(&check),
        );
        assert_eq!(
            pending.as_deref(),
            Some("spec `same-name` is unreported at aaaaaaaaaaaa")
        );
    }
}
