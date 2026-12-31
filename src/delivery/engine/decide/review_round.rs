//! `review_round`: ask the review service for its next round, ported from
//! `service::delivery::review_rounds::decide` and run for any in-flight task whose PR is
//! open, whatever the task's status (G3). A round is due when the PR is not a draft, CI is
//! not failing, the head was not reviewed (and no review carries forward to it), every
//! thread is settled, and no request is pending. "Pending" is
//! worked out from the snapshot (a request newer than the last round) or a mark of a request
//! Axle sent for this head, and lapses after `review_timeout`; the rule then asks again and
//! says why. Codex answers only requests from people: when the lapsed request is a bot's
//! (Axle's GitHub App) and Axle asked for this head, the rule tells the owner to ask instead
//! (`NoteReviewWanted`, once per head) and does not post the request again; a new head gets
//! Axle's own request first. At `review_max_rounds` it posts the cap note once instead.
//!
//! Round 1 is the reviewer's own, posted when the PR opens; the rule waits for it
//! (`first_round`) and asks for it when the reviewer replied without reviewing (a setup
//! message, a usage limit, an error) or posted nothing within `first_round_wait` of the PR
//! being opened or marked ready.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::marks::{
    AT, PATCH_HASH, REQUEST_COMMENT, REQUESTED_HEAD, REVIEWED_COMMITS, REVIEWED_HEAD,
};
use super::{Action, ActionKind, Decision, RuleContext, RuleId, pr_label, short};
use crate::delivery::engine::model::{CheckRollup, PrSnapshot};
use crate::delivery::engine::review::{
    ReviewRound as Round, blocking_rounds, distinct_rounds, rechecks, reviewed,
};
use crate::domain::review_capped;
use crate::service::delivery::review_rounds::{REQUEST_MARKER, request_head};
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

/// The mark (its `rule` column, followed by `#<seq>`) where the engine records a head's patch
/// context as it saw it: `{"patch_head", "patch_target", "patch_hash", "patch_seq"}`. A
/// head gets a new context (the next `seq`) whenever its target branch or its patch hash
/// changes, such as a retarget without a push: the diff against another base is another
/// patch. `patch_hash` is null when the head's patch was not known in that context.
pub const PATCH_MARK: &str = "review_round.patch";
/// The mark (its `rule` column, followed by `#<seq>` of the head's patch context it was
/// carried in) of a review the engine carried forward to a head:
/// `{"reviewed_head", "carried_from", "carried_at", "carried_target", "carried_hash"}`. It
/// holds only while the head's patch context is the one it was carried in (`carry_holds`):
/// a retarget without a push that changes the patch makes it stale, so the head gets its
/// round. It names no `patch_hash`, so a later head is judged against the reviewer's newest
/// round, never against a carried head.
pub const CARRY_MARK: &str = "review_round.carry";
/// The target branch a `CARRY_MARK` was carried against.
pub const CARRIED_TARGET: &str = "carried_target";
/// The patch hash a `CARRY_MARK` was carried with.
pub const CARRIED_HASH: &str = "carried_hash";
/// The head a `PATCH_MARK` records.
pub const PATCH_HEAD: &str = "patch_head";
/// The target branch a `PATCH_MARK`'s hash was read against.
pub const PATCH_TARGET: &str = "patch_target";
/// A `PATCH_MARK`'s place among its head's contexts (0 first).
pub const PATCH_SEQ: &str = "patch_seq";
/// The reviewed head a `CARRY_MARK`'s review came from.
pub const CARRIED_FROM: &str = "carried_from";
/// How long after a round a newer patch context of the reviewed head (with another hash)
/// makes the reviewed patch ambiguous: the engine records a retarget only when it next
/// reads the PR, so a context it recorded shortly after the round may be the one reviewed.
pub const CONTEXT_SLACK: time::Duration = time::Duration::minutes(15);

/// A review that carries forward to the snapshot's head: `from` is the reviewed head with
/// the same patch `hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carry {
    pub from: String,
    pub hash: String,
}

/// One recorded patch context of a head (`PATCH_MARK`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchContext {
    pub seq: i64,
    pub target: Option<String>,
    pub hash: Option<String>,
    pub at: OffsetDateTime,
}

/// `head`'s recorded patch contexts, oldest first.
pub fn patch_contexts(marks: &[EngineMark], head: &str) -> Vec<PatchContext> {
    let mut out: Vec<PatchContext> = marks
        .iter()
        .filter(|m| m.rule.starts_with(PATCH_MARK))
        .filter(|m| mark_str(m, PATCH_HEAD).is_some_and(|h| same(h, head)))
        .map(|m| PatchContext {
            seq: m
                .detail
                .get(PATCH_SEQ)
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            target: mark_str(m, PATCH_TARGET).map(str::to_string),
            hash: mark_str(m, PATCH_HASH)
                .filter(|h| !h.is_empty())
                .map(str::to_string),
            at: m.created_at,
        })
        .collect();
    out.sort_by_key(|c| (c.seq, c.at));
    out
}

/// The patch mark to record for `s`'s head, as its `rule` column and detail, when the head's
/// newest recorded context is not the snapshot's (another target branch or hash), or the
/// head has none and its hash is known. A head first seen without a hash records nothing; a
/// context change to an unknown hash is recorded (null), so an older context is never taken
/// for the newer one.
pub fn patch_mark_due(s: &PrSnapshot, marks: &[EngineMark]) -> Option<(String, serde_json::Value)> {
    let head = s.change.head_sha.as_str();
    let target = s.change.target_branch.as_str();
    let hash = s.change.patch_hash.as_deref().filter(|h| !h.is_empty());
    let seq = match patch_contexts(marks, head).last() {
        None if hash.is_none() => return None,
        None => 0,
        Some(c) if c.target.as_deref() == Some(target) && c.hash.as_deref() == hash => {
            return None;
        }
        Some(c) => c.seq + 1,
    };
    Some((
        format!("{PATCH_MARK}#{seq}"),
        serde_json::json!({
            PATCH_HEAD: head,
            PATCH_TARGET: target,
            PATCH_HASH: hash,
            PATCH_SEQ: seq,
        }),
    ))
}

/// The patch hash `round` reviewed: the hash of the reviewed head's context that was current
/// when the round was posted (the newest recorded at or before it, else the first). `None`
/// when that is unknown or ambiguous: no context recorded, the first one recorded more than
/// `CONTEXT_SLACK` after the round, the round's time unknown while the head had contexts
/// with different hashes, or a later context with another hash recorded within
/// `CONTEXT_SLACK` of the round. Otherwise contexts that all have the same hash agree.
pub fn reviewed_hash(round: &Round, marks: &[EngineMark]) -> Option<String> {
    let ctxs = patch_contexts(marks, &round.sha);
    // First seen long after the round: the head may have been retargeted in between.
    if let (Some(at), Some(c)) = (round.at, ctxs.first())
        && c.at > at + CONTEXT_SLACK
    {
        return None;
    }
    let first = ctxs.first()?.hash.clone()?;
    if ctxs
        .iter()
        .all(|c| c.hash.as_deref() == Some(first.as_str()))
    {
        return Some(first);
    }
    let at = round.at?;
    let i = ctxs.iter().rposition(|c| c.at <= at).unwrap_or(0);
    let hash = ctxs[i].hash.clone()?;
    let late = ctxs[i + 1..]
        .iter()
        .any(|c| c.hash.as_deref() != Some(hash.as_str()) && c.at <= at + CONTEXT_SLACK);
    (!late).then_some(hash)
}

/// Whether the reviewer's newest round carries forward to `s`'s head: the head was not
/// reviewed, its patch hash is known, and it equals the patch the newest round reviewed
/// (`reviewed_hash`, from the engine's `PATCH_MARK`s of that head). A rebase or restack
/// that changes no file's patch then needs no new round. Anything unknown or ambiguous (no
/// hash on either side, no round, a retarget near the round) is no carry, so the head gets
/// its round as before. Only the newest round counts: going back to the patch of an older
/// round after a later one is a change to review.
pub fn carry_from(s: &PrSnapshot, rounds: &[Round], marks: &[EngineMark]) -> Option<Carry> {
    let head = s.change.head_sha.as_str();
    let hash = s.change.patch_hash.as_deref().filter(|h| !h.is_empty())?;
    if reviewed(rounds, head) {
        return None;
    }
    let last = rounds.last()?;
    if same(&last.sha, head) {
        return None;
    }
    if reviewed_hash(last, marks)? != hash {
        return None;
    }
    // The reviewed head's full SHA, as recorded (a round may name a prefix).
    let from = marks
        .iter()
        .filter(|m| m.rule.starts_with(PATCH_MARK))
        .find_map(|m| mark_str(m, PATCH_HEAD).filter(|h| same(h, &last.sha)))
        .unwrap_or(&last.sha)
        .to_string();
    Some(Carry {
        from,
        hash: hash.to_string(),
    })
}

/// A request for an earlier head still applies to this head when both heads have the same
/// known patch. Keep waiting for the reviewer while that request is within its normal
/// timeout. Every part of the link must be explicit: the request mark names its head and
/// time, and that head has a patch context recorded before the request. Missing or ambiguous
/// context falls through to the usual request decision.
fn pending_request_on_same_patch(
    s: &PrSnapshot,
    marks: &[EngineMark],
    rounds: &[Round],
    now: OffsetDateTime,
    timeout: time::Duration,
) -> Option<(String, OffsetDateTime)> {
    let head = s.change.head_sha.as_str();
    let hash = s.change.patch_hash.as_deref().filter(|h| !h.is_empty())?;
    // With no round yet (round 1), every request is after the last round.
    let last_at = rounds.last().and_then(|r| r.at);
    marks.iter().find_map(|m| {
        let requested_head = mark_str(m, REQUESTED_HEAD)?;
        if same(requested_head, head) {
            return None;
        }
        let asked = OffsetDateTime::parse(mark_str(m, AT)?, &Rfc3339).ok()?;
        if now < asked || now - asked >= timeout || last_at.is_some_and(|at| asked <= at) {
            return None;
        }
        let contexts = patch_contexts(marks, requested_head);
        let requested_hash = contexts
            .iter()
            .rev()
            .find(|context| context.at <= asked)?
            .hash
            .as_deref()?;
        if requested_hash != hash {
            return None;
        }
        // If we cannot order a review of the requested head against the request, don't
        // infer that the request is still pending.
        if rounds
            .iter()
            .any(|round| same(&round.sha, requested_head) && round.at.is_none_or(|at| at >= asked))
        {
            return None;
        }
        Some((requested_head.to_string(), asked))
    })
}

/// Whether request comment `body`, posted at `asked`, is Axle's request for an earlier head
/// that no longer stands for `s`'s head: its attribution line names another head
/// (`request_head`), and either the reviewer answered it on that head (a round there at or
/// after it) or that head's patch, as recorded before the request, is not known to be the
/// snapshot's. A request on the same recorded patch stays pending across a pure rebase, as
/// `pending_request_on_same_patch` reads Axle's marks. A request that names `s`'s head, or
/// no head (a manual one), is not for another head.
pub fn request_for_another_head(
    body: &str,
    asked: OffsetDateTime,
    s: &PrSnapshot,
    marks: &[EngineMark],
    rounds: &[Round],
) -> bool {
    let Some(named) = request_head(body) else {
        return false;
    };
    if same(&named, &s.change.head_sha) {
        return false;
    }
    let answered_there = rounds
        .iter()
        .any(|r| same(&r.sha, &named) && r.at.is_none_or(|at| at >= asked));
    let hash = s.change.patch_hash.as_deref().filter(|h| !h.is_empty());
    let same_patch = hash.is_some()
        && patch_contexts(marks, &named)
            .iter()
            .rev()
            .find(|c| c.at <= asked)
            .and_then(|c| c.hash.as_deref())
            == hash;
    answered_there || !same_patch
}

/// Whether `m` still holds for `s`'s head: any mark but a `CARRY_MARK`, or a `CARRY_MARK`
/// whose carried target branch and patch hash are the snapshot's. A carry whose context
/// changed since (a retarget without a push), or whose context it does not name, certifies
/// nothing.
pub fn carry_holds(m: &EngineMark, s: &PrSnapshot) -> bool {
    if !m.rule.starts_with(CARRY_MARK) {
        return true;
    }
    let hash = s.change.patch_hash.as_deref().filter(|h| !h.is_empty());
    hash.is_some()
        && mark_str(m, CARRIED_HASH) == hash
        && mark_str(m, CARRIED_TARGET) == Some(s.change.target_branch.as_str())
}

/// The review carried forward to `s`'s head by a rebase-only push (`record_review_carry`):
/// the mark that names the head as reviewed and still holds (`carry_holds`), a `CARRY_MARK`
/// or the old poller's reviewed-head mark. It counts only while the head has no round of its
/// own in `rounds`: once the reviewer reviewed the head, that round decides, clean or not.
/// Auto-complete counts it as a review; auto-merge also needs a clean round on the head it
/// came from (`CARRIED_FROM`).
pub fn carried_to<'a>(
    s: &PrSnapshot,
    marks: &'a [EngineMark],
    rounds: &[Round],
) -> Option<&'a EngineMark> {
    let head = s.change.head_sha.as_str();
    if reviewed(rounds, head) {
        return None;
    }
    marks
        .iter()
        .filter(|m| carry_holds(m, s))
        .find(|m| mark_str(m, REVIEWED_HEAD).is_some_and(|h| same(h, head)))
}

/// `marks` without the carries that no longer hold for `s` (`carry_holds`).
pub fn live_marks(s: &PrSnapshot, marks: &[EngineMark]) -> Vec<EngineMark> {
    marks
        .iter()
        .filter(|m| carry_holds(m, s))
        .cloned()
        .collect()
}

/// The newest request for `s`'s head after `after` (every one when `None`), with whether a
/// bot made it: a comment asking the reviewer (not by the reviewer itself), or a request Axle
/// marked for this head. Codex answers only requests from people, so a bot's request (Axle's
/// GitHub App) that lapses is not asked again.
fn newest_request(
    s: &PrSnapshot,
    marks: &[EngineMark],
    ctx: &RuleContext,
    rounds: &[Round],
    after: Option<OffsetDateTime>,
) -> Option<(OffsetDateTime, bool)> {
    let head = s.change.head_sha.as_str();
    let after_last = |t: OffsetDateTime| after.is_none_or(|l| t > l);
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
        // Axle's request for an earlier head (its attribution line names it) is not
        // pending on this one unless that head had the same patch: Axle asks for the new
        // head. One naming this head, or none, is.
        .filter(|c| !request_for_another_head(&c.body, c.created_at, s, marks, rounds))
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
    requests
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
        .max_by_key(|(t, _)| *t)
}

/// Whole minutes from `now` until `due`, rounded up (at least 1).
fn minutes_left(now: OffsetDateTime, due: OffsetDateTime) -> i64 {
    ((due - now).whole_seconds() + 59).div_euclid(60).max(1)
}

/// Round 1, while the reviewer has no round on the PR. The reviewer reviews it by itself when
/// the PR opens, so Axle waits for it, then asks:
/// - a request newer than the reviewer's last non-review reply (or with none) is pending,
///   then lapses after `review_timeout` as a later round's does;
/// - a non-review reply (`ReviewService::non_review_reply`: a setup message, a usage limit,
///   an error) asks for round 1 at once, or, when it answered a request, after
///   `review_timeout`, so a reviewer that keeps failing is not asked in a loop;
/// - with neither, round 1 is requested once `first_round_wait` passed since the PR was
///   opened or marked ready (`ChangeRequest::ready_since`).
///
/// Round 1 counts toward `review_max_rounds` as any round does. Every key here is scoped
/// `:after:<time>` (the lapsed request, the reply, or when the PR became ready), so the
/// performer posts it as a re-request: Axle may have asked on this head before (an earlier
/// ready period, or the request a reply answered), and each attempt is its own action.
fn first_round(
    s: &PrSnapshot,
    marks: &[EngineMark],
    ctx: &RuleContext,
    now: OffsetDateTime,
) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::REVIEW_ROUND, reason);
    let name = ctx.reviewer.name();
    let head = s.change.head_sha.as_str();
    let pr = pr_label(s);
    let max = ctx.review_max_rounds;
    let timeout = ctx.review_timeout;
    let request = |what: String, tail: String| {
        let (kind, reason) = if ctx.can_write {
            (
                ActionKind::RequestReview {
                    service: ctx.reviewer.id(),
                    round: 1,
                    counted: true,
                },
                format!("{what}; request round 1 of {max} on head {}", short(head)),
            )
        } else {
            (
                ActionKind::NoteReviewWanted {
                    round: 1,
                    counted: true,
                    ignored_at: None,
                },
                format!(
                    "{what}; no write credential; tell the owner to request round 1 of {max} on \
                     head {}",
                    short(head)
                ),
            )
        };
        Decision::Act(Action {
            rule: RuleId::REVIEW_ROUND,
            idempotency_key: format!("review_round:{pr}@{head}:{}{tail}", kind.word()),
            reason,
            kind,
        })
    };
    // Only a reply since the PR was last marked ready: marking it ready again gives the
    // reviewer a new chance to review by itself.
    let reply = s
        .conversation
        .comments
        .iter()
        .filter(|c| s.change.ready_at.is_none_or(|r| c.created_at >= r))
        .filter_map(|c| ctx.reviewer.non_review_reply(c).map(|l| (c.created_at, l)))
        .max_by_key(|(t, _)| *t);
    // Axle's request for an earlier head with the same patch (a pure rebase since) still
    // stands for this one while it is within its timeout, even when its comment is no
    // longer in the snapshot.
    let ready_at = s.change.ready_at;
    if let Some((from, at)) = pending_request_on_same_patch(s, marks, &[], now, timeout)
        && reply.as_ref().is_none_or(|(r, _)| at > *r)
        && ready_at.is_none_or(|r| at > r)
    {
        return skip(format!(
            "a review request at {} is pending on head {} with the same patch; waiting for \
             {name}'s first round",
            when(at),
            short(&from)
        ));
    }
    // Likewise only a request since the PR was last marked ready.
    let asked = newest_request(s, marks, ctx, &[], ready_at);
    if let Some((at, bot)) = asked.filter(|(t, _)| reply.as_ref().is_none_or(|(r, _)| t > r)) {
        if now - at < timeout {
            return skip(format!(
                "a review request at {} is pending; waiting for {name}'s first round",
                when(at)
            ));
        }
        let asked_here = marks
            .iter()
            .any(|m| mark_str(m, REQUESTED_HEAD).is_some_and(|h| same(h, head)));
        if bot && asked_here {
            return Decision::Act(Action {
                rule: RuleId::REVIEW_ROUND,
                idempotency_key: format!("review_round:{pr}@{head}:note_review_wanted"),
                reason: format!(
                    "{name} did not answer Axle's request at {} in {}m (it answers only \
                     requests from people): tell the owner to ask for round 1 of {max} on head {}",
                    when(at),
                    timeout.whole_minutes(),
                    short(head)
                ),
                kind: ActionKind::NoteReviewWanted {
                    round: 1,
                    counted: true,
                    ignored_at: Some(at),
                },
            });
        }
        return request(
            format!(
                "the request at {} went unanswered for {}m",
                when(at),
                timeout.whole_minutes()
            ),
            format!(":after:{}", at.unix_timestamp()),
        );
    }
    if let Some((at, line)) = reply {
        // The reply answered a request: ask again after the timeout, not at once.
        if asked.is_some() && now < at + timeout {
            return skip(format!(
                "{name} replied without reviewing at {}: {line}; asking again in {} min",
                when(at),
                minutes_left(now, at + timeout)
            ));
        }
        return request(
            format!("{name} replied without reviewing: {line}"),
            format!(":reply:after:{}", at.unix_timestamp()),
        );
    }
    let Some(since) = s.change.ready_since() else {
        return skip(format!(
            "waiting for {name}'s first round; round 1 is its own (when the PR became ready \
             is unknown)"
        ));
    };
    let due = since + ctx.first_round_wait;
    if now < due {
        return skip(format!(
            "waiting for {name}'s first round ({} min left)",
            minutes_left(now, due)
        ));
    }
    let became = if s
        .change
        .ready_at
        .is_some_and(|r| Some(r) == s.change.ready_since())
    {
        "was marked ready"
    } else {
        "opened"
    };
    request(
        format!(
            "{name} posted no round in the {}m since the PR {became} at {}",
            ctx.first_round_wait.whole_minutes(),
            when(since)
        ),
        format!(":first_round_wait:after:{}", since.unix_timestamp()),
    )
}

pub fn rule(
    s: &PrSnapshot,
    marks: &[EngineMark],
    ctx: &RuleContext,
    now: OffsetDateTime,
) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::REVIEW_ROUND, reason);
    // Requests are off: no request and no note. The carry and patch marks are recorded
    // before the decision (`record_review_carry`) and auto-complete reads them on its own.
    if ctx.review_max_rounds <= 0 {
        return skip("review requests are off (review.request_as = none)".into());
    }
    let marks = &live_marks(s, marks)[..];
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
    if let Some(m) = marks
        .iter()
        .find(|m| mark_str(m, REVIEWED_HEAD).is_some_and(|h| same(h, head)))
    {
        return skip(match mark_str(m, CARRIED_FROM) {
            Some(from) => format!(
                "a review was carried forward to head {} from reviewed head {} (the same patch)",
                short(head),
                short(from)
            ),
            None => format!("a review was carried forward to head {}", short(head)),
        });
    }
    if rounds.is_empty() && extra.is_empty() {
        return first_round(s, marks, ctx, now);
    }
    // The old poller's reviewed patch (`{"reviewed_head", "patch_hash"}`) carries only
    // from the reviewer's newest round, as `carry_from` does: going back to the patch of an
    // older round after a later one is a change to review.
    let newest = |h: &str| rounds.last().is_none_or(|r| same(&r.sha, h));
    if let Some(patch) = s.change.patch_hash.as_deref()
        && let Some(m) = marks.iter().rev().find(|m| {
            mark_str(m, PATCH_HASH) == Some(patch)
                && mark_str(m, REVIEWED_HEAD).is_some_and(|h| !same(h, head) && newest(h))
        })
    {
        return skip(format!(
            "head {} has the same patch as reviewed head {}: the review carries forward",
            short(head),
            short(mark_str(m, REVIEWED_HEAD).unwrap_or_default())
        ));
    }
    // A rebase or restack of the newest reviewed head: the review carries forward (the
    // rule pass records the carry as a `CARRY_MARK` for auto-complete and the stack).
    if let Some(c) = carry_from(s, &rounds, marks) {
        return skip(format!(
            "head {} has the same patch as {name}'s last reviewed head {}: the review carries \
             forward",
            short(head),
            short(&c.from)
        ));
    }
    if let Some((from, at)) =
        pending_request_on_same_patch(s, marks, &rounds, now, ctx.review_timeout)
    {
        return skip(format!(
            "a review request at {} is pending on head {} with the same patch; waiting for {name}",
            when(at),
            short(&from)
        ));
    }
    let Some(last) = rounds.last() else {
        return skip(format!(
            "{name}'s last round is not in the snapshot; nothing to compare the head with"
        ));
    };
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
    let asked = newest_request(s, marks, ctx, &rounds, last.at);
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
    // Every review (counted or a re-check), and the counted ones: a round after one without
    // valid blocking findings is a re-check. Commits known only from marks count.
    let reviews = distinct_rounds(&rounds, &extra) as i64;
    let blocking = blocking_rounds(&rounds, s, ctx.reviewer, ctx.review_blocking_severity);
    let count = reviews - rechecks(&blocking) as i64;
    let counted = blocking.last().copied().unwrap_or(true);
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
    let capped = counted && count >= max;
    if review_capped(count, max, counted, reviews) {
        let what = if capped {
            format!("review cap reached ({count} of {max} rounds)")
        } else {
            format!(
                "review re-check ceiling reached ({reviews} reviews, {count} of {max} counted rounds)"
            )
        };
        if s.conversation
            .comments
            .iter()
            .any(|c| ctx.reviewer.is_cap_note(&c.body))
        {
            return skip(format!("{what}; the cap note is on the PR"));
        }
        if !ctx.can_write {
            return skip(format!(
                "{what}; no write credential to post the cap note, so the owner decides"
            ));
        }
        return Decision::Act(Action {
            rule: RuleId::REVIEW_ROUND,
            idempotency_key: format!("review_round:{pr}@{head}:note_review_cap"),
            reason: format!(
                "a round is due on head {} but the {what}: post the cap note",
                short(head)
            ),
            kind: ActionKind::NoteReviewCap {
                rounds: count,
                max,
                reviews: (!capped).then_some(reviews),
            },
        });
    }
    let round = if counted { count + 1 } else { count };
    let label = if counted {
        format!("round {round} of {max}")
    } else {
        format!("re-check (not counted; {round} of {max} rounds used)")
    };
    let why = format!(
        "{name}'s last round on {} is not carried to head {}, every thread is settled and the \
         head is not reviewed: {label}",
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
                 from people): tell the owner to ask for {} on head {}; {why}",
                when(at),
                ctx.review_timeout.whole_minutes(),
                if counted {
                    format!("round {round}")
                } else {
                    format!("a {label}")
                },
                short(head)
            ),
            kind: ActionKind::NoteReviewWanted {
                round,
                counted,
                ignored_at: Some(at),
            },
        });
    }
    let kind = if ctx.can_write {
        ActionKind::RequestReview {
            service: ctx.reviewer.id(),
            round,
            counted,
        }
    } else {
        ActionKind::NoteReviewWanted {
            round,
            counted,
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

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[
            State,
            Draft,
            Head,
            Base,
            Meta,
            Checks,
            Reviews,
            Threads,
            Conversation,
        ])
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[crate::store::EngineMark],
        ctx: &super::RuleContext,
        now: time::OffsetDateTime,
    ) -> Decision {
        if ctx.review_max_rounds <= 0 {
            return Decision::skip(
                RuleId("review_round"),
                "review requests are off (review.request_as = none)",
            );
        }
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
            replies: Vec::new(),
            number: None,
            repliers: Vec::new(),
            resolved: true,
            outdated: false,
            side: None,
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
                round: 2,
                counted: true,
            }
        );
        assert_eq!(
            a.idempotency_key,
            "review_round:github.com/acme/web#7@bbbbbbbb2:request_review"
        );
        assert!(
            a.reason.starts_with(
                "request Codex's last round on aaaaaaa is not carried to head bbbbbbb"
            )
        );
    }

    #[test]
    fn review_round_skips_when_requests_are_disabled() {
        let mut c = ctx(TaskStatus::Claimed);
        c.review_max_rounds = 0;
        assert_eq!(
            rule(&due(), &[], &c, NOW).reason(),
            "review requests are off (review.request_as = none)"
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
            "waiting for Codex's first round; round 1 is its own (when the PR became ready is \
             unknown)"
        );
    }

    const SETUP: &str = "To use Codex here, [create an environment for this repo](https://chatgpt.com/codex/settings/environments).";

    /// An open PR on `HEAD` with no round, opened at `opened`.
    fn fresh(opened: OffsetDateTime) -> PrSnapshot {
        let mut s = snapshot(HEAD);
        s.change.opened_at = Some(opened);
        s
    }

    #[test]
    fn first_round_is_requested_at_once_after_a_setup_reply() {
        // #404: Codex answered the new PR with its setup message 8 seconds after it opened.
        let mut s = fresh(datetime!(2026-12-09 11:58 UTC));
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            SETUP,
            datetime!(2026-12-09 11:58:08 UTC),
        ));
        let a = act(rule(&s, &[], &ctx(TaskStatus::Claimed), NOW));
        assert_eq!(
            a.kind,
            ActionKind::RequestReview {
                service: "codex",
                round: 1,
                counted: true,
            }
        );
        assert_eq!(
            a.reason,
            "Codex replied without reviewing: To use Codex here, create an environment for this \
             repo.; request round 1 of 3 on head bbbbbbb"
        );
        assert_eq!(
            a.idempotency_key,
            format!(
                "review_round:github.com/acme/web#7@bbbbbbbb2:request_review:reply:after:{}",
                datetime!(2026-12-09 11:58:08 UTC).unix_timestamp()
            )
        );
        // Without a write credential the owner is told instead.
        let mut c = ctx(TaskStatus::Claimed);
        c.can_write = false;
        assert_eq!(
            act(rule(&s, &[], &c, NOW)).kind,
            ActionKind::NoteReviewWanted {
                round: 1,
                counted: true,
                ignored_at: None
            }
        );
        // Round 1 counts toward the cap like any round: a cap of 1 still allows it.
        let mut c = ctx(TaskStatus::Claimed);
        c.review_max_rounds = 1;
        assert!(matches!(
            act(rule(&s, &[], &c, NOW)).kind,
            ActionKind::RequestReview { round: 1, .. }
        ));
    }

    #[test]
    fn first_round_waits_out_the_grace_then_requests() {
        let c = ctx(TaskStatus::Claimed);
        // Opened 10 minutes ago, wait 15: 5 minutes left.
        let s = fresh(datetime!(2026-12-09 11:50 UTC));
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "waiting for Codex's first round (5 min left)"
        );
        // Partial minutes round up.
        assert_eq!(
            rule(&s, &[], &c, NOW + time::Duration::seconds(30)).reason(),
            "waiting for Codex's first round (5 min left)"
        );
        // Past the wait: request round 1.
        let a = act(rule(&s, &[], &c, NOW + time::Duration::minutes(5)));
        assert_eq!(
            a.kind,
            ActionKind::RequestReview {
                service: "codex",
                round: 1,
                counted: true,
            }
        );
        assert_eq!(
            a.idempotency_key,
            format!(
                "review_round:github.com/acme/web#7@bbbbbbbb2:request_review:first_round_wait:after:{}",
                datetime!(2026-12-09 11:50 UTC).unix_timestamp()
            )
        );
        assert!(
            a.reason.starts_with(
                "Codex posted no round in the 15m since the PR opened at 2026-12-09T11:50:00Z"
            ),
            "{}",
            a.reason
        );
        // A PR marked ready later counts from then.
        let mut ready = fresh(datetime!(2026-12-09 09:00 UTC));
        ready.change.ready_at = Some(datetime!(2026-12-09 11:55 UTC));
        assert_eq!(
            rule(&ready, &[], &c, NOW).reason(),
            "waiting for Codex's first round (10 min left)"
        );
        assert!(
            act(rule(&ready, &[], &c, NOW + time::Duration::minutes(10)))
                .reason
                .contains("since the PR was marked ready at 2026-12-09T11:55:00Z")
        );
        // The wait is the project's setting.
        let mut longer = ctx(TaskStatus::Claimed);
        longer.first_round_wait = time::Duration::minutes(60);
        assert_eq!(
            rule(&fresh(datetime!(2026-12-09 11:40 UTC)), &[], &longer, NOW).reason(),
            "waiting for Codex's first round (40 min left)"
        );
    }

    #[test]
    fn first_round_skips_drafts_and_failing_ci() {
        let c = ctx(TaskStatus::Claimed);
        let mut s = fresh(datetime!(2026-12-09 09:00 UTC));
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            SETUP,
            datetime!(2026-12-09 09:01 UTC),
        ));
        let mut draft = s.clone();
        draft.change.draft = true;
        assert_eq!(rule(&draft, &[], &c, NOW).reason(), "PR is a draft");
        let mut red = s.clone();
        red.checks.rollup = CheckRollup::Failing;
        assert_eq!(
            rule(&red, &[], &c, NOW).reason(),
            "CI is failing on head bbbbbbb; no round while it fails"
        );
        // A reply from before the PR was marked ready again is stale: the wait counts.
        let mut again = s.clone();
        again.change.ready_at = Some(datetime!(2026-12-09 11:55 UTC));
        assert_eq!(
            rule(&again, &[], &c, NOW).reason(),
            "waiting for Codex's first round (10 min left)"
        );
        // So is a request from before then, lapsed or not.
        let mut asked = again.clone();
        asked.conversation.comments.push(comment(
            "c2",
            person("octo", false),
            "@codex review",
            datetime!(2026-12-09 09:30 UTC),
        ));
        assert_eq!(
            rule(&asked, &[], &c, NOW).reason(),
            "waiting for Codex's first round (10 min left)"
        );
        // Pending CI is not failing.
        let mut pending = s;
        pending.checks.rollup = CheckRollup::Pending;
        assert!(matches!(rule(&pending, &[], &c, NOW), Decision::Act(_)));
    }

    #[test]
    fn first_round_is_not_mistaken_for_an_error() {
        let c = ctx(TaskStatus::Claimed);
        // A receipt is round 1.
        let mut s = fresh(datetime!(2026-12-09 11:55 UTC));
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            "Codex Review: Didn't find any major issues.\n\nReviewed commit: `bbbbbbbb2`",
            datetime!(2026-12-09 11:58 UTC),
        ));
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "Codex reviewed head bbbbbbb"
        );
        // Another reply without an error phrase is no failed round: wait as usual.
        let mut s = fresh(datetime!(2026-12-09 11:55 UTC));
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            "Summary\n* Fixed the parser",
            datetime!(2026-12-09 11:58 UTC),
        ));
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "waiting for Codex's first round (10 min left)"
        );
        // A person quoting the setup message is not the reviewer.
        let mut s = fresh(datetime!(2026-12-09 11:55 UTC));
        s.conversation.comments.push(comment(
            "c1",
            person("octo", false),
            SETUP,
            datetime!(2026-12-09 11:58 UTC),
        ));
        assert_eq!(
            rule(&s, &[], &c, NOW).reason(),
            "waiting for Codex's first round (10 min left)"
        );
    }

    #[test]
    fn first_round_request_on_the_same_patch_stays_pending_across_a_rebase() {
        // Axle asked for round 1 on cccccccc3, whose comment is no longer in the snapshot;
        // HEAD is a pure rebase of it (the same patch). The request stands for its timeout.
        let c = ctx(TaskStatus::Claimed);
        let s = fresh(datetime!(2026-12-09 11:00 UTC));
        let marks = [
            seen("cccccccc3", "hash-1"),
            mark(json!({"requested_head": "cccccccc3", "at": "2026-12-09T11:50:00Z"})),
        ];
        assert_eq!(
            rule(&s, &marks, &c, NOW).reason(),
            "a review request at 2026-12-09T11:50:00Z is pending on head ccccccc with the same \
             patch; waiting for Codex's first round"
        );
        // Lapsed: round 1 is requested.
        assert!(matches!(
            act(rule(&s, &marks, &c, datetime!(2026-12-09 12:21 UTC))).kind,
            ActionKind::RequestReview { round: 1, .. }
        ));
        // Another patch: not this head's request.
        let mut other = s.clone();
        other.change.patch_hash = Some("hash-2".into());
        assert!(matches!(
            act(rule(&other, &marks, &c, NOW)).kind,
            ActionKind::RequestReview { round: 1, .. }
        ));
    }

    #[test]
    fn first_round_request_after_a_reply_is_pending_then_lapses() {
        let c = ctx(TaskStatus::Claimed);
        let mut s = fresh(datetime!(2026-12-09 11:00 UTC));
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            SETUP,
            datetime!(2026-12-09 11:00:08 UTC),
        ));
        // Axle asked after the reply: pending, not asked again.
        let asked = mark(json!({"requested_head": HEAD, "at": "2026-12-09T11:50:00Z"}));
        assert_eq!(
            rule(&s, std::slice::from_ref(&asked), &c, NOW).reason(),
            "a review request at 2026-12-09T11:50:00Z is pending; waiting for Codex's first round"
        );
        // Unanswered past the timeout, Axle's bot request: tell the owner, once per head.
        let a = act(rule(
            &s,
            std::slice::from_ref(&asked),
            &c,
            datetime!(2026-12-09 12:21 UTC),
        ));
        assert_eq!(
            a.kind,
            ActionKind::NoteReviewWanted {
                round: 1,
                counted: true,
                ignored_at: Some(datetime!(2026-12-09 11:50 UTC))
            }
        );
        // The reviewer answered that request with an error again: ask again only after the
        // timeout, so a failing reviewer is not asked in a loop.
        s.conversation.comments.push(comment(
            "c2",
            codex(),
            "You have reached your Codex usage limits for code reviews.",
            datetime!(2026-12-09 11:51 UTC),
        ));
        assert_eq!(
            rule(&s, std::slice::from_ref(&asked), &c, NOW).reason(),
            "Codex replied without reviewing at 2026-12-09T11:51:00Z: You have reached your \
             Codex usage limits for code reviews.; asking again in 21 min"
        );
        let a = act(rule(&s, &[asked], &c, datetime!(2026-12-09 12:21 UTC)));
        assert!(matches!(a.kind, ActionKind::RequestReview { round: 1, .. }));
        assert!(
            a.reason
                .starts_with("Codex replied without reviewing: You have reached")
        );
    }

    #[test]
    fn review_round_requests_a_changed_head_after_a_clean_round_even_when_stacked() {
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
        s.change.target_branch = "feat/parent".into();
        s.change.patch_hash = Some("new-patch".into());
        let prior_patch = seen("aaaaaaaa1", "old-patch");
        let action = act(rule(&s, &[prior_patch], &c, NOW));
        // After a clean round it is a re-check: requested, not counted.
        assert_eq!(
            action.kind,
            ActionKind::RequestReview {
                service: "codex",
                round: 1,
                counted: false,
            }
        );
        assert!(
            action
                .reason
                .contains("re-check (not counted; 1 of 3 rounds used)"),
            "{}",
            action.reason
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
    fn axles_request_for_an_earlier_head_does_not_hold_the_new_heads_round() {
        use crate::service::delivery::review_rounds::request_body;
        let asked = datetime!(2026-12-09 11:50 UTC);
        let asked_for = |head: &str| {
            comment(
                "c1",
                person("axle-app[bot]", true),
                &request_body("@codex review", "mario", 2, 5, head, None),
                asked,
            )
        };
        let c = ctx(TaskStatus::Claimed);
        let pending = "a review request at 2026-12-09T11:50:00Z is pending; waiting for Codex";
        // Axle asked for the old head aaaaaaaa1, then a push moved it to HEAD: the request is
        // not this head's, so Axle asks for HEAD now, not after the timeout.
        let mut old = due();
        old.conversation.comments.push(asked_for("aaaaaaaa1"));
        let a = act(rule(&old, &[], &c, NOW));
        assert_eq!(
            a.kind,
            ActionKind::RequestReview {
                service: "codex",
                round: 2,
                counted: true,
            }
        );
        assert!(!a.reason.contains("went unanswered"), "{}", a.reason);
        // A pure rebase: Axle asked for cccccccc3 (never reviewed), which had this patch
        // when it asked. Still pending.
        let mut rebased = due();
        rebased.conversation.comments.push(asked_for("cccccccc3"));
        rebased.change.patch_hash = Some("h".into());
        let patch = EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: "cccccccc3".into(),
            rule: format!("{PATCH_MARK}#0"),
            detail: json!({
                PATCH_HEAD: "cccccccc3",
                PATCH_TARGET: "main",
                PATCH_HASH: "h",
                PATCH_SEQ: 0,
            }),
            created_at: datetime!(2026-12-09 11:00 UTC),
        };
        assert_eq!(rule(&rebased, &[patch], &c, NOW).reason(), pending);
        // A request naming HEAD is pending, as is a manual one that names no head.
        let mut here = due();
        here.conversation.comments.push(asked_for(HEAD));
        assert_eq!(rule(&here, &[], &c, NOW).reason(), pending);
        let mut manual = due();
        manual.conversation.comments.push(comment(
            "c1",
            person("octo", false),
            "@codex review",
            asked,
        ));
        assert_eq!(rule(&manual, &[], &c, NOW).reason(), pending);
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
        assert_eq!(
            a.kind,
            ActionKind::NoteReviewCap {
                rounds: 1,
                max: 1,
                reviews: None
            }
        );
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
            ActionKind::NoteReviewCap {
                rounds: 2,
                max: 2,
                reviews: None
            }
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
                counted: true,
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
        // A later round reviewed another head: the old patch is not carried back.
        let mut later = due();
        later.reviews.items.push(review(
            codex(),
            "cccccccc3",
            Some(1),
            datetime!(2026-12-09 10:30 UTC),
        ));
        let carry = mark(json!({"reviewed_head": "aaaaaaaa1", "patch_hash": "hash-1"}));
        assert!(matches!(rule(&later, &[carry], &c, NOW), Decision::Act(_)));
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

    /// The engine's own record of `head`'s patch hash (`PATCH_MARK`).
    fn seen(head: &str, hash: &str) -> EngineMark {
        EngineMark {
            head_sha: head.into(),
            rule: format!("{PATCH_MARK}#0"),
            created_at: datetime!(2026-12-09 9:00 UTC),
            ..mark(
                json!({ PATCH_HEAD: head, PATCH_TARGET: "main", PATCH_HASH: hash, PATCH_SEQ: 0 }),
            )
        }
    }

    #[test]
    fn pending_request_carries_after_a_stale_review_carry_is_filtered() {
        let c = ctx(TaskStatus::Claimed);
        let mut stale = mark(json!({
            REVIEWED_HEAD: HEAD,
            CARRIED_TARGET: "main",
            CARRIED_HASH: "old-hash",
        }));
        stale.rule = format!("{CARRY_MARK}#0");
        let marks = [
            stale,
            seen("cccccccc3", "hash-1"),
            mark(json!({"requested_head": "cccccccc3", "at": "2026-12-09T11:55:00Z"})),
        ];
        assert!(
            rule(&due(), &marks, &c, NOW)
                .reason()
                .contains("pending on head ccccccc with the same patch")
        );
        assert!(matches!(
            rule(&due(), &marks, &c, NOW + time::Duration::minutes(30)),
            Decision::Act(_)
        ));
    }

    #[test]
    fn review_round_carries_a_pure_rebase_of_the_last_reviewed_head() {
        // Codex's last round was on aaaa1 (findings, settled); bbbb2 is a rebase or restack
        // of it: the same patch hash. No round is asked for, so none is spent.
        let c = ctx(TaskStatus::Claimed);
        let marks = [seen("aaaaaaaa1", "hash-1")];
        assert_eq!(
            rule(&due(), &marks, &c, NOW).reason(),
            "head bbbbbbb has the same patch as Codex's last reviewed head aaaaaaa: the review \
             carries forward"
        );
        assert_eq!(
            carry_from(&due(), &c.reviewer.rounds(&due()), &marks),
            Some(Carry {
                from: "aaaaaaaa1".into(),
                hash: "hash-1".into()
            })
        );
        // At the cap too: a carried head is no round, so no cap note.
        let mut capped = ctx(TaskStatus::Claimed);
        capped.review_max_rounds = 1;
        assert!(matches!(
            rule(&due(), &marks, &capped, NOW),
            Decision::Skip { .. }
        ));
    }

    #[test]
    fn review_round_spends_a_round_on_a_real_change() {
        let c = ctx(TaskStatus::Claimed);
        // The patch changed since the reviewed head.
        let changed = [seen("aaaaaaaa1", "hash-0")];
        assert!(matches!(
            act(rule(&due(), &changed, &c, NOW)).kind,
            ActionKind::RequestReview { round: 2, .. }
        ));
        // The head's patch is unknown (too many files, or its read failed): as today.
        let mut unknown = due();
        unknown.change.patch_hash = None;
        let marks = [seen("aaaaaaaa1", "hash-1")];
        assert!(matches!(
            act(rule(&unknown, &marks, &c, NOW)).kind,
            ActionKind::RequestReview { round: 2, .. }
        ));
        assert_eq!(
            carry_from(&unknown, &c.reviewer.rounds(&unknown), &marks),
            None
        );
        // No patch recorded for the reviewed head: as today.
        assert!(matches!(
            act(rule(&due(), &[seen("ccccccc3", "hash-1")], &c, NOW)).kind,
            ActionKind::RequestReview { round: 2, .. }
        ));
    }

    #[test]
    fn review_round_carries_only_from_the_newest_round() {
        // aaaa1 (hash-1) was reviewed, then cccc3 (another patch) was reviewed with findings;
        // bbbb2 goes back to aaaa1's patch. cccc3's round is the newest, and bbbb2 is not its
        // patch: a round is due.
        let c = ctx(TaskStatus::Claimed);
        let mut s = due();
        s.reviews.items.push(review(
            codex(),
            "ccccccc3",
            Some(1),
            datetime!(2026-12-09 11:00 UTC),
        ));
        let mut finding = s.threads.items[0].clone();
        finding.first.as_mut().unwrap().created_at = datetime!(2026-12-09 11:00 UTC);
        s.threads.items.push(finding);
        let marks = [seen("aaaaaaaa1", "hash-1"), seen("ccccccc3", "hash-3")];
        // The re-check ceiling: 6 reviews (3 counted, 3 re-checks) stop requests.
        let mut many = s.clone();
        for (i, sha) in ["dddddddd4", "eeeeeeee5", "ffffffff6", "99999999a"]
            .iter()
            .enumerate()
        {
            many.reviews.items.push(review(
                codex(),
                sha,
                Some(0),
                datetime!(2026-12-09 11:10 UTC) + time::Duration::minutes(i as i64),
            ));
        }
        let cap = act(rule(&many, &[], &c, NOW));
        assert_eq!(
            cap.kind,
            ActionKind::NoteReviewCap {
                rounds: 3,
                max: 3,
                reviews: Some(6),
            }
        );
        assert!(cap.reason.contains("re-check ceiling reached (6 reviews"));
        assert!(matches!(
            act(rule(&s, &marks, &c, NOW)).kind,
            ActionKind::RequestReview { round: 3, .. }
        ));
        assert_eq!(carry_from(&s, &c.reviewer.rounds(&s), &marks), None);
    }

    #[test]
    fn review_round_names_where_a_carried_review_came_from() {
        let c = ctx(TaskStatus::Claimed);
        let carried = mark(json!({
            "reviewed_head": "bbbbbbbb2",
            "carried_from": "aaaaaaaa1",
            "carried_at": "2026-12-09T11:00:00Z",
        }));
        assert_eq!(
            rule(&due(), &[carried], &c, NOW).reason(),
            "a review was carried forward to head bbbbbbb from reviewed head aaaaaaa (the \
             same patch)"
        );
        // The carry mark records no patch hash, so a later head is judged against the
        // reviewer's newest round, not against the carried head.
        let mut later = due();
        later.change.head_sha = "dddddddd4".into();
        let carried = mark(json!({
            "reviewed_head": "bbbbbbbb2",
            "carried_from": "aaaaaaaa1",
        }));
        assert!(matches!(
            act(rule(&later, &[carried], &c, NOW)).kind,
            ActionKind::RequestReview { round: 2, .. }
        ));
    }

    #[test]
    fn carry_needs_a_round_and_an_unreviewed_head() {
        let c = ctx(TaskStatus::Claimed);
        let marks = [seen(HEAD, "hash-1")];
        // No round yet.
        let s = snapshot(HEAD);
        assert_eq!(carry_from(&s, &c.reviewer.rounds(&s), &marks), None);
        // The head itself was reviewed.
        let mut s = due();
        s.reviews.items.push(review(
            codex(),
            HEAD,
            Some(1),
            datetime!(2026-12-09 11:00 UTC),
        ));
        assert_eq!(carry_from(&s, &c.reviewer.rounds(&s), &marks), None);
    }

    /// A recorded patch context of `head`: `hash` against `target`, the `seq`th, at `at`.
    fn context(
        head: &str,
        target: &str,
        hash: Option<&str>,
        seq: i64,
        at: OffsetDateTime,
    ) -> EngineMark {
        EngineMark {
            head_sha: head.into(),
            rule: format!("{PATCH_MARK}#{seq}"),
            created_at: at,
            ..mark(json!({
                PATCH_HEAD: head,
                PATCH_TARGET: target,
                PATCH_HASH: hash,
                PATCH_SEQ: seq,
            }))
        }
    }

    #[test]
    fn a_patch_context_is_recorded_per_target_and_hash() {
        let s = due();
        let (rule, detail) = patch_mark_due(&s, &[]).unwrap();
        assert_eq!(rule, "review_round.patch#0");
        assert_eq!(
            detail,
            json!({"patch_head": HEAD, "patch_target": "main", "patch_hash": "hash-1", "patch_seq": 0})
        );
        let first = context(HEAD, "main", Some("hash-1"), 0, NOW);
        assert_eq!(patch_mark_due(&s, std::slice::from_ref(&first)), None);
        // Retargeted without a push: a new context.
        let mut retargeted = due();
        retargeted.change.target_branch = "feat/parent".into();
        retargeted.change.patch_hash = Some("hash-p".into());
        let (rule, _) = patch_mark_due(&retargeted, std::slice::from_ref(&first)).unwrap();
        assert_eq!(rule, "review_round.patch#1");
        // A changed context whose hash is unknown is recorded too; a first sighting without
        // a hash is not.
        let mut unknown = retargeted.clone();
        unknown.change.patch_hash = None;
        let (_, detail) = patch_mark_due(&unknown, std::slice::from_ref(&first)).unwrap();
        assert_eq!(detail["patch_hash"], serde_json::Value::Null);
        assert_eq!(patch_mark_due(&unknown, &[]), None);
    }

    #[test]
    fn a_retarget_before_the_round_carries_only_the_reviewed_patch() {
        // aaaa1 was seen against its parent branch (hash-p), retargeted to main without a
        // push (hash-1), then reviewed at 10:00: the round reviewed hash-1.
        let c = ctx(TaskStatus::Claimed);
        let marks = [
            context(
                "aaaaaaaa1",
                "feat/parent",
                Some("hash-p"),
                0,
                datetime!(2026-12-09 9:00 UTC),
            ),
            context(
                "aaaaaaaa1",
                "main",
                Some("hash-1"),
                1,
                datetime!(2026-12-09 9:30 UTC),
            ),
        ];
        assert!(
            rule(&due(), &marks, &c, NOW)
                .reason()
                .contains("carries forward")
        );
        let mut old_patch = due();
        old_patch.change.patch_hash = Some("hash-p".into());
        assert!(matches!(
            act(rule(&old_patch, &marks, &c, NOW)).kind,
            ActionKind::RequestReview { round: 2, .. }
        ));
    }

    #[test]
    fn a_retarget_after_the_round_keeps_the_reviewed_patch() {
        // Reviewed at 10:00 against the parent (hash-p); retargeted to main an hour later
        // (hash-1). A restack onto main with the same patch as reviewed (hash-p) carries; a
        // head with the retargeted, never-reviewed patch does not.
        let c = ctx(TaskStatus::Claimed);
        let marks = [
            context(
                "aaaaaaaa1",
                "feat/parent",
                Some("hash-p"),
                0,
                datetime!(2026-12-09 9:00 UTC),
            ),
            context(
                "aaaaaaaa1",
                "main",
                Some("hash-1"),
                1,
                datetime!(2026-12-09 11:00 UTC),
            ),
        ];
        assert!(matches!(
            act(rule(&due(), &marks, &c, NOW)).kind,
            ActionKind::RequestReview { .. }
        ));
        let mut restacked = due();
        restacked.change.patch_hash = Some("hash-p".into());
        assert!(
            rule(&restacked, &marks, &c, NOW)
                .reason()
                .contains("carries forward")
        );
    }

    #[test]
    fn a_context_change_near_the_round_is_ambiguous() {
        let c = ctx(TaskStatus::Claimed);
        let mut restacked = due();
        restacked.change.patch_hash = Some("hash-p".into());
        // The engine saw the retarget 5 minutes after the round: either patch may be the
        // reviewed one, so neither carries.
        let near = [
            context(
                "aaaaaaaa1",
                "feat/parent",
                Some("hash-p"),
                0,
                datetime!(2026-12-09 9:00 UTC),
            ),
            context(
                "aaaaaaaa1",
                "main",
                Some("hash-1"),
                1,
                datetime!(2026-12-09 10:05 UTC),
            ),
        ];
        for s in [&due(), &restacked] {
            assert!(matches!(
                act(rule(s, &near, &c, NOW)).kind,
                ActionKind::RequestReview { .. }
            ));
        }
        // A newer context with an unknown hash is ambiguous too.
        let unknown = [
            context(
                "aaaaaaaa1",
                "main",
                Some("hash-1"),
                0,
                datetime!(2026-12-09 9:00 UTC),
            ),
            context(
                "aaaaaaaa1",
                "feat/x",
                None,
                1,
                datetime!(2026-12-09 9:30 UTC),
            ),
        ];
        assert!(matches!(
            act(rule(&due(), &unknown, &c, NOW)).kind,
            ActionKind::RequestReview { .. }
        ));
        // First seen long after the round: unknown what was reviewed, even with one context.
        let late = [
            context(
                "aaaaaaaa1",
                "main",
                Some("hash-1"),
                0,
                datetime!(2026-12-09 11:00 UTC),
            ),
            context(
                "aaaaaaaa1",
                "feat/x",
                Some("hash-x"),
                1,
                datetime!(2026-12-09 11:30 UTC),
            ),
        ];
        assert!(matches!(
            act(rule(&due(), &late, &c, NOW)).kind,
            ActionKind::RequestReview { .. }
        ));
        let single = [context(
            "aaaaaaaa1",
            "main",
            Some("hash-1"),
            0,
            datetime!(2026-12-09 11:00 UTC),
        )];
        assert!(matches!(
            act(rule(&due(), &single, &c, NOW)).kind,
            ActionKind::RequestReview { .. }
        ));
        // Contexts with the same hash agree, whatever their times after the first.
        let same_hash = [
            context(
                "aaaaaaaa1",
                "main",
                Some("hash-1"),
                0,
                datetime!(2026-12-09 9:00 UTC),
            ),
            context(
                "aaaaaaaa1",
                "feat/x",
                Some("hash-1"),
                1,
                datetime!(2026-12-09 10:05 UTC),
            ),
        ];
        assert!(
            rule(&due(), &same_hash, &c, NOW)
                .reason()
                .contains("carries forward")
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
                counted: true,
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
                counted: true,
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
                counted: true,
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
                counted: true,
                ignored_at: Some(asked2)
            }
        );
    }
}
