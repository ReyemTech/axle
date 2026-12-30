//! `pr_checklist` (`delivery.pr_checklist`, on by default): a verification checklist in the
//! linked PR's body, kept between [`START`] and [`END`] from facts at the PR's current head:
//! the task's approved specs and guardrails from its latest `checked` event there, the local
//! review (a worker receipt, else the event's `review`), the CI rollup and the review
//! threads. The head's short sha is in the head-tied lines, so a push unticks them.
//!
//! Cosmetic only: no gate reads it. The `pr_checklist` mark at the head holds the render's
//! digest (the same digest at the same head is satisfied, with no GitHub request), the head
//! CI was green at (the CI tick holds while CI is pending again at that head, so editing the
//! body cannot loop through CI), and whether the section was inserted or removed: once
//! someone removes it, it is never put back.

use sha2::{Digest, Sha256};

use super::{Action, ActionKind, Decision, RuleContext, RuleId, open_skip};
use crate::delivery::engine::model::{CheckRollup, PrSnapshot};
use crate::domain::{TaskEvent, TaskEventKind, TaskId};
use crate::store::{EngineMark, ReviewReceipt};

pub const RULE: &str = "pr_checklist";
pub const KIND: &str = "axle.pr_checklist";
pub const START: &str = "<!-- axl:verification:start -->";
pub const END: &str = "<!-- axl:verification:end -->";
/// GitHub's longest PR body, in characters.
pub const BODY_MAX: usize = 65_536;

/// What the checklist reads besides the snapshot: `delivery.pr_checklist` and the task's
/// facts at the PR's head.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChecklistFacts {
    pub enabled: bool,
    /// Approved specs that are ok at the head, of all approved; `None`: no approved specs.
    pub specs: Option<(usize, usize)>,
    /// Whether the latest `checked` event at the head passed; `None`: no check there.
    pub guardrails: Option<bool>,
    /// The local review at the head: reviewer and outcome (`clean`, `findings`).
    pub local_review: Option<(String, String)>,
}

/// The facts at `head` from the task's `events` (oldest first) and the PR's review
/// `receipts`.
pub fn facts(
    enabled: bool,
    events: &[TaskEvent],
    task: TaskId,
    head: &str,
    receipts: &[ReviewReceipt],
) -> ChecklistFacts {
    use crate::service::specs;
    let head = head.trim().to_ascii_lowercase();
    let check = events.iter().rev().find(|e| {
        e.kind == TaskEventKind::Checked
            && e.payload
                .as_ref()
                .and_then(|p| p.get("head"))
                .and_then(|h| h.as_str())
                == Some(head.as_str())
    });
    let approved = specs::approved(events).map(specs::of).unwrap_or_default();
    let specs = (!approved.is_empty()).then(|| {
        let outcomes = specs::outcomes(&approved, &crate::domain::short_id(task), check);
        (
            outcomes.iter().filter(|(_, s)| s.ok()).count(),
            outcomes.len(),
        )
    });
    let receipt = receipts
        .iter()
        .filter(|r| r.head_sha.eq_ignore_ascii_case(&head))
        .max_by_key(|r| r.created_at)
        .map(|r| {
            let outcome = if r.clean { "clean" } else { "findings" };
            (r.reviewer.to_string(), outcome.to_string())
        });
    // Step 2's `axl check --review` records `{"reviewer", "outcome"}` on the event.
    let recorded = check
        .and_then(|e| e.payload.as_ref())
        .and_then(|p| p.get("review"))
        .and_then(|r| {
            Some((
                r.get("reviewer")?.as_str()?.to_string(),
                r.get("outcome")?.as_str()?.to_string(),
            ))
        });
    ChecklistFacts {
        enabled,
        specs,
        guardrails: check.map(crate::service::guardrails::event_passed),
        local_review: receipt.or(recorded),
    }
}

fn sha7(head: &str) -> &str {
    head.get(..7).unwrap_or(head)
}

fn item(done: bool, text: String) -> String {
    format!("- [{}] {text}\n", if done { "x" } else { " " })
}

/// The section, markers included, for `s` with CI ticked or not.
pub fn render(s: &PrSnapshot, facts: &ChecklistFacts, ci: bool, marks: &[EngineMark]) -> String {
    let at = format!("`{}`", sha7(&s.change.head_sha));
    let mut out = format!(
        "{START}\n### Verification\n\nKept by Axle from facts at the PR's head; edits inside \
         this section are replaced.\n\n"
    );
    if let Some((ok, all)) = facts.specs {
        out += &item(ok == all, format!("Specs: {ok} of {all} pass at {at}"));
    }
    out += &match facts.guardrails {
        Some(true) => item(true, format!("Guardrails: `axl check` passed at {at}")),
        Some(false) => item(
            false,
            format!("Guardrails: `axl check` did not pass at {at}"),
        ),
        None => item(false, format!("Guardrails: no `axl check` at {at}")),
    };
    out += &match &facts.local_review {
        Some((who, outcome)) => item(
            outcome == "clean",
            format!("Local review: {who}, {outcome} at {at}"),
        ),
        None => item(false, format!("Local review: none recorded at {at}")),
    };
    out += &if ci {
        item(true, format!("CI: green at {at}"))
    } else {
        let word = match s.checks.rollup {
            CheckRollup::Failing => "failing",
            CheckRollup::None => "no checks",
            _ => "pending",
        };
        item(false, format!("CI: {word} at {at}"))
    };
    // An incomplete listing (a paging error, the page cap) may hide an open thread.
    out += &if !s.threads.complete {
        item(false, "Review threads: not fully read".to_string())
    } else if s.open_thread_counts(marks).0 == 0 {
        item(true, "Review threads: all resolved".to_string())
    } else {
        item(false, "Review threads: some are unresolved".to_string())
    };
    out + END
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn flag(marks: &[&EngineMark], field: &str) -> bool {
    marks
        .iter()
        .any(|m| m.detail.get(field).and_then(|v| v.as_bool()) == Some(true))
}

pub struct PrChecklist;

impl crate::delivery::engine::registry::Rule for PrChecklist {
    fn id(&self) -> &'static str {
        RULE
    }

    fn label(&self) -> &'static str {
        "PR verification checklist"
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext,
        _now: time::OffsetDateTime,
    ) -> Decision {
        let rule = RuleId(RULE);
        let facts = &ctx.delivery.checklist;
        if !facts.enabled {
            return Decision::skip(rule, "delivery.pr_checklist is off");
        }
        if ctx.task.is_none() {
            return Decision::skip(rule, "the checklist applies to PRs linked to a task");
        }
        if let Some(why) = open_skip(s, ctx) {
            return Decision::skip(rule, why);
        }
        let own: Vec<&EngineMark> = marks.iter().filter(|m| m.rule == RULE).collect();
        if flag(&own, "removed") {
            return Decision::skip(
                rule,
                "the verification section was removed from the PR body; Axle does not put it back",
            );
        }
        let head = &s.change.head_sha;
        // The last render written, whatever its head (`seq` counts them; a mark's
        // `created_at` stays at its first write): A → B → A must render A again.
        let seq = |m: &EngineMark| m.detail.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
        let latest = own.iter().copied().max_by_key(|m| (seq(m), m.created_at));
        let at_head = latest.filter(|m| m.head_sha.eq_ignore_ascii_case(head));
        let detail = |field: &str| at_head.and_then(|m| m.detail.get(field)?.as_str());
        // Sticky per head: green stays ticked while CI is pending again at the same head.
        let ci = s.checks.rollup == CheckRollup::Passing
            || (s.checks.rollup == CheckRollup::Pending
                && detail("ci_green_head").is_some_and(|h| h.eq_ignore_ascii_case(head)));
        let section = render(s, facts, ci, marks);
        let digest = hex(section.as_bytes());
        let previous = latest
            .and_then(|m| m.detail.get("action_key")?.as_str())
            .unwrap_or("initial");
        let unchanged = detail("digest") == Some(digest.as_str());
        let idempotency_key = if unchanged {
            previous.to_string()
        } else {
            format!(
                "pr-checklist:{}/{}#{}@{head}:{digest}:{}",
                s.repo.host,
                s.repo.path,
                s.change.number,
                &hex(previous.as_bytes())[..16]
            )
        };
        let action = Action {
            rule,
            kind: ActionKind::Custom {
                kind: KIND.to_string(),
                payload: serde_json::json!({
                    "section": section,
                    "digest": digest,
                    "ci_green_head": ci.then_some(head),
                    "inserted": flag(&own, "inserted"),
                    "seq": latest.map_or(0, seq) + 1,
                }),
            },
            idempotency_key,
            reason: "update the PR's verification checklist".to_string(),
        };
        if unchanged {
            Decision::satisfied_replaying(rule, "the verification checklist is current", action)
        } else {
            Decision::Act(action)
        }
    }
}

/// `body` (CRLF already normalised) with its section replaced by `section`, or `None` when it has
/// no section: no start marker, or no end marker after it.
pub fn replace_section(body: &str, section: &str) -> Option<String> {
    let start = body.find(START)?;
    let end = start + body[start..].find(END)? + END.len();
    Some(format!("{}{section}{}", &body[..start], &body[end..]))
}

/// `body` with `section` appended at its end.
pub fn append_section(body: &str, section: &str) -> String {
    if body.trim().is_empty() {
        section.to_string()
    } else {
        format!("{}\n\n{section}\n", body.trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_only_between_the_markers() {
        let body = format!("a\n{START}\nold\n{END}\nb");
        assert_eq!(replace_section(&body, "NEW").as_deref(), Some("a\nNEW\nb"));
        assert_eq!(replace_section("plain", "NEW"), None);
        assert_eq!(replace_section(&format!("{END} {START}"), "NEW"), None);
        assert_eq!(append_section("", "S"), "S");
        assert_eq!(append_section("x\n\n", "S"), "x\n\nS\n");
    }
}
