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
    /// The task whose specs `specs` counts when not this one's: a step's parent, `axl-…`.
    pub specs_of: Option<String>,
    /// Whether the latest `checked` event at the head passed; `None`: no check there.
    pub guardrails: Option<bool>,
    /// The local review at the head: reviewer and outcome (`clean`, `findings`).
    pub local_review: Option<(String, String)>,
    /// `delivery.pr_checklist_items`: the project's own items, after Axle's.
    pub items: Vec<ExtraItem>,
}

/// One `delivery.pr_checklist_items` entry. It renders unticked; a tick someone makes on
/// the PR is kept (the mark's `ticks`), across pushes unless `reset_on_push`. An item with
/// a `check` (`extension:<name>`) is ticked only by that extension's mark at the head
/// ([`ITEM_RULE_PREFIX`]`<id>`, `axle.pr_checklist_item`); a person's tick on it is dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ExtraItem {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub reset_on_push: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
}

/// The rule of the mark an extension's tick on an item writes: this, then the item id.
pub const ITEM_RULE_PREFIX: &str = "pr_checklist_item:";

/// Whether an extension ticked `item` (one with a `check`) at `head`: a mark of
/// [`ITEM_RULE_PREFIX`]`<id>` there from the extension the item names, with `ticked`.
fn extension_ticked(item: &ExtraItem, marks: &[EngineMark], head: &str) -> bool {
    let Some(name) = item
        .check
        .as_deref()
        .and_then(|c| c.strip_prefix("extension:"))
    else {
        return false;
    };
    let rule = format!("{ITEM_RULE_PREFIX}{}", item.id);
    marks.iter().any(|m| {
        m.rule == rule
            && m.head_sha.eq_ignore_ascii_case(head)
            && m.detail.get("ticked").and_then(|v| v.as_bool()) == Some(true)
            && m.detail.get("extension").and_then(|v| v.as_str()) == Some(name)
    })
}

/// The extra items' ticks a mark records: item id → the head its tick was first seen at.
pub type Ticks = std::collections::BTreeMap<String, String>;

const TAG_START: &str = "<!-- axl:item:";

/// The invisible tag that names an extra item's line.
pub fn item_tag(id: &str) -> String {
    format!("{TAG_START}{id} -->")
}

/// Whether `item` is ticked at `head` under the recorded `ticks`.
fn kept(item: &ExtraItem, ticks: &Ticks, head: &str) -> bool {
    ticks
        .get(&item.id)
        .is_some_and(|seen| !item.reset_on_push || seen.eq_ignore_ascii_case(head))
}

/// The ids of the extra items ticked in `body`'s verification section.
fn ticked_in(body: &str) -> std::collections::HashSet<String> {
    let section = body
        .find(START)
        .and_then(|start| body[start..].find(END).map(|end| &body[start..start + end]))
        .unwrap_or_default();
    section
        .lines()
        .filter(|l| l.starts_with("- [x]") || l.starts_with("- [X]"))
        .filter_map(|l| {
            let l = l.trim_end().strip_suffix(" -->")?;
            Some(l[l.rfind(TAG_START)? + TAG_START.len()..].to_string())
        })
        .collect()
}

/// The ticks to record at `head` once the PR `body` is read: each of `items` ticked there,
/// at the head its tick was first seen (`previous`, else `head`). A `reset_on_push` item is
/// unticked when the last render (`rendered_head`) was at another head, even if its tick
/// was never recorded (made after that render), or when its tick was seen at an older head.
pub fn ticks_after(
    items: &[ExtraItem],
    body: &str,
    previous: &Ticks,
    rendered_head: Option<&str>,
    head: &str,
) -> Ticks {
    let ticked = ticked_in(body);
    let pushed = rendered_head.is_some_and(|h| !h.eq_ignore_ascii_case(head));
    items
        .iter()
        .filter(|i| ticked.contains(&i.id))
        .filter(|i| !(i.reset_on_push && pushed))
        .filter_map(|i| match previous.get(&i.id) {
            Some(seen) if i.reset_on_push && !seen.eq_ignore_ascii_case(head) => None,
            Some(seen) => Some((i.id.clone(), seen.clone())),
            None => Some((i.id.clone(), head.to_string())),
        })
        .collect()
}

/// `section` with each of `items`' lines ticked as `ticks` say at `head`.
pub fn with_ticks(section: &str, items: &[ExtraItem], ticks: &Ticks, head: &str) -> String {
    section
        .split_inclusive('\n')
        .map(|line| {
            let item = items
                .iter()
                .find(|i| line.trim_end().ends_with(&item_tag(&i.id)));
            match (item, line.get(5..)) {
                (Some(i), Some(rest)) if line.starts_with("- [") => {
                    format!("- [{}]{rest}", if kept(i, ticks, head) { "x" } else { " " })
                }
                _ => line.to_string(),
            }
        })
        .collect()
}

/// The digest a mark keeps for a rendered section.
pub fn digest(section: &str) -> String {
    hex(section.as_bytes())
}

/// The facts at `head` from the task's `events` (oldest first) and the PR's review
/// `receipts`. A task with no approved specs of its own shows its direct `parent`'s (id and
/// events), as the task's check at the head reported them under the parent's short id.
pub fn facts(
    enabled: bool,
    events: &[TaskEvent],
    task: TaskId,
    head: &str,
    receipts: &[ReviewReceipt],
    parent: Option<(TaskId, &[TaskEvent])>,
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
    let count = |outcomes: Vec<(String, specs::Status)>| {
        (
            outcomes.iter().filter(|(_, s)| s.ok()).count(),
            outcomes.len(),
        )
    };
    let approved = specs::approved(events).map(specs::of).unwrap_or_default();
    let parent_specs = parent
        .filter(|_| approved.is_empty())
        .map(|(id, events)| {
            let approved = specs::approved(events).map(specs::of).unwrap_or_default();
            (crate::domain::short_id(id), approved)
        })
        .filter(|(_, approved)| !approved.is_empty());
    let (specs, specs_of) = match parent_specs {
        // A file-less report names the step's own file, never the parent's.
        Some((file, approved)) => (
            Some(count(specs::outcomes_for_file(
                &approved, &file, check, false,
            ))),
            Some(file),
        ),
        None => (
            (!approved.is_empty()).then(|| {
                count(specs::outcomes(
                    &approved,
                    &crate::domain::short_id(task),
                    check,
                ))
            }),
            None,
        ),
    };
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
        specs_of,
        guardrails: check.map(crate::service::guardrails::event_passed),
        local_review: receipt.or(recorded),
        items: Vec::new(),
    }
}

fn sha7(head: &str) -> &str {
    head.get(..7).unwrap_or(head)
}

fn item(done: bool, text: String) -> String {
    format!("- [{}] {text}\n", if done { "x" } else { " " })
}

/// The section, markers included, for `s` with CI ticked or not.
pub fn render(
    s: &PrSnapshot,
    facts: &ChecklistFacts,
    ci: bool,
    marks: &[EngineMark],
    ticks: &Ticks,
) -> String {
    let at = format!("`{}`", sha7(&s.change.head_sha));
    let mut out = format!(
        "{START}\n### Verification\n\nKept by Axle from facts at the PR's head; edits inside \
         this section are replaced.\n\n"
    );
    if let Some((ok, all)) = facts.specs {
        let of = facts
            .specs_of
            .as_ref()
            .map(|p| format!(" ({p})"))
            .unwrap_or_default();
        out += &item(ok == all, format!("Specs{of}: {ok} of {all} pass at {at}"));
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
    for extra in &facts.items {
        let head = &s.change.head_sha;
        let done = if extra.check.is_some() {
            extension_ticked(extra, marks, head)
        } else {
            kept(extra, ticks, head)
        };
        out += &item(done, format!("{} {}", extra.text, item_tag(&extra.id)));
    }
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
        // Extra items' ticks carry across heads: the last render's, whatever its head.
        let ticks: Ticks = latest
            .and_then(|m| serde_json::from_value(m.detail.get("ticks")?.clone()).ok())
            .unwrap_or_default();
        let section = render(s, facts, ci, marks, &ticks);
        let digest = digest(&section);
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
                    "items": facts.items,
                    "ticks": ticks,
                    "rendered_head": latest.map(|m| m.head_sha.as_str()),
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
