//! `review_round`: ask the review service for its next round, ported from
//! `service::delivery::review_rounds::decide` and run for any in-flight task whose PR is
//! open, whatever the task's status (G3). A round is due when the PR is not a draft, CI is
//! not failing, the head was not reviewed (and no review carries forward to it), the last
//! round had findings, every thread is settled, and no request is pending. "Pending" is
//! worked out from the snapshot (a request newer than the last round) or a mark of a request
//! Axle sent for this head, and lapses after `review_timeout`; the rule then asks again and
//! says why. Codex answers only requests from people: when the lapsed request is a bot's
//! (Axle's GitHub App) and Axle asked for this head, the rule tells the owner to ask instead
//! (`NoteReviewWanted`, once per head) and does not post the request again; a new head gets
//! Axle's own request first. At `review_max_rounds` it posts the cap note once instead.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::marks::{
    AT, PATCH_HASH, REQUEST_COMMENT, REQUESTED_HEAD, REVIEWED_COMMITS, REVIEWED_HEAD,
};
use super::{Action, ActionKind, Decision, RuleContext, RuleId, pr_label, short};
use crate::delivery::engine::model::{CheckRollup, PrSnapshot};
use crate::delivery::engine::review::{distinct_rounds, reviewed};
use crate::service::delivery::review_rounds::REQUEST_MARKER;
use crate::store::EngineMark;

fn mark_str<'a>(m: &'a EngineMark, field: &str) -> Option<&'a str> {
    m.detail.get(field).and_then(|v| v.as_str())
}

fn same(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && {
        let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
        a.starts_with(&b) || b.starts_with(&a)
    }
}

/// `t` in RFC 3339, so a reason stays the same across runs.
fn when(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_else(|_| t.to_string())
}

pub fn rule(
    s: &PrSnapshot,
    marks: &[EngineMark],
    ctx: &RuleContext,
    now: OffsetDateTime,
) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::REVIEW_ROUND, reason);
    let name = ctx.reviewer.name();
    let head = s.change.head_sha.as_str();
    if s.change.draft {
        return skip("PR is a draft".into());
    }
    if s.checks.rollup == CheckRollup::Failing {
        return skip(format!(
            "CI is failing on head {}; no round while it fails",
            short(head)
        ));
    }
    let rounds = ctx.reviewer.rounds(s);
    let extra: Vec<String> = marks
        .iter()
        .filter_map(|m| m.detail.get(REVIEWED_COMMITS).and_then(|v| v.as_array()))
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    if reviewed(&rounds, head) || extra.iter().any(|c| same(c, head)) {
        return skip(format!("{name} reviewed head {}", short(head)));
    }
    // A review carried forward to this head (the old poller's `set_review_diff` after a
    // rebase-only push, as a reviewed-head mark for it).
    if marks
        .iter()
        .any(|m| mark_str(m, REVIEWED_HEAD).is_some_and(|h| same(h, head)))
    {
        return skip(format!(
            "a review was carried forward to head {}",
            short(head)
        ));
    }
    if rounds.is_empty() && extra.is_empty() {
        return skip(format!(
            "waiting for {name}'s first round; round 1 is its own"
        ));
    }
    if let Some(patch) = s.change.patch_hash.as_deref()
        && let Some(m) = marks.iter().rev().find(|m| {
            mark_str(m, PATCH_HASH) == Some(patch)
                && mark_str(m, REVIEWED_HEAD).is_some_and(|h| !same(h, head))
        })
    {
        return skip(format!(
            "head {} has the same patch as reviewed head {}: the review carries forward",
            short(head),
            short(mark_str(m, REVIEWED_HEAD).unwrap_or_default())
        ));
    }
    let Some(last) = rounds.last() else {
        return skip(format!(
            "{name}'s last round is not in the snapshot; nothing to compare the head with"
        ));
    };
    if last.clean {
        return skip(format!(
            "{name}'s last round on {} was clean",
            short(&last.sha)
        ));
    }
    if !s.threads.complete {
        return skip("not every review thread was read; a round waits for all of them".into());
    }
    let open = s
        .threads
        .items
        .iter()
        .filter(|t| !t.resolved && !t.outdated)
        .count();
    if open > 0 {
        return skip(format!("{open} review thread(s) still open"));
    }
    // The newest request after the last round: a comment asking the reviewer (not by the
    // reviewer itself), or a request Axle marked for this head. Each with whether a bot
    // made it: Codex answers only requests from people, so a bot's request (Axle's GitHub
    // App) that lapses is not asked again.
    let after_last = |t: OffsetDateTime| last.at.is_none_or(|l| t > l);
    let requests: Vec<&crate::delivery::engine::model::Comment> = s
        .conversation
        .comments
        .iter()
        .filter(|c| {
            !c.author
                .as_ref()
                .is_some_and(|a| ctx.reviewer.is_reviewer(a))
        })
        .filter(|c| ctx.reviewer.is_request(&c.body) && after_last(c.created_at))
        .collect();
    // A timed mark is Axle's own request, made by its credential. Its author is the author
    // of that request's own comment: the one the mark names (`request_comment`). A mark that
    // names none (written before marks recorded it) is paired with the newest marker comment
    // posted at or before its time, never a later one: a mark is written once its comment
    // is posted. A person's when the merge token is a person's; a bot's when that comment is
    // not in the snapshot. A request nearer in time that is not its own (another head's)
    // does not decide it.
    let marked_by_bot = |m: &EngineMark, t: OffsetDateTime| {
        let mut marked = s
            .conversation
            .comments
            .iter()
            .filter(|c| c.body.contains(REQUEST_MARKER));
        let own = match mark_str(m, REQUEST_COMMENT) {
            Some(id) => marked.find(|c| c.id == id),
            None => marked
                .filter(|c| c.created_at <= t)
                .max_by_key(|c| c.created_at),
        };
        own.is_none_or(|c| c.author.as_ref().is_some_and(|a| a.bot))
    };
    let asked = requests
        .iter()
        .map(|c| (c.created_at, c.author.as_ref().is_some_and(|a| a.bot)))
        .chain(
            marks
                .iter()
                .filter(|m| mark_str(m, REQUESTED_HEAD).is_some_and(|h| same(h, head)))
                .filter_map(|m| {
                    let t = OffsetDateTime::parse(mark_str(m, AT)?, &Rfc3339).ok()?;
                    Some((m, t))
                })
                .filter(|(_, t)| after_last(*t))
                .map(|(m, t)| (t, marked_by_bot(m, t))),
        )
        .max_by_key(|(t, _)| *t);
    let mut lapsed = None;
    if let Some((at, _)) = asked {
        if now - at < ctx.review_timeout {
            return skip(format!(
                "a review request at {} is pending; waiting for {name}",
                when(at)
            ));
        }
        lapsed = Some(at);
    }
    // Axle asked for this head (its mark names it) and the newest request, a bot's, lapsed:
    // the reviewer ignores the bot, so the owner is told to ask instead. A bot request for an
    // earlier head is not this head's: Axle asks once for the new head first.
    let asked_here = marks
        .iter()
        .any(|m| mark_str(m, REQUESTED_HEAD).is_some_and(|h| same(h, head)));
    let ignored = asked
        .filter(|(_, bot)| *bot && asked_here)
        .map(|(at, _)| at);
    let count = distinct_rounds(&rounds, &extra) as i64;
    let max = ctx.review_max_rounds;
    let pr = pr_label(s);
    let suffix = lapsed.map_or_else(String::new, |at| {
        format!(
            " (the request at {} went unanswered for {}m)",
            when(at),
            ctx.review_timeout.whole_minutes()
        )
    });
    let key_tail = lapsed.map_or_else(String::new, |at| format!(":after:{}", at.unix_timestamp()));
    if count >= max {
        if s.conversation
            .comments
            .iter()
            .any(|c| ctx.reviewer.is_cap_note(&c.body))
        {
            return skip(format!(
                "review cap reached ({count} of {max} rounds); the cap note is on the PR"
            ));
        }
        if !ctx.can_write {
            return skip(format!(
                "review cap reached ({count} of {max} rounds); no write credential to post the \
                 cap note, so the owner decides"
            ));
        }
        return Decision::Act(Action {
            rule: RuleId::REVIEW_ROUND,
            idempotency_key: format!("review_round:{pr}@{head}:note_review_cap"),
            reason: format!(
                "a round is due on head {} but the PR has {count} of {max} rounds: post the cap note",
                short(head)
            ),
            kind: ActionKind::NoteReviewCap { rounds: count, max },
        });
    }
    let round = count + 1;
    let why = format!(
        "{name}'s last round on {} had findings, every thread is settled and head {} is not \
         reviewed: round {round} of {max}",
        short(&last.sha),
        short(head)
    );
    if let Some(at) = ignored {
        // Once per head: the key carries no request time, so a later lapse on this head is the
        // same note.
        return Decision::Act(Action {
            rule: RuleId::REVIEW_ROUND,
            idempotency_key: format!("review_round:{pr}@{head}:note_review_wanted"),
            reason: format!(
                "{name} did not answer Axle's request at {} in {}m (it answers only requests \
                 from people): tell the owner to ask for round {round} on head {}; {why}",
                when(at),
                ctx.review_timeout.whole_minutes(),
                short(head)
            ),
            kind: ActionKind::NoteReviewWanted {
                round,
                ignored_at: Some(at),
            },
        });
    }
    let kind = if ctx.can_write {
        ActionKind::RequestReview {
            service: ctx.reviewer.id(),
            round,
        }
    } else {
        ActionKind::NoteReviewWanted {
            round,
            ignored_at: None,
        }
    };
    let reason = if ctx.can_write {
        format!("request {why}{suffix}")
    } else {
        format!("no write credential; tell the owner to request {why}{suffix}")
    };
    Decision::Act(Action {
        rule: RuleId::REVIEW_ROUND,
        idempotency_key: format!("review_round:{pr}@{head}:{}{key_tail}", kind.word()),
        reason,
        kind,
    })
}

/// The `review_round` rule.
pub struct ReviewRound;

impl crate::delivery::engine::registry::Rule for ReviewRound {
    fn id(&self) -> &'static str {
        "review_round"
    }

    fn label(&self) -> &'static str {
        "Review round"
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[crate::store::EngineMark],
        ctx: &super::RuleContext,
        now: time::OffsetDateTime,
    ) -> Decision {
        if let Some(reason) = super::open_skip(s, ctx) {
            return Decision::skip(RuleId("review_round"), reason);
        }
        rule(s, marks, ctx, now)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::decide::tests::{NOW, ctx};
    use crate::delivery::engine::model::Thread;
    use crate::delivery::engine::review::tests::{codex, comment, person, review, snapshot};
    use crate::domain::TaskStatus;
    use crate::service::delivery::review_rounds::CAP_MARKER;

    const HEAD: &str = "bbbbbbbb2";

    /// Head `HEAD`; Codex reviewed `aaaaaaaa1` with findings at 10:00; one resolved thread.
    pub(crate) fn due() -> PrSnapshot {
        let mut s = snapshot(HEAD);
        s.reviews.items.push(review(
            codex(),
            "aaaaaaaa1",
            Some(2),
            datetime!(2026-12-09 10:00 UTC),
        ));
        s.threads.items.push(Thread {
            last: None,
            number: None,
            repliers: Vec::new(),
            resolved: true,
            outdated: false,
            path: None,
            line: None,
            first: Some(comment(
                "t1",
                codex(),
                "![P1 Badge](https://img.shields.io/badge/P1-orange) fix",
                datetime!(2026-12-09 10:00 UTC),
            )),
        });
        s
    }

    fn act(d: Decision) -> Action {
        match d {
            Decision::Act(a) => a,
            Decision::Skip { reason, .. } | Decision::Satisfied { reason, .. } => {
                panic!("expected an action, got skip: {reason}")
            }
        }
    }

    #[test]
    fn review_round_requests_after_settled_findings() {
        let a = act(rule(&due(), &[], &ctx(TaskStatus::Claimed), NOW));
        assert_eq!(
            a.kind,
            ActionKind::RequestReview {
                service: "codex",
                round: 2
            }
        );
        assert_eq!(
            a.idempotency_key,
            "review_round:github.com/acme/web#7@bbbbbbbb2:request_review"
        );
        assert!(
            a.reason
                .starts_with("request Codex's last round on aaaaaaa had findings")
        );
    }

    #[test]
    fn review_round_ignores_task_status() {
        let first = rule(&due(), &[], &ctx(TaskStatus::Claimed), NOW);
        for status in [
            TaskStatus::Delivering,
            TaskStatus::Blocked,
            TaskStatus::Open,
        ] {
            assert_eq!(rule(&due(), &[], &ctx(status), NOW), first);
        }
    }

    #[test]
    fn review_round_waits_for_first_round() {
        let s = snapshot(HEAD);
        assert_eq!(
            rule(&s, &[], &ctx(TaskStatus::Claimed), NOW).reason(),
            "waiting for Codex's first round; round 1 is its own"
        );
    }

    #[test]
    fn review_round_skips_reviewed_head_clean_round_and_open_threads() {
        let c = ctx(TaskStatus::Claimed);
        let mut s = due();
        s.reviews.items.push(review(
            codex(),
            HEAD,
            Some(0),
            datetime!(2026-12-09 11:00 UTC),
        ));
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "Codex reviewed head bbbbbbb"
        );
        let mut s = due();
        s.reviews.items[0].comments = Some(0);
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "Codex's last round on aaaaaaa was clean"
        );
        let mut s = due();
        s.threads.items[0].resolved = false;
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "1 review thread(s) still open"
        );
        let mut s = due();
        s.threads.complete = false;
        assert!(
            rule(&s, &[], &c, NOW)
                .reason()
                .starts_with("not every review thread")
        );
        let mut s = due();
        s.change.draft = true;
        assert_eq!(rule(&s, &[], &c, NOW).reason(), "PR is a draft");
    }

    #[test]
    fn review_round_skips_pending_request_then_retries_after_timeout() {
        let mut s = due();
        let asked = datetime!(2026-12-09 11:50 UTC);
        s.conversation
            .comments
            .push(comment("c1", person("octo", false), "@codex review", asked));
        let c = ctx(TaskStatus::Claimed);
        let d = rule(&s, &[], &c, NOW);
        assert_eq!(
            d.reason(),
            "a review request at 2026-12-09T11:50:00Z is pending; waiting for Codex"
        );
        let later = asked + time::Duration::minutes(31);
        let a = act(rule(&s, &[], &c, later));
        assert!(
            a.reason
                .ends_with("(the request at 2026-12-09T11:50:00Z went unanswered for 30m)")
        );
        assert_eq!(
            a.idempotency_key,
            format!(
                "review_round:github.com/acme/web#7@bbbbbbbb2:request_review:after:{}",
                asked.unix_timestamp()
            )
        );
        // A request older than the last round is not pending.
        let mut s = due();
        s.conversation.comments.push(comment(
            "c0",
            person("octo", false),
            "@codex review",
            datetime!(2026-12-09 09:00 UTC),
        ));
        assert!(matches!(rule(&s, &[], &c, NOW), Decision::Act(_)));
    }

    #[test]
    fn review_round_counts_configured_requests_and_reviewers() {
        use crate::delivery::engine::review::{Codex, ReviewService};
        use crate::delivery::github::findings::ReviewerConfig;
        use crate::service::delivery::review_rounds::request_body;
        let rabbit = Codex
            .configured(&ReviewerConfig {
                message: "@coderabbitai review".into(),
                login: "coderabbitai[bot]".into(),
            })
            .unwrap();
        let mut c = ctx(TaskStatus::Claimed);
        c.reviewer = &*rabbit;
        let asked = datetime!(2026-12-09 11:50 UTC);
        // The configured reviewer's own round with findings, then Axle's custom request.
        let mut s = snapshot(HEAD);
        s.reviews.items.push(review(
            person("coderabbitai[bot]", true),
            "aaaaaaaa1",
            Some(2),
            datetime!(2026-12-09 10:00 UTC),
        ));
        let body = request_body("@coderabbitai review", "mario", 2, 3, HEAD, None);
        assert!(body.starts_with("@coderabbitai review\n\n_Requested by Axle on behalf of mario, round 2 of 3, head `bbbbbbb`_\n"));
        s.conversation
            .comments
            .push(comment("c1", person("axle-app[bot]", true), &body, asked));
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "a review request at 2026-12-09T11:50:00Z is pending; waiting for coderabbitai"
        );
        // An old-format request already on a PR still counts.
        let mut old = s.clone();
        old.conversation.comments[0].body = format!("@codex review\n\n{REQUEST_MARKER}");
        assert!(rule(&old, &[], &c, NOW).reason().contains("is pending"));
        // A Codex review is no answer for this reviewer: its round on the head is not one.
        let mut codexed = due();
        codexed.reviews.items.push(review(
            codex(),
            HEAD,
            Some(0),
            datetime!(2026-12-09 11:55 UTC),
        ));
        assert!(
            rule(&codexed, &[], &c, NOW)
                .reason()
                .starts_with("waiting for coderabbitai")
        );
        assert!(
            rule(&codexed, &[], &ctx(TaskStatus::Claimed), NOW)
                .reason()
                .starts_with("Codex reviewed head")
        );
        // The configured reviewer's review on the head answers it.
        let mut answered = s.clone();
        answered.reviews.items.push(review(
            person("coderabbitai", true),
            HEAD,
            Some(0),
            datetime!(2026-12-09 11:55 UTC),
        ));
        assert!(
            rule(&answered, &[], &c, NOW)
                .reason()
                .starts_with("coderabbitai reviewed head")
        );
    }

    fn mark(detail: serde_json::Value) -> EngineMark {
        EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: HEAD.into(),
            rule: "review_round".into(),
            detail,
            created_at: NOW,
        }
    }

    #[test]
    fn review_round_reads_request_marks_for_this_head_only() {
        let c = ctx(TaskStatus::Claimed);
        let here = mark(json!({"requested_head": HEAD, "at": "2026-12-09T11:55:00Z"}));
        assert!(
            rule(&due(), &[here], &c, NOW)
                .reason()
                .contains("is pending")
        );
        let other = mark(json!({"requested_head": "ccccccc", "at": "2026-12-09T11:55:00Z"}));
        assert!(matches!(rule(&due(), &[other], &c, NOW), Decision::Act(_)));
    }

    #[test]
    fn review_round_caps_and_skips_after_cap_note() {
        let mut c = ctx(TaskStatus::Claimed);
        c.review_max_rounds = 1;
        let a = act(rule(&due(), &[], &c, NOW));
        assert_eq!(a.kind, ActionKind::NoteReviewCap { rounds: 1, max: 1 });
        let mut s = due();
        s.conversation.comments.push(comment(
            "c1",
            person("axle-bot", false),
            &format!("Review cap reached\n\n{CAP_MARKER}"),
            datetime!(2026-12-09 11:00 UTC),
        ));
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "review cap reached (1 of 1 rounds); the cap note is on the PR"
        );
        c.can_write = false;
        assert!(
            rule(&due(), &[], &c, NOW)
                .reason()
                .contains("no write credential")
        );
        // Commits known from a mark count toward the cap.
        let mut c = ctx(TaskStatus::Claimed);
        c.review_max_rounds = 2;
        let seen = mark(json!({"codex_commits": ["9999999"]}));
        assert!(matches!(
            act(rule(&due(), &[seen], &c, NOW)).kind,
            ActionKind::NoteReviewCap { rounds: 2, max: 2 }
        ));
    }

    #[test]
    fn review_round_wanted_without_write() {
        let mut c = ctx(TaskStatus::Claimed);
        c.can_write = false;
        let a = act(rule(&due(), &[], &c, NOW));
        assert_eq!(
            a.kind,
            ActionKind::NoteReviewWanted {
                round: 2,
                ignored_at: None
            }
        );
        assert!(
            a.reason
                .starts_with("no write credential; tell the owner to request")
        );
    }

    #[test]
    fn review_round_carries_rebase_only_head() {
        let c = ctx(TaskStatus::Claimed);
        let carry = mark(json!({"reviewed_head": "aaaaaaaa1", "patch_hash": "hash-1"}));
        assert_eq!(
            rule(&due(), &[carry], &c, NOW).reason(),
            "head bbbbbbb has the same patch as reviewed head aaaaaaa: the review carries forward"
        );
        let other = mark(json!({"reviewed_head": "aaaaaaaa1", "patch_hash": "hash-0"}));
        assert!(matches!(rule(&due(), &[other], &c, NOW), Decision::Act(_)));
    }

    #[test]
    fn review_round_accepts_a_review_carried_to_this_head() {
        // The old poller carried the review across a rebase-only push to head bbbb (its
        // `set_review_diff`, read as a reviewed-head mark for this head): no new round.
        let c = ctx(TaskStatus::Claimed);
        let carried = mark(json!({"reviewed_head": "bbbbbbbb2", "patch_hash": "hash-0"}));
        assert_eq!(
            rule(&due(), &[carried], &c, NOW).reason(),
            "a review was carried forward to head bbbbbbb"
        );
    }

    #[test]
    fn review_round_skips_failing_ci() {
        let mut s = due();
        s.checks.rollup = CheckRollup::Failing;
        assert_eq!(
            rule(&s, &[], &ctx(TaskStatus::Claimed), NOW).reason(),
            "CI is failing on head bbbbbbb; no round while it fails"
        );
    }

    fn bot_request(at: OffsetDateTime) -> crate::delivery::engine::model::Comment {
        comment(
            "c-bot",
            person("axle-engine[bot]", true),
            &format!("@codex review\n\n{REQUEST_MARKER}"),
            at,
        )
    }

    #[test]
    fn review_round_tells_the_owner_when_the_bot_request_lapses() {
        let c = ctx(TaskStatus::Claimed);
        let asked = datetime!(2026-12-09 11:50 UTC);
        let mut s = due();
        s.conversation.comments.push(bot_request(asked));
        let here = mark(json!({ "requested_head": HEAD }));
        // Pending until the timeout.
        assert!(
            rule(&s, std::slice::from_ref(&here), &c, NOW)
                .reason()
                .contains("is pending")
        );
        let later = asked + time::Duration::minutes(31);
        let a = act(rule(&s, std::slice::from_ref(&here), &c, later));
        assert_eq!(
            a.kind,
            ActionKind::NoteReviewWanted {
                round: 2,
                ignored_at: Some(asked)
            }
        );
        assert_eq!(
            a.idempotency_key,
            "review_round:github.com/acme/web#7@bbbbbbbb2:note_review_wanted"
        );
        assert!(a.reason.starts_with(
            "Codex did not answer Axle's request at 2026-12-09T11:50:00Z in 30m (it answers \
             only requests from people): tell the owner to ask for round 2 on head bbbbbbb"
        ));
        // Later passes decide the same note (one key per head), never another request.
        let much_later = later + time::Duration::hours(3);
        let again = act(rule(&s, std::slice::from_ref(&here), &c, much_later));
        assert_eq!(again.idempotency_key, a.idempotency_key);
        assert!(!matches!(again.kind, ActionKind::RequestReview { .. }));
        // A timed mark for this head without the comment is Axle's (a bot's) request too.
        let timed = mark(json!({ "requested_head": HEAD, "at": "2026-12-09T11:50:00Z" }));
        assert!(matches!(
            act(rule(&due(), &[timed], &c, later)).kind,
            ActionKind::NoteReviewWanted {
                ignored_at: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn review_round_reasks_when_a_persons_request_lapses() {
        let c = ctx(TaskStatus::Claimed);
        let asked = datetime!(2026-12-09 11:50 UTC);
        let later = asked + time::Duration::minutes(31);
        let here = mark(json!({ "requested_head": HEAD }));
        // The owner asked after Axle's request (or Axle's credential is a person's token):
        // a person's request that lapsed is asked again, as before.
        let mut s = due();
        s.conversation
            .comments
            .push(bot_request(asked - time::Duration::minutes(40)));
        s.conversation
            .comments
            .push(comment("c1", person("octo", false), "@codex review", asked));
        let a = act(rule(&s, std::slice::from_ref(&here), &c, later));
        assert!(matches!(a.kind, ActionKind::RequestReview { round: 2, .. }));
        assert!(
            a.idempotency_key
                .ends_with(&format!(":after:{}", asked.unix_timestamp()))
        );
        let mut s = due();
        s.conversation.comments.push(comment(
            "c2",
            person("octo", false),
            &format!("@codex review\n\n{REQUEST_MARKER}"),
            asked,
        ));
        let timed = mark(json!({ "requested_head": HEAD, "at": "2026-12-09T11:50:30Z" }));
        assert!(matches!(
            act(rule(&s, &[here, timed], &c, later)).kind,
            ActionKind::RequestReview { .. }
        ));
    }

    #[test]
    fn review_round_takes_the_marks_author_from_its_own_request() {
        // Axle asked with a person's token, then switched to its GitHub App and asked again
        // for this head before any round. The backfilled mark is timed at the newest marker
        // comment, the bot's: its lapse tells the owner, not another ignored bot request.
        let c = ctx(TaskStatus::Claimed);
        let asked = datetime!(2026-12-09 11:50 UTC);
        let mut s = due();
        s.conversation.comments.push(comment(
            "c-pat",
            person("octo", false),
            &format!("@codex review\n\n{REQUEST_MARKER}"),
            asked - time::Duration::minutes(40),
        ));
        s.conversation.comments.push(bot_request(asked));
        let timed = mark(json!({ "requested_head": HEAD, "at": "2026-12-09T11:50:00Z" }));
        let a = act(rule(&s, &[timed], &c, asked + time::Duration::minutes(31)));
        assert_eq!(
            a.kind,
            ActionKind::NoteReviewWanted {
                round: 2,
                ignored_at: Some(asked)
            }
        );
    }

    #[test]
    fn review_round_ignores_a_newer_request_for_another_head() {
        // Axle's GitHub App asked for this head; a person's marker request that came later
        // (for another head, its mark not this head's) does not make this mark a person's.
        let c = ctx(TaskStatus::Claimed);
        let asked = datetime!(2026-12-09 11:50 UTC);
        let mut s = due();
        s.conversation.comments.push(bot_request(asked));
        s.conversation.comments.push(comment(
            "c-pat",
            person("octo", false),
            &format!("@codex review\n\n{REQUEST_MARKER}"),
            asked + time::Duration::minutes(20),
        ));
        let timed = mark(json!({ "requested_head": HEAD, "at": "2026-12-09T11:50:00Z" }));
        let r = rule(&s, &[timed], &c, asked + time::Duration::minutes(60));
        // The person's request at 12:10 is the newest and lapsed at 12:40: Codex ignored a
        // person, not the bot, so the engine asks again instead of telling the owner.
        assert!(matches!(act(r).kind, ActionKind::RequestReview { .. }));
    }

    #[test]
    fn review_round_pairs_a_mark_with_the_request_comment_it_names() {
        // Two heads' requests seconds apart: Axle's GitHub App asked for this head, and a
        // person's marker request for the earlier head sits nearer the mark's time. The mark
        // names its own comment, so the person's request does not make it a person's: the
        // lapse tells the owner instead of asking the bot's ignored way again.
        let c = ctx(TaskStatus::Claimed);
        let asked = datetime!(2026-12-09 11:50 UTC);
        let mut s = due();
        s.conversation
            .comments
            .push(bot_request(asked - time::Duration::seconds(3)));
        s.conversation.comments.push(comment(
            "c-pat",
            person("octo", false),
            &format!("@codex review\n\n{REQUEST_MARKER}"),
            asked - time::Duration::seconds(1),
        ));
        let timed = mark(json!({
            "requested_head": HEAD,
            "at": "2026-12-09T11:50:00Z",
            "request_comment": "c-bot",
        }));
        let later = asked + time::Duration::minutes(31);
        assert_eq!(
            act(rule(&s, &[timed], &c, later)).kind,
            ActionKind::NoteReviewWanted {
                round: 2,
                ignored_at: Some(asked)
            }
        );
        // The same mark naming the person's comment is a person's request: ask again.
        let theirs = mark(json!({
            "requested_head": HEAD,
            "at": "2026-12-09T11:50:00Z",
            "request_comment": "c-pat",
        }));
        assert!(matches!(
            act(rule(&s, &[theirs], &c, later)).kind,
            ActionKind::RequestReview { .. }
        ));
    }

    #[test]
    fn review_round_stops_once_a_round_answers_the_note() {
        let c = ctx(TaskStatus::Claimed);
        let asked = datetime!(2026-12-09 11:50 UTC);
        let mut s = due();
        s.conversation.comments.push(bot_request(asked));
        // The owner asked after the note and Codex reviewed the head.
        s.reviews.items.push(review(
            codex(),
            HEAD,
            Some(1),
            asked + time::Duration::hours(1),
        ));
        let here = mark(json!({ "requested_head": HEAD }));
        assert_eq!(
            rule(&s, &[here], &c, asked + time::Duration::hours(2)).reason(),
            "Codex reviewed head bbbbbbb"
        );
    }

    #[test]
    fn review_round_asks_for_a_new_head_before_telling_the_owner() {
        let c = ctx(TaskStatus::Claimed);
        let asked = datetime!(2026-12-09 11:50 UTC);
        // Axle's request was for an earlier head (its mark names that head); the owner was
        // told there. On the new head Axle asks once first.
        let mut s = due();
        s.conversation.comments.push(bot_request(asked));
        let old = mark(json!({ "requested_head": "ccccccc3" }));
        let later = asked + time::Duration::hours(1);
        let a = act(rule(&s, &[old], &c, later));
        assert!(matches!(a.kind, ActionKind::RequestReview { round: 2, .. }));
        // That request lapses too: now the owner is told, once for this head.
        let asked2 = later + time::Duration::minutes(1);
        s.conversation.comments.push(bot_request(asked2));
        let here = mark(json!({ "requested_head": HEAD }));
        let a = act(rule(&s, &[here], &c, asked2 + time::Duration::minutes(31)));
        assert_eq!(
            a.kind,
            ActionKind::NoteReviewWanted {
                round: 2,
                ignored_at: Some(asked2)
            }
        );
    }
}
