//! Marks backfill: before the engine acts for a rule set to `engine`, what the old poller
//! already did for that PR is written where the engine looks, so a switch never repeats a
//! review request or a note.
//!
//! - **Marks** (`engine_marks`): the poller's review marks on `task_prs` (the commits Codex
//!   reviewed, the reviewed head's patch hash, the head it requested a round for), which the
//!   `review_round` rule reads.
//! - **Sends** (`engine_sends`, `backfilled`): each action the engine decides now whose
//!   effect the poller evidently made already (its note, event, mark or stage, tightened per
//!   rule so the poller's own records made while the engine owned the rule never count) is
//!   seeded as sent, so the executor records it as "already done by the old poller".
//!
//! Both writes keep a row that exists, so the backfill runs again on every live pass and once
//! at engine start.

use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::compare::{
    NoteSeen, OldEvidence, links_pr, names_any_head, names_head, names_pr, old_side,
    payload_repo_is,
};
use super::decide::findings_note;
use super::decide::marks::{
    AT, PATCH_HASH, REQUEST_COMMENT, REQUESTED_HEAD, REVIEWED_COMMITS, REVIEWED_HEAD,
};
use super::decide::{Action, ActionKind, Decision};
use super::execute::send_key;
use super::model::PrSnapshot;
use super::owners::Owner;
use crate::domain::{TaskEventKind, TaskPr};
use crate::store::{EngineMarkWrite, EngineSendSeed, PrKey, Store, StoreResult};

/// What one backfill wrote.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Backfilled {
    pub marks: usize,
    pub seeded: usize,
}

/// One PR's inputs.
pub struct BackfillPr<'a> {
    pub key: &'a PrKey,
    pub task_id: Uuid,
    pub pr: &'a TaskPr,
    pub snapshot: &'a PrSnapshot,
    pub decisions: &'a [Decision],
    /// Who owns each rule; only rules on the engine are backfilled.
    pub owner: &'a (dyn Fn(&str) -> Owner + Sync),
    pub evidence: &'a OldEvidence<'a>,
    pub now: OffsetDateTime,
}

/// The marks the backfill writes for `review_round`, each under its own mark name so one
/// head's marks never displace each other.
fn review_marks(b: &BackfillPr<'_>) -> Vec<(String, &'static str, serde_json::Value)> {
    let marks = &b.pr.review_marks;
    let head = b.pr.head_sha.clone().unwrap_or_default();
    let mut out = Vec::new();
    if !marks.codex_commits.is_empty() {
        out.push((
            head.clone(),
            "review_round.backfill.commits",
            json!({ REVIEWED_COMMITS: marks.codex_commits }),
        ));
    }
    if let (Some(h), Some(hash)) = (&marks.diff_head, &marks.diff_hash) {
        out.push((
            h.clone(),
            "review_round.backfill.diff",
            json!({ REVIEWED_HEAD: h, PATCH_HASH: hash }),
        ));
    }
    if let Some(h) = &marks.requested_head {
        // When it was asked: Axle's request comment on the PR if the snapshot shows it, else
        // now (a request the poller made is at least this recent as far as the engine knows).
        use crate::service::delivery::review_rounds::REQUEST_MARKER;
        // The mark names that comment, so its author is read from exactly that comment.
        let comment = b
            .snapshot
            .conversation
            .comments
            .iter()
            .filter(|c| c.body.contains(REQUEST_MARKER))
            .max_by_key(|c| c.created_at);
        let at = comment
            .map_or(b.now, |c| c.created_at)
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        let detail = match comment {
            Some(c) => json!({ REQUESTED_HEAD: h, AT: at, REQUEST_COMMENT: c.id }),
            None => json!({ REQUESTED_HEAD: h, AT: at }),
        };
        out.push((h.clone(), "review_round.backfill.request", detail));
    }
    out
}

/// The time an idempotency key is scoped after (`…:after:<unix seconds>`): a timeout
/// re-request, or a completion after a reopen. Evidence from before it belongs to an earlier
/// attempt.
fn after_of(key: &str) -> Option<OffsetDateTime> {
    let (_, tail) = key.rsplit_once(":after:")?;
    let secs: i64 = tail
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()?;
    OffsetDateTime::from_unix_timestamp(secs).ok()
}

/// Whether the old poller already made `a`'s effect (see the module comment). An action
/// scoped after a time (`after_of`) counts only evidence of that attempt: events and notes
/// after the time, and for a re-requested review round an Axle request comment after it
/// (the poller's `requested_head` mark carries no time, so it never proves a re-request).
pub fn done_by_poller(a: &Action, b: &BackfillPr<'_>) -> Option<String> {
    let Some(after) = after_of(&a.idempotency_key) else {
        return done_with(a, b, b.evidence);
    };
    match &a.kind {
        ActionKind::RequestReview { .. } => {
            use crate::service::delivery::review_rounds::REQUEST_MARKER;
            let asked = b
                .snapshot
                .conversation
                .comments
                .iter()
                .any(|c| c.body.contains(REQUEST_MARKER) && c.created_at > after);
            if !asked {
                return None;
            }
        }
        // Other review-round actions after a lapsed request: no evidence ties them to this
        // attempt, so they are not backfilled.
        _ if a.rule == super::decide::RuleId::REVIEW_ROUND => return None,
        _ => {}
    }
    let events: Vec<_> = b
        .evidence
        .events
        .iter()
        .filter(|e| e.at > after)
        .cloned()
        .collect();
    let notes: Vec<NoteSeen> = b
        .evidence
        .notes
        .iter()
        .filter(|n| n.at > after)
        .cloned()
        .collect();
    let ev = OldEvidence {
        events: &events,
        notes: &notes,
        ..*b.evidence
    };
    done_with(a, b, &ev)
}

fn done_with(a: &Action, b: &BackfillPr<'_>, ev: &OldEvidence<'_>) -> Option<String> {
    let number = ev.number;
    let head = ev.head;
    let repo = ev.repo;
    // A note for this PR: its subject names the number (`#7` is not `#71`); a CI or
    // feedback note's body also links the PR in this repository (two PRs of a task can share
    // a number). The conflict note links nothing; its event names the PR's head.
    let note_at_or_after = |prefixes: &[String], at: OffsetDateTime, linked: bool| {
        ev.notes
            .iter()
            .filter(|n| n.at >= at)
            // A CI or feedback note also names the head it was written for; a note from
            // before notes named their head (an older release's) is matched by its time
            // alone, so the switch does not repeat it.
            .filter(|n| {
                !linked
                    || (links_pr(&n.body, repo, number)
                        && (names_head(&n.body, head) || !names_any_head(&n.body)))
            })
            .find(|n| prefixes.iter().any(|p| names_pr(&n.subject, p)))
            .map(|n| format!("the old poller noted \"{}\"", n.subject))
    };
    match &a.kind {
        // The poller writes the failing event either way; it noted only with the event.
        ActionKind::NoteCiFailing { .. } => ev
            .events
            .iter()
            .filter(|e| e.kind == TaskEventKind::CiChanged)
            .filter(|e| {
                e.payload.as_ref().is_some_and(|p| {
                    p["state"] == "failing" && p["head_sha"].as_str() == Some(head)
                })
            })
            .find_map(|e| note_at_or_after(&[format!("CI failing on PR #{number}")], e.at, true)),
        // A feedback note at or after the newest open item covers every item.
        ActionKind::NoteFindings { .. } => {
            let newest = findings_note::items(b.snapshot)
                .iter()
                .filter_map(|i| i.at)
                .max()?;
            note_at_or_after(
                &[
                    format!("New review comments on PR #{number}"),
                    format!("Changes requested on PR #{number}"),
                ],
                newest,
                true,
            )
        }
        // The poller records the episode either way; it noted only with it.
        ActionKind::NoteConflict { .. } => ev
            .events
            .iter()
            .filter(|e| e.kind == TaskEventKind::PrConflict)
            .filter(|e| {
                e.payload.as_ref().is_some_and(|p| {
                    p["conflicting"] == true
                        && p["number"].as_i64() == Some(number)
                        && payload_repo_is(p, repo)
                        && p["head_sha"].as_str() == Some(head)
                })
            })
            .find_map(|e| note_at_or_after(&[format!("PR #{number} conflicts with")], e.at, false)),
        ActionKind::Custom { .. } => None,
        // The old poller never merged anything on its own.
        ActionKind::MergePr { .. }
        | ActionKind::MergeStack { .. }
        | ActionKind::NoteAutoMergeBlocked { .. }
        | ActionKind::DequeueBlocked { .. }
        | ActionKind::DequeuePaused { .. }
        | ActionKind::RecordAutoMerge { .. } => None,
        // Marks, task events and stages only the poller's action writes: the comparator's
        // evidence.
        kind => old_side(a.rule, ev)
            .filter(|o| o.acted && o.kind == Some(kind.word()))
            .map(|o| format!("the old poller {}", o.reason)),
    }
}

/// For a release or deployment action, whether the old poller handled that very one: the
/// release's version lists the task, or the deployment's delivery id
/// (`github:deployment:<id>`) is in the delivery log. Other actions: `true`.
async fn done_for_this_one(store: &dyn Store, a: &Action, b: &BackfillPr<'_>) -> StoreResult<bool> {
    let project = b.pr.project_id;
    Ok(match &a.kind {
        ActionKind::AdvanceReleased { version, .. } => store
            .get_version(project, version)
            .await?
            .is_some_and(|v| v.task_ids.iter().any(|t| t.as_uuid() == b.task_id)),
        ActionKind::AdvanceDeployed { deployment, .. } => {
            store
                .signal_seen(project, &format!("github:{deployment}"))
                .await?
        }
        _ => true,
    })
}

/// Backfills one PR (see the module comment).
pub async fn backfill(store: &dyn Store, b: &BackfillPr<'_>) -> StoreResult<Backfilled> {
    let mut out = Backfilled::default();
    if (b.owner)("review_round") == Owner::Engine {
        for (head, rule, detail) in review_marks(b) {
            if store
                .put_engine_mark(&EngineMarkWrite {
                    key: b.key,
                    head_sha: &head,
                    rule,
                    detail: &detail,
                    now: b.now,
                })
                .await?
            {
                out.marks += 1;
            }
        }
    }
    for d in b.decisions {
        let Decision::Act(a) = d else { continue };
        if (b.owner)(a.rule.as_str()) != Owner::Engine {
            continue;
        }
        let Some(reason) = done_by_poller(a, b) else {
            continue;
        };
        // A stage proves the task reached it by some release or deployment, not by this
        // one (the key names it, `@<id>`): a later containing release must still record the
        // task in its version. Only the poller's record of this very one counts.
        if !done_for_this_one(store, a, b).await? {
            continue;
        }
        let key = send_key(&a.idempotency_key);
        if store
            .seed_engine_send(&EngineSendSeed {
                key: b.key,
                head_sha: b.evidence.head,
                rule: a.rule.as_str(),
                action_kind: a.kind.word(),
                task_id: Some(b.task_id),
                send_key: &key,
                reason: &reason,
                now: b.now,
            })
            .await?
        {
            out.seeded += 1;
        }
    }
    Ok(out)
}
