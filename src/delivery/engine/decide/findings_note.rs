//! `findings_note`: open review feedback → a note in the task's thread and a wake. The
//! feedback is the unresolved threads still on the diff that the PR's author did not open,
//! plus change requests on the head by anyone but the author that the same reviewer has not
//! since answered with an approval or change request on the head. The idempotency key
//! fingerprints the set, so a new comment is a new decision and the same set is the same one.

use super::{Action, ActionKind, Decision, RuleId, fingerprint, pr_label};
use crate::delivery::engine::model::{PrSnapshot, Verdict};

/// One item of open review feedback the rule counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// `thread:<comment id>` (its latest reviewer reply, else its first comment) or
    /// `changes:<login>@<head>@<submitted, unix seconds>`: what the key fingerprints.
    pub id: String,
    pub who: String,
    /// `path:line`, `path`, or nothing (a change request).
    pub place: Option<String>,
    /// The first comment's text; `None` for a change request.
    pub body: Option<String>,
    /// When it was left.
    pub at: Option<time::OffsetDateTime>,
    /// A thread that raises a resolved thread's finding again on unchanged lines
    /// (`Threads::re_raised`): listed, but it does not block on its own.
    pub re_raised: bool,
}

/// The open review feedback on `s`: unresolved threads still on the diff that the PR's
/// author did not open, then change requests on the head by anyone but the author that the
/// same reviewer has not since answered with an approval or change request on the head.
/// No thread is marked re-raised: that needs the PR's engine marks (`items_with`).
pub fn items(s: &PrSnapshot) -> Vec<Item> {
    items_with(s, &[])
}

/// `items`, marking the threads that are re-raised (`PrSnapshot::re_raised`) by the PR's
/// engine `marks`.
pub fn items_with(s: &PrSnapshot, marks: &[crate::store::EngineMark]) -> Vec<Item> {
    let author = s.change.author.as_ref().map(|a| a.login.as_str());
    let not_author = |login: &str| Some(login) != author;
    let mut out: Vec<Item> = s
        .threads
        .items
        .iter()
        .filter(|t| !t.resolved && !t.outdated)
        // A reviewer's latest reply is the thread's feedback (a new reply is a new item);
        // else its first comment.
        .filter_map(|t| {
            let reply = t
                .last
                .as_ref()
                .filter(|c| c.author.as_ref().is_some_and(|a| not_author(&a.login)));
            reply.or(t.first.as_ref()).map(|c| (t, c))
        })
        .filter_map(|(t, c)| {
            let who = c.author.as_ref().filter(|a| not_author(&a.login))?;
            Some(Item {
                id: format!("thread:{}", c.id),
                who: who.login.clone(),
                place: t.path.as_ref().map(|p| match t.line {
                    Some(l) => format!("{p}:{l}"),
                    None => p.clone(),
                }),
                body: Some(c.body.clone()),
                at: Some(c.created_at),
                re_raised: s.re_raised(t, marks),
            })
        })
        .collect();
    out.extend(
        s.reviews
            .items
            .iter()
            .filter(|r| r.verdict == Verdict::ChangesRequested && not_author(&r.reviewer.login))
            // Only a change request on the head that the same reviewer has not since answered
            // with an approval or change request on that head. One left on an earlier head was
            // answered by the push; a later plain comment, or a review of another commit, does
            // not clear it (GitHub keeps it standing too).
            .filter(|r| {
                r.head_sha
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(&s.change.head_sha))
            })
            .filter(|r| {
                !s.reviews.items.iter().any(|o| {
                    o.reviewer.login == r.reviewer.login
                        && o.submitted_at > r.submitted_at
                        && o.verdict != Verdict::Commented
                        && o.head_sha
                            .as_deref()
                            .is_some_and(|h| h.eq_ignore_ascii_case(&s.change.head_sha))
                })
            })
            // The review's submission time is part of the id: the same reviewer's next
            // change request on an unchanged head (after an approval, or with no new thread)
            // is new feedback, so it must not fingerprint as the one already noted.
            .map(|r| Item {
                id: format!(
                    "changes:{}@{}@{}",
                    r.reviewer.login,
                    r.head_sha.as_deref().unwrap_or(""),
                    r.submitted_at
                        .map_or_else(String::new, |t| t.unix_timestamp().to_string())
                ),
                who: r.reviewer.login.clone(),
                place: None,
                body: None,
                at: r.submitted_at,
                re_raised: false,
            }),
    );
    out
}

pub fn rule(s: &PrSnapshot) -> Decision {
    let all = items(s);
    let threads: Vec<&str> = all
        .iter()
        .filter(|i| i.body.is_some())
        .map(|i| i.id.as_str())
        .collect();
    let requests: Vec<&str> = all
        .iter()
        .filter(|i| i.body.is_none())
        .map(|i| i.id.as_str())
        .collect();
    // A thread list GitHub did not return in full does not show that nothing is open: say so, not
    // "no open review feedback". What is visible still counts, and an item that shows up
    // later changes the fingerprint, so it is a new decision.
    let partial = if s.threads.complete {
        ""
    } else {
        " (the thread list was not read in full)"
    };
    if threads.is_empty() && requests.is_empty() && !s.threads.complete {
        return Decision::skip(
            RuleId::FINDINGS_NOTE,
            format!(
                "no open review feedback among the {} threads read; the thread list was not read in full",
                s.threads.items.len()
            ),
        );
    }
    if threads.is_empty() && requests.is_empty() {
        let settled = s.threads.items.len();
        return Decision::skip(
            RuleId::FINDINGS_NOTE,
            if settled == 0 {
                "no open review feedback".to_string()
            } else {
                format!(
                    "no open review feedback ({settled} threads resolved, outdated or the author's)"
                )
            },
        );
    }
    let mut ids: Vec<&str> = threads.iter().chain(&requests).copied().collect();
    ids.sort_unstable();
    let items = ids.len();
    Decision::Act(Action {
        rule: RuleId::FINDINGS_NOTE,
        idempotency_key: format!("findings_note:{}:{}", pr_label(s), fingerprint(ids)),
        reason: format!(
            "open review feedback on PR #{}: {} open thread(s), {} change request(s){}",
            s.change.number,
            threads.len(),
            requests.len(),
            partial
        ),
        kind: ActionKind::NoteFindings {
            items,
            changes_requested: !requests.is_empty(),
        },
    })
}

/// The `findings_note` rule.
pub struct FindingsNote;

impl crate::delivery::engine::registry::Rule for FindingsNote {
    fn id(&self) -> &'static str {
        "findings_note"
    }

    fn label(&self) -> &'static str {
        "Findings note"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[State, Head, Meta, Reviews, Threads])
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        _marks: &[crate::store::EngineMark],
        ctx: &super::RuleContext,
        _now: time::OffsetDateTime,
    ) -> Decision {
        if let Some(reason) = super::open_skip(s, ctx) {
            return Decision::skip(RuleId("findings_note"), reason);
        }
        rule(s)
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::model::Thread;
    use crate::delivery::engine::review::tests::{codex, comment, person, review, snapshot};

    fn thread(id: &str, who: &str, resolved: bool, outdated: bool) -> Thread {
        Thread {
            last: None,
            replies: Vec::new(),
            number: None,
            repliers: Vec::new(),
            resolved,
            outdated,
            side: Some("RIGHT".into()),
            path: Some("src/a.rs".into()),
            line: Some(1),
            first: Some(comment(
                id,
                person(who, false),
                "please fix",
                datetime!(2026-12-09 10:00 UTC),
            )),
        }
    }

    #[test]
    fn findings_note_ignores_author_and_resolved() {
        let mut s = snapshot("aaaaaaaa1");
        s.threads.items = vec![
            thread("t1", "octo", false, false),
            thread("t2", "rev", true, false),
            thread("t3", "rev", false, true),
        ];
        assert_eq!(
            rule(&s),
            Decision::skip(
                RuleId::FINDINGS_NOTE,
                "no open review feedback (3 threads resolved, outdated or the author's)"
            )
        );
        s.threads.items.push(thread("t4", "rev", false, false));
        let Decision::Act(a) = rule(&s) else {
            panic!("expected an action")
        };
        assert_eq!(
            a.kind,
            ActionKind::NoteFindings {
                items: 1,
                changes_requested: false
            }
        );
        assert_eq!(
            a.reason,
            "open review feedback on PR #7: 1 open thread(s), 0 change request(s)"
        );
    }

    #[test]
    fn findings_note_marks_a_re_raised_thread() {
        let mut s = snapshot("aaaaaaaa1");
        let mut again = thread("t2", "rev", false, false);
        if let Some(c) = again.first.as_mut() {
            c.created_at = datetime!(2026-12-09 11:00 UTC);
        }
        s.threads.items = vec![thread("t1", "rev", true, false), again];
        // Not re-raised until Axle's record shows the earlier thread was settled first.
        assert!(!items(&s)[0].re_raised);
        let asked = |round| {
            comment(
                "c1",
                person("axle-app[bot]", true),
                &crate::service::delivery::review_rounds::request_body(
                    "@codex review",
                    "mario",
                    round,
                    5,
                    "aaaaaaaa1",
                    None,
                ),
                datetime!(2026-12-09 10:30 UTC),
            )
        };
        use crate::delivery::engine::model::posted_mark;
        s.conversation.comments.push(asked(2));
        // A request comment the engine has no record of posting (a copy) proves nothing.
        assert!(!items_with(&s, &[])[0].re_raised);
        // Nor does a record whose read did not have t1 resolved.
        let marks = vec![posted_mark(
            "aaaaaaaa1",
            datetime!(2026-12-09 10:30 UTC),
            &[],
        )];
        assert!(!items_with(&s, &marks)[0].re_raised);
        let marks = vec![posted_mark(
            "aaaaaaaa1",
            datetime!(2026-12-09 10:30 UTC),
            &["t1"],
        )];
        // `items` reads no marks, so it marks nothing re-raised.
        assert!(!items(&s)[0].re_raised);
        let found = items_with(&s, &marks);
        assert_eq!(found.len(), 1);
        assert!(found[0].re_raised);
    }

    #[test]
    fn findings_note_says_when_the_thread_list_is_partial() {
        let mut s = snapshot("aaaaaaaa1");
        s.threads.complete = false;
        s.threads.items = vec![thread("t1", "rev", true, false)];
        assert_eq!(
            rule(&s),
            Decision::skip(
                RuleId::FINDINGS_NOTE,
                "no open review feedback among the 1 threads read; the thread list was not read in full"
            )
        );
        s.threads.items.push(thread("t2", "rev", false, false));
        let Decision::Act(first) = rule(&s) else {
            panic!("expected an action")
        };
        assert!(
            first
                .reason
                .ends_with("(the thread list was not read in full)")
        );
        // Another open thread showing up later is a new decision.
        s.threads.items.push(thread("t3", "rev", false, false));
        let Decision::Act(second) = rule(&s) else {
            panic!("expected an action")
        };
        assert_ne!(first.idempotency_key, second.idempotency_key);
    }

    #[test]
    fn findings_key_changes_with_items() {
        let mut s = snapshot("aaaaaaaa1");
        s.threads.items = vec![thread("t1", "rev", false, false)];
        let first = rule(&s);
        assert_eq!(rule(&s), first, "the same set decides the same");
        let mut cr = review(codex(), "aaaaaaaa1", None, datetime!(2026-12-09 10:00 UTC));
        cr.verdict = Verdict::ChangesRequested;
        s.reviews.items.push(cr);
        let (Decision::Act(a), Decision::Act(b)) = (first, rule(&s)) else {
            panic!("expected actions")
        };
        assert_ne!(a.idempotency_key, b.idempotency_key);
        assert!(matches!(
            b.kind,
            ActionKind::NoteFindings {
                items: 2,
                changes_requested: true
            }
        ));
    }

    #[test]
    fn a_later_change_request_on_the_same_head_is_a_new_decision() {
        // The same reviewer asks for changes on an unchanged head, approves, then asks for
        // changes again with no new thread: the second request is new feedback, so its key
        // differs from the first's (a finished send must not swallow it).
        let mut s = snapshot("bbbbbbbb2");
        let mut first = review(
            person("rev", false),
            "bbbbbbbb2",
            Some(0),
            datetime!(2026-12-09 10:00 UTC),
        );
        first.verdict = Verdict::ChangesRequested;
        s.reviews.items = vec![first.clone()];
        let Decision::Act(a) = rule(&s) else {
            panic!("expected an action")
        };
        let mut approve = first.clone();
        approve.verdict = Verdict::Approved;
        approve.submitted_at = Some(datetime!(2026-12-09 10:30 UTC));
        let mut again = first.clone();
        again.submitted_at = Some(datetime!(2026-12-09 11:00 UTC));
        s.reviews.items = vec![first, approve, again];
        let Decision::Act(b) = rule(&s) else {
            panic!("expected an action")
        };
        assert_ne!(a.idempotency_key, b.idempotency_key);
        assert_eq!(
            rule(&s),
            Decision::Act(b),
            "the same review decides the same"
        );
    }

    #[test]
    fn findings_note_drops_answered_change_requests() {
        let mut s = snapshot("bbbbbbbb2");
        let mut old = review(
            person("rev", false),
            "aaaaaaaa1",
            None,
            datetime!(2026-12-09 10:00 UTC),
        );
        old.verdict = Verdict::ChangesRequested;
        s.reviews.items.push(old.clone());
        // On an earlier head: answered by the push.
        assert!(matches!(rule(&s), Decision::Skip { .. }));
        // On the head, but followed by a newer review from the same reviewer.
        let mut here = old.clone();
        here.head_sha = Some("bbbbbbbb2".into());
        let mut later = review(
            person("rev", false),
            "bbbbbbbb2",
            Some(0),
            datetime!(2026-12-09 11:00 UTC),
        );
        later.verdict = Verdict::Approved;
        s.reviews.items = vec![here.clone(), later];
        assert!(matches!(rule(&s), Decision::Skip { .. }));
        // A later plain comment, or a review of another commit, leaves it standing.
        let mut comment = review(
            person("rev", false),
            "bbbbbbbb2",
            Some(1),
            datetime!(2026-12-09 11:00 UTC),
        );
        comment.verdict = Verdict::Commented;
        let mut elsewhere = review(
            person("rev", false),
            "cccccccc3",
            Some(0),
            datetime!(2026-12-09 11:30 UTC),
        );
        elsewhere.verdict = Verdict::Approved;
        s.reviews.items = vec![here.clone(), comment, elsewhere];
        assert!(matches!(rule(&s), Decision::Act(_)));
        s.reviews.items = vec![here];
        assert!(matches!(rule(&s), Decision::Act(_)));
    }

    #[test]
    fn a_reviewer_reply_in_an_open_thread_is_new_feedback() {
        // The thread was noted for its first comment; the reviewer's later reply is a new
        // item, so a new decision; the PR author's own reply is not feedback.
        let mut s = snapshot("aaaaaaaa1");
        s.threads.items = vec![thread("t1", "rev", false, false)];
        let Decision::Act(first) = rule(&s) else {
            panic!("expected an action")
        };
        s.threads.items[0].last = Some(comment(
            "t1-reply",
            person("octo", false),
            "done, see the fix",
            datetime!(2026-12-09 11:00 UTC),
        ));
        let Decision::Act(own) = rule(&s) else {
            panic!("expected an action")
        };
        assert_eq!(own.idempotency_key, first.idempotency_key);
        s.threads.items[0].last = Some(comment(
            "t1-reply2",
            person("rev", false),
            "still not renamed",
            datetime!(2026-12-09 12:00 UTC),
        ));
        let Decision::Act(reply) = rule(&s) else {
            panic!("expected an action")
        };
        assert_ne!(reply.idempotency_key, first.idempotency_key);
        assert_eq!(items(&s)[0].body.as_deref(), Some("still not renamed"));
    }
}
