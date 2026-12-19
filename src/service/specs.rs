//! Acceptance specs: the behaviours a plan promises, each with the command that checks it.
//! They ride in the `plan_submitted` event's payload (`{"plan", "model", "specs"}`), so a new
//! plan replaces them and the human approves them with the plan. No table of their own.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::check::specs::Expect;
use crate::domain::{MessageId, TaskEvent, TaskEventKind};

/// At most this many specs on one plan.
pub const MAX_SPECS: usize = 20;
/// A spec name's longest length, in characters.
pub const NAME_MAX: usize = 60;
/// The longest `given`, `when`, `then` or `run`, in characters.
pub const TEXT_MAX: usize = 500;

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

/// The `plan_submitted` event of the plan the human approved last, from a task's history
/// (oldest first): the last one before the last `plan_approved`. An approval always names
/// the newest plan (`approve_plan_with` refuses a stale one), so this is the plan approved.
/// `None` when no plan was approved. Its specs are `of(event)`.
pub fn approved(events: &[TaskEvent]) -> Option<&TaskEvent> {
    let at = events
        .iter()
        .rposition(|e| e.kind == TaskEventKind::PlanApproved)?;
    events[..at]
        .iter()
        .rev()
        .find(|e| e.kind == TaskEventKind::PlanSubmitted)
}

/// A result reported by `axl check` for one acceptance spec.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Reported {
    #[serde(default)]
    pub file: Option<String>,
    pub name: String,
    pub run: String,
    pub expect: Expect,
    pub passed: bool,
    #[serde(default)]
    pub timed_out: bool,
}

/// The result of an approved spec at one commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Xfail,
    Xpass,
    Fail,
    Drift,
    Unreported,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Xfail => "xfail",
            Self::Xpass => "xpass",
            Self::Fail => "fail",
            Self::Drift => "drift",
            Self::Unreported => "unreported",
        }
    }
}

/// Join approved specs with their results from the latest clean check event.
pub fn outcomes(approved: &[Spec], file: &str, check: Option<&TaskEvent>) -> Vec<(String, Status)> {
    let reported: Vec<Reported> = check
        .and_then(|e| e.payload.as_ref())
        .filter(|p| p.get("dirty").and_then(serde_json::Value::as_bool) != Some(true))
        .and_then(|p| p.get("specs"))
        .and_then(|s| serde_json::from_value(s.clone()).ok())
        .unwrap_or_default();
    approved
        .iter()
        .map(|spec| {
            let report = reported
                .iter()
                .find(|r| r.name == spec.name && r.file.as_deref().is_none_or(|f| f == file));
            let status = match report {
                None => Status::Unreported,
                Some(r) if r.run.trim() != spec.run.trim() => Status::Drift,
                Some(r) if r.timed_out => Status::Fail,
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
