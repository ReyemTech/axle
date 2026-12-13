//! `dequeue_note`: the PR was removed from its merge queue (the **dequeued** fact,
//! `PrSnapshot::dequeued`) → a note in the task's thread with the forge's reason and a wake,
//! once per removal (its key is the removal's forge id). Only while the task is `claimed` or
//! `delivering`, and only for a removal at the PR's current head made within
//! `DEQUEUE_NOTE_WINDOW`: a push after the removal means the owner already acted on it, and
//! an old removal seen for the first time (a PR linked later, an upgrade) is not news.

use super::{Action, ActionKind, Decision, RuleContext, RuleId, open_skip, pr_label, short};
use crate::delivery::engine::model::PrSnapshot;
use crate::domain::TaskStatus;
use crate::store::EngineMark;

/// How old a removal may be and still be noted.
pub const DEQUEUE_NOTE_WINDOW: time::Duration = time::Duration::hours(24);

pub struct DequeueNote;

/// The forge's reason in words: an `UPPER_SNAKE` code reads as lower-case words; free text
/// is kept as it is.
pub fn reason_words(reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|r| !r.is_empty()) {
        None => "no reason given".to_string(),
        Some(r)
            if r.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') =>
        {
            r.replace('_', " ").to_lowercase()
        }
        Some(r) => r.to_string(),
    }
}

pub fn rule(s: &PrSnapshot, ctx: &RuleContext, now: time::OffsetDateTime) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::DEQUEUE_NOTE, reason);
    if let Some(reason) = open_skip(s, ctx) {
        return skip(reason);
    }
    let status = ctx.task.map(|t| t.status);
    if !matches!(status, Some(TaskStatus::Claimed | TaskStatus::Delivering)) {
        return skip(format!(
            "task is {}; dequeues are noted only while it is claimed or delivering",
            status.map_or("unlinked", |s| s.as_str())
        ));
    }
    let head = s.change.head_sha.as_str();
    let Some(removed) = s.dequeued() else {
        return skip(match (s.merge_queue.as_ref(), s.queued()) {
            (None, _) => "merge-queue state was not read".to_string(),
            (Some(_), Some(e)) => format!("PR is in the merge queue (#{})", e.position),
            (Some(_), None) => "PR was not removed from a merge queue".to_string(),
        });
    };
    if let Some(at_head) = removed.head_sha.as_deref()
        && !at_head.eq_ignore_ascii_case(head)
    {
        return skip(format!(
            "removed from the merge queue at head {}; the head moved to {} since",
            short(at_head),
            short(head)
        ));
    }
    if now - removed.at > DEQUEUE_NOTE_WINDOW {
        return skip(format!(
            "removed from the merge queue at {}, more than {} hours ago",
            removed.at,
            DEQUEUE_NOTE_WINDOW.whole_hours()
        ));
    }
    let words = reason_words(removed.reason.as_deref());
    Decision::Act(Action {
        rule: RuleId::DEQUEUE_NOTE,
        idempotency_key: format!("dequeue_note:{}@{}", pr_label(s), removed.id),
        reason: format!(
            "removed from the merge queue at head {}: {words}",
            short(head)
        ),
        kind: ActionKind::NoteDequeued {
            reason: removed.reason.clone(),
            at: removed.at,
        },
    })
}

impl crate::delivery::engine::registry::Rule for DequeueNote {
    fn id(&self) -> &'static str {
        RuleId::DEQUEUE_NOTE.as_str()
    }

    fn label(&self) -> &'static str {
        "Dequeue note"
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext,
        now: time::OffsetDateTime,
    ) -> Decision {
        let d = rule(s, ctx, now);
        if let Decision::Act(_) = &d
            && let Some(head) = own_pause_dequeue(s, marks)
        {
            return Decision::skip(
                RuleId::DEQUEUE_NOTE,
                format!(
                    "Axle's auto-merge pause took the PR out of the merge queue at head {}",
                    short(&head)
                ),
            );
        }
        d
    }
}

/// The head of a removal that was Axle's own: the PR's latest pause mark records it as the
/// head its pause took out of the merge queue (paused still, or resumed since), and the
/// removal is that dequeue by its time. A head alone does not tell them apart: after a
/// resume re-enqueues the PR, GitHub can remove it again at the same head (a merge-group CI
/// failure), and that removal is news.
fn own_pause_dequeue(s: &PrSnapshot, marks: &[EngineMark]) -> Option<String> {
    use super::auto_merge::{DEQUEUE_MATCH_SLACK, DEQUEUED_AT, DEQUEUED_HEAD, PAUSE_MARK_RULE};
    let removed = s.dequeued()?;
    let head = removed
        .head_sha
        .as_deref()
        .unwrap_or(s.change.head_sha.as_str());
    let latest = marks
        .iter()
        .filter(|m| m.rule == PAUSE_MARK_RULE)
        .max_by_key(|m| m.created_at)?;
    let sent = latest
        .detail
        .get(DEQUEUED_AT)
        .and_then(|v| v.as_str())
        .and_then(|t| {
            time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()
        })?;
    if (removed.at - sent).abs() > DEQUEUE_MATCH_SLACK {
        return None;
    }
    latest
        .detail
        .get(DEQUEUED_HEAD)
        .and_then(|v| v.as_str())
        .filter(|h| h.eq_ignore_ascii_case(head))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::decide::tests::{NOW, ctx};
    use crate::delivery::engine::merge_queue::{
        MergeQueueView, QueueEntry, QueueRemoval, QueueState,
    };
    use crate::delivery::engine::model::CrState;
    use crate::delivery::engine::review::tests::snapshot;

    fn removal(id: &str) -> QueueRemoval {
        QueueRemoval {
            id: id.into(),
            at: datetime!(2026-12-09 11:30 UTC),
            reason: Some("MERGE_CONFLICT".into()),
            head_sha: Some("aaaaaaaa1".into()),
        }
    }

    fn dequeued(id: &str) -> PrSnapshot {
        let mut s = snapshot("aaaaaaaa1");
        s.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(removal(id)),
        });
        s
    }

    fn act(d: Decision) -> Action {
        match d {
            Decision::Act(a) => a,
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn axles_own_pause_dequeue_is_not_noted() {
        use crate::delivery::engine::decide::auto_merge::{
            DEQUEUED_AT, DEQUEUED_HEAD, PAUSE_MARK_RULE, PAUSED,
        };
        use crate::delivery::engine::registry::Rule as _;
        let s = dequeued("RFMQ_1");
        let c = ctx(TaskStatus::Delivering);
        let pause = |head: &str, paused: bool| EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: s.change.number,
            },
            head_sha: "any".into(),
            rule: PAUSE_MARK_RULE.into(),
            detail: serde_json::json!({
                PAUSED: paused,
                DEQUEUED_HEAD: head,
                DEQUEUED_AT: "2026-12-09T11:29:40Z",
            }),
            created_at: NOW,
        };
        for paused in [true, false] {
            match DequeueNote.decide(&s, &[pause("aaaaaaaa1", paused)], &c, NOW) {
                Decision::Skip { reason, .. } => assert!(reason.contains("pause"), "{reason}"),
                d => panic!("{d:?}"),
            }
        }
        // A pause that dequeued another head does not hide a removal at this one.
        act(DequeueNote.decide(&s, &[pause("bbbbbbbb2", true)], &c, NOW));
        act(DequeueNote.decide(&s, &[], &c, NOW));
    }

    #[test]
    fn a_later_removal_at_the_paused_head_is_noted() {
        use crate::delivery::engine::registry::Rule as _;
        // Pause dequeued #7 at aaaaaaa (11:29:40), Resume re-enqueued it, and GitHub then
        // removed it at the same head for a merge-group CI failure (11:55).
        let mut s = dequeued("RFMQ_2");
        {
            let r = s.merge_queue.as_mut().unwrap().removed.as_mut().unwrap();
            r.at = datetime!(2026-12-09 11:55 UTC);
            r.reason = Some("CI_FAILURE".into());
        }
        let c = ctx(TaskStatus::Delivering);
        let mark = EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: s.change.number,
            },
            head_sha: "any".into(),
            rule: super::super::auto_merge::PAUSE_MARK_RULE.into(),
            detail: serde_json::json!({
                "paused": false,
                "at": "2026-12-09T11:35:00Z",
                "dequeued_head": "aaaaaaaa1",
                "dequeued_at": "2026-12-09T11:29:40Z",
            }),
            created_at: NOW,
        };
        let a = act(DequeueNote.decide(&s, std::slice::from_ref(&mark), &c, NOW));
        assert!(a.reason.contains("ci failure"), "{}", a.reason);
        // A mark without the dequeue's time does not hide a removal either.
        let mut bare = mark;
        bare.detail.as_object_mut().unwrap().remove("dequeued_at");
        act(DequeueNote.decide(&s, &[bare], &c, NOW));
    }

    #[test]
    fn notes_a_dequeue_once_per_removal() {
        let c = ctx(TaskStatus::Delivering);
        let a = act(rule(&dequeued("RFMQ_1"), &c, NOW));
        assert_eq!(
            a.idempotency_key,
            "dequeue_note:github.com/acme/web#7@RFMQ_1"
        );
        assert_eq!(
            a.kind,
            ActionKind::NoteDequeued {
                reason: Some("MERGE_CONFLICT".into()),
                at: datetime!(2026-12-09 11:30 UTC),
            }
        );
        assert!(a.reason.contains("merge conflict"), "{}", a.reason);
        // The same removal decided again: the same key (the ledger sends it once).
        assert_eq!(
            act(rule(&dequeued("RFMQ_1"), &c, NOW)).idempotency_key,
            a.idempotency_key
        );
        // A second dequeue after re-enqueueing has its own id, so its own note.
        assert_ne!(
            act(rule(&dequeued("RFMQ_2"), &c, NOW)).idempotency_key,
            a.idempotency_key
        );
        assert!(matches!(
            rule(&dequeued("RFMQ_1"), &ctx(TaskStatus::Claimed), NOW),
            Decision::Act(_)
        ));
    }

    #[test]
    fn skips_without_a_fresh_dequeue_at_this_head() {
        let c = ctx(TaskStatus::Delivering);
        let reason = |s: &PrSnapshot, c: &RuleContext, now| match rule(s, c, now) {
            Decision::Skip { reason, .. } => reason,
            d => panic!("{d:?}"),
        };
        assert_eq!(
            reason(&snapshot("aaaaaaaa1"), &c, NOW),
            "merge-queue state was not read"
        );
        let mut queued = dequeued("RFMQ_1");
        queued.merge_queue.as_mut().unwrap().entry = Some(QueueEntry {
            state: QueueState::Queued,
            position: 3,
            enqueued_at: None,
        });
        assert_eq!(reason(&queued, &c, NOW), "PR is in the merge queue (#3)");
        let mut never = dequeued("RFMQ_1");
        never.merge_queue.as_mut().unwrap().removed = None;
        assert_eq!(
            reason(&never, &c, NOW),
            "PR was not removed from a merge queue"
        );
        let mut pushed = dequeued("RFMQ_1");
        pushed.change.head_sha = "bbbbbbbb2".into();
        assert!(
            reason(&pushed, &c, NOW).contains("the head moved to bbbbbbb since"),
            "{}",
            reason(&pushed, &c, NOW)
        );
        let late = NOW + DEQUEUE_NOTE_WINDOW;
        assert!(reason(&dequeued("RFMQ_1"), &c, late).contains("more than 24 hours ago"));
        assert!(reason(&dequeued("RFMQ_1"), &ctx(TaskStatus::Blocked), NOW).contains("blocked"));
        let mut merged = dequeued("RFMQ_1");
        merged.change.state = CrState::Merged;
        assert_eq!(reason(&merged, &c, NOW), "PR is merged");
    }

    #[test]
    fn a_removal_without_its_head_is_noted() {
        let mut s = dequeued("RFMQ_1");
        s.merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .head_sha = None;
        assert!(matches!(
            rule(&s, &ctx(TaskStatus::Delivering), NOW),
            Decision::Act(_)
        ));
    }

    #[test]
    fn reason_words_read_codes_and_keep_text() {
        assert_eq!(reason_words(Some("CI_FAILURE")), "ci failure");
        assert_eq!(
            reason_words(Some("Required status check failed")),
            "Required status check failed"
        );
        assert_eq!(reason_words(Some("  ")), "no reason given");
        assert_eq!(reason_words(None), "no reason given");
    }
}
