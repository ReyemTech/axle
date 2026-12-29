//! The local reviewer (`review.source` `local` or `either`): when to queue a review job for
//! a PR head, and the receipts a worker posted for it as marks the review gates read.
//!
//! - **Queueing** runs before the PR is decided, as `record_review_carry` does
//!   ([`record`]). Under `local` a head is queued at once; under `either` once
//!   `review.first_round_wait` passed since Axle first saw the head waiting (or since the PR
//!   became ready, whichever is later) with no round of the configured reviewer on it. Only
//!   an open, non-draft PR whose CI is not failing and whose review threads are all read and
//!   settled is queued, once per head ([`WAIT_MARK`] records the job).
//! - **Receipts** are read from the store and added to the PR's marks as
//!   `local_review:<kind>` marks at their head ([`RECEIPT_RULE_PREFIX`]). Auto-complete and
//!   auto-merge take a clean one on the head as a review ([`clean_on`]); one at or after a
//!   review request answers it. A receipt does not carry across a rebase: each head gets its
//!   own job.

use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::log::LogSink;
use super::model::{CheckRollup, CrState, PrSnapshot};
use super::review::{ReviewService, reviewed};
use crate::store::{
    EngineMark, EngineMarkWrite, NewReviewJob, PrKey, ReviewReceipt, ReviewerKind, Store,
};

/// The per-head mark of the local reviewer: `{"seen_at"}` when Axle first saw the head
/// waiting for a review, then `{"job"}` once its job is queued.
pub const WAIT_MARK: &str = "local_review";
/// A receipt's mark is `local_review:<kind>` at its head: `{"clean", "at", "receipt",
/// "max_severity"}`.
pub const RECEIPT_RULE_PREFIX: &str = "local_review:";
const SEEN_AT: &str = "seen_at";
const JOB: &str = "job";

/// `review.source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Github,
    Local,
    Either,
}

impl Source {
    pub fn from_word(w: &str) -> Self {
        match w {
            "local" => Self::Local,
            "either" => Self::Either,
            _ => Self::Github,
        }
    }
}

/// The reviewer a job asks for under `review.local_reviewer`: `auto` asks for Codex.
pub fn reviewer_kind(local_reviewer: &str) -> ReviewerKind {
    local_reviewer.parse().unwrap_or(ReviewerKind::Codex)
}

fn at_of(m: &EngineMark, field: &str) -> Option<OffsetDateTime> {
    m.detail
        .get(field)
        .and_then(|v| v.as_str())
        .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
}

fn on_head(m: &EngineMark, head: &str) -> bool {
    !head.is_empty() && m.head_sha.eq_ignore_ascii_case(head)
}

/// `receipts` as marks of `key`, one per receipt, at its head.
pub fn receipt_marks(key: &PrKey, receipts: &[ReviewReceipt]) -> Vec<EngineMark> {
    receipts
        .iter()
        .map(|r| EngineMark {
            key: key.clone(),
            head_sha: r.head_sha.clone(),
            rule: format!("{RECEIPT_RULE_PREFIX}{}", r.reviewer),
            detail: json!({
                "clean": r.clean,
                "at": r.created_at.format(&Rfc3339).ok(),
                "receipt": r.id,
                "max_severity": r.max_severity,
            }),
            created_at: r.created_at,
        })
        .collect()
}

/// The stored receipts of `key`'s PR as marks, while `source` reads them (not `github`):
/// what the rule pass adds to the marks of the other PRs it reads (the task's stack,
/// auto-merge's candidates), as [`record`] does for the PR being decided.
pub async fn stored_receipt_marks(
    store: &dyn Store,
    key: &PrKey,
    source: Source,
) -> crate::store::StoreResult<Vec<EngineMark>> {
    if source == Source::Github {
        return Ok(Vec::new());
    }
    let receipts = store
        .list_review_receipts(&key.repo_path, key.number, None)
        .await?;
    Ok(receipt_marks(key, &receipts))
}

/// The receipt marks of `head`.
pub fn receipts_on<'a>(
    marks: &'a [EngineMark],
    head: &'a str,
) -> impl Iterator<Item = &'a EngineMark> {
    marks
        .iter()
        .filter(move |m| m.rule.starts_with(RECEIPT_RULE_PREFIX) && on_head(m, head))
}

/// The kind of a clean local receipt on `head` (the latest receipt of each kind decides it),
/// when there is one.
pub fn clean_on<'a>(marks: &'a [EngineMark], head: &'a str) -> Option<&'a str> {
    let mut latest: Vec<&EngineMark> = Vec::new();
    for m in receipts_on(marks, head) {
        match latest.iter_mut().find(|l| l.rule == m.rule) {
            Some(l) if l.created_at <= m.created_at => *l = m,
            Some(_) => {}
            None => latest.push(m),
        }
    }
    latest
        .into_iter()
        .find(|m| m.detail.get("clean") == Some(&json!(true)))
        .map(|m| &m.rule[RECEIPT_RULE_PREFIX.len()..])
}

/// Whether a local receipt on `head` was posted at or after `asked`.
pub fn answers(marks: &[EngineMark], head: &str, asked: OffsetDateTime) -> bool {
    receipts_on(marks, head).any(|m| at_of(m, "at").unwrap_or(m.created_at) >= asked)
}

/// Why `s`'s head is not queued for a local review now, or `Ok` when it is due. `marks`
/// are the PR's (receipts included); `wait` is `review.first_round_wait`.
pub fn due(
    source: Source,
    s: &PrSnapshot,
    marks: &[EngineMark],
    reviewer: &dyn ReviewService,
    wait: time::Duration,
    now: OffsetDateTime,
) -> Result<(), String> {
    let head = s.change.head_sha.as_str();
    if source == Source::Github {
        return Err("review.source is github".into());
    }
    if s.change.state != CrState::Open || head.is_empty() {
        return Err("the PR is not open".into());
    }
    if s.change.draft {
        return Err("the PR is a draft".into());
    }
    if s.checks.rollup == CheckRollup::Failing {
        return Err("CI is failing".into());
    }
    if !s.threads.complete {
        return Err("not every review thread was read".into());
    }
    let open = s
        .threads
        .items
        .iter()
        .filter(|t| !t.resolved && !t.outdated)
        .count();
    if open > 0 {
        return Err(format!("{open} review thread(s) still open"));
    }
    let name = reviewer.name();
    if reviewed(&reviewer.rounds(s), head) {
        return Err(format!("{name} reviewed the head"));
    }
    if receipts_on(marks, head).next().is_some() {
        return Err("a local review receipt is on the head".into());
    }
    let wait_mark = marks
        .iter()
        .find(|m| m.rule == WAIT_MARK && on_head(m, head));
    if let Some(job) = wait_mark.and_then(|m| m.detail.get(JOB)) {
        return Err(format!("review job {job} is queued for the head"));
    }
    if source == Source::Either {
        let seen = wait_mark.and_then(|m| at_of(m, SEEN_AT)).unwrap_or(now);
        let since = s.change.ready_since().map_or(seen, |r| r.max(seen));
        if now < since + wait {
            return Err(format!(
                "waiting for {name} until {} before a local review",
                (since + wait).format(&Rfc3339).unwrap_or_default()
            ));
        }
    }
    Ok(())
}

/// What [`record`] needs from the project's settings.
pub struct Settings<'a> {
    pub source: Source,
    pub local_reviewer: &'a str,
    pub wait: time::Duration,
}

/// Adds `snap`'s local receipts to `marks`, records when its head was first seen waiting,
/// and (with `live`) queues its review job once [`due`]. Store errors are logged and left
/// out, as `record_review_carry` does: the PR is decided without them.
#[allow(clippy::too_many_arguments)]
pub async fn record(
    store: &dyn Store,
    key: &PrKey,
    task_id: crate::domain::TaskId,
    snap: &PrSnapshot,
    settings: &Settings<'_>,
    reviewer: &dyn ReviewService,
    marks: &mut Vec<EngineMark>,
    live: bool,
    now: OffsetDateTime,
    log: &LogSink,
) {
    if settings.source == Source::Github {
        return;
    }
    let pr = format!("{}#{}", key.repo_path, key.number);
    match store
        .list_review_receipts(&key.repo_path, key.number, None)
        .await
    {
        Ok(receipts) => marks.extend(receipt_marks(key, &receipts)),
        Err(e) => log(format!("engine: local review {pr}: receipts: {e}")),
    }
    let head = snap.change.head_sha.as_str();
    if snap.change.state != CrState::Open || head.is_empty() {
        return;
    }
    let at = now.format(&Rfc3339).unwrap_or_default();
    if !marks
        .iter()
        .any(|m| m.rule == WAIT_MARK && on_head(m, head))
    {
        let detail = json!({ SEEN_AT: at });
        let write = EngineMarkWrite {
            key,
            head_sha: head,
            rule: WAIT_MARK,
            detail: &detail,
            now,
        };
        match store.put_engine_mark(&write).await {
            Ok(true) => marks.push(EngineMark {
                key: key.clone(),
                head_sha: head.to_string(),
                rule: WAIT_MARK.into(),
                detail,
                created_at: now,
            }),
            // A concurrent pass wrote it first: decide with the stored row.
            Ok(false) => match store.engine_marks(key).await {
                Ok(stored) => marks.extend(
                    stored
                        .into_iter()
                        .filter(|m| m.rule == WAIT_MARK && on_head(m, head)),
                ),
                Err(e) => log(format!("engine: local review {pr}: marks: {e}")),
            },
            Err(e) => {
                log(format!("engine: local review {pr}: wait mark: {e}"));
                return;
            }
        }
    }
    if !live || due(settings.source, snap, marks, reviewer, settings.wait, now).is_err() {
        return;
    }
    let job = NewReviewJob {
        id: uuid::Uuid::now_v7(),
        task_id,
        repo: &key.repo_path,
        number: key.number,
        head_sha: head,
        base_sha: &snap.change.base_sha,
        base_ref: &snap.change.target_branch,
        reviewer: reviewer_kind(settings.local_reviewer),
        exclude_agent: None,
        now,
    };
    let job = match store.enqueue_review_job(&job).await {
        Ok(job) => job,
        Err(e) => {
            log(format!("engine: local review {pr}: enqueue: {e}"));
            return;
        }
    };
    if let Err(e) = store
        .cancel_review_jobs_for_older_heads(&key.repo_path, key.number, head, now)
        .await
    {
        log(format!(
            "engine: local review {pr}: cancel older heads: {e}"
        ));
    }
    let detail = json!({ JOB: job.id });
    let write = EngineMarkWrite {
        key,
        head_sha: head,
        rule: WAIT_MARK,
        detail: &detail,
        now,
    };
    if let Err(e) = store.merge_engine_mark(&write).await {
        log(format!("engine: local review {pr}: job mark: {e}"));
    }
    if let Some(m) = marks
        .iter_mut()
        .find(|m| m.rule == WAIT_MARK && on_head(m, head))
        && let Some(o) = m.detail.as_object_mut()
    {
        o.insert(JOB.into(), json!(job.id));
    }
    log(format!(
        "engine: local review {pr}: queued {} review job {} for head {}",
        job.reviewer,
        job.id,
        super::decide::short(head)
    ));
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::decide::auto_complete::unclean;
    use crate::delivery::engine::decide::tests::{NOW, ctx};
    use crate::delivery::engine::review::tests::{comment, person, snapshot};
    use crate::domain::TaskStatus;
    use crate::domain::TokenId;
    use crate::store::{ReviewReceipt, ReviewerKind};

    const HEAD: &str = "bbbbbbbb2";

    fn receipt(head: &str, clean: bool, at: OffsetDateTime) -> ReviewReceipt {
        ReviewReceipt {
            id: uuid::Uuid::nil(),
            job_id: uuid::Uuid::nil(),
            task_id: crate::domain::TaskId::from(uuid::Uuid::nil()),
            repo: "acme/web".into(),
            number: 7,
            head_sha: head.into(),
            base_sha: "base".into(),
            reviewer: ReviewerKind::Codex,
            reviewer_version: "codex 1".into(),
            token_id: TokenId::from(uuid::Uuid::nil()),
            host: "mac".into(),
            findings: "[]".into(),
            max_severity: None,
            clean,
            created_at: at,
        }
    }

    fn wait_mark(s: &PrSnapshot, detail: serde_json::Value) -> EngineMark {
        EngineMark {
            key: s.key(),
            head_sha: HEAD.into(),
            rule: WAIT_MARK.into(),
            detail,
            created_at: NOW,
        }
    }

    #[test]
    fn local_queues_at_once_and_either_waits() {
        let c = ctx(TaskStatus::Claimed);
        let wait = time::Duration::minutes(15);
        let s = snapshot(HEAD);
        assert!(due(Source::Github, &s, &[], c.reviewer, wait, NOW).is_err());
        assert_eq!(due(Source::Local, &s, &[], c.reviewer, wait, NOW), Ok(()));
        // `either`: first seen now, so not yet; 15 minutes after it was seen, due.
        assert!(due(Source::Either, &s, &[], c.reviewer, wait, NOW).is_err());
        let seen = wait_mark(&s, json!({ SEEN_AT: "2026-12-09T11:40:00Z" }));
        assert_eq!(
            due(
                Source::Either,
                &s,
                std::slice::from_ref(&seen),
                c.reviewer,
                wait,
                NOW
            ),
            Ok(())
        );
        // A PR marked ready after the head was seen waits from then.
        let mut ready = snapshot(HEAD);
        ready.change.ready_at = Some(datetime!(2026-12-09 11:50 UTC));
        assert!(due(Source::Either, &ready, &[seen], c.reviewer, wait, NOW).is_err());
    }

    #[test]
    fn a_head_is_queued_once_and_not_after_a_receipt_or_a_round() {
        let c = ctx(TaskStatus::Claimed);
        let wait = time::Duration::minutes(15);
        let s = snapshot(HEAD);
        let queued = wait_mark(&s, json!({ SEEN_AT: "2026-12-09T11:00:00Z", JOB: "j" }));
        assert!(due(Source::Local, &s, &[queued], c.reviewer, wait, NOW).is_err());
        let receipts = receipt_marks(&s.key(), &[receipt(HEAD, false, NOW)]);
        assert!(due(Source::Local, &s, &receipts, c.reviewer, wait, NOW).is_err());
        let mut draft = snapshot(HEAD);
        draft.change.draft = true;
        assert!(due(Source::Local, &draft, &[], c.reviewer, wait, NOW).is_err());
    }

    #[test]
    fn the_latest_receipt_of_a_kind_decides_and_only_on_its_head() {
        let key = snapshot(HEAD).key();
        let earlier = datetime!(2026-12-09 10:00 UTC);
        let marks = receipt_marks(
            &key,
            &[receipt(HEAD, true, earlier), receipt(HEAD, false, NOW)],
        );
        assert_eq!(clean_on(&marks, HEAD), None);
        let marks = receipt_marks(
            &key,
            &[receipt(HEAD, false, earlier), receipt(HEAD, true, NOW)],
        );
        assert_eq!(clean_on(&marks, HEAD), Some("codex"));
        assert_eq!(clean_on(&marks, "cccccccc3"), None);
    }

    #[test]
    fn a_clean_receipt_reviews_the_head_and_answers_a_request_for_auto_complete() {
        let c = ctx(TaskStatus::Claimed);
        let mut s = snapshot(HEAD);
        s.conversation.comments.push(comment(
            "r1",
            person("octo", false),
            "@codex review",
            datetime!(2026-12-09 11:00 UTC),
        ));
        assert!(unclean(&s, &[], &c).is_some());
        let marks = receipt_marks(&s.key(), &[receipt(HEAD, true, NOW)]);
        assert_eq!(unclean(&s, &marks, &c), None);
        // A receipt from before the request does not answer it.
        let old = receipt_marks(
            &s.key(),
            &[receipt(HEAD, true, datetime!(2026-12-09 10:00 UTC))],
        );
        assert!(unclean(&s, &old, &c).is_some());
    }

    #[test]
    fn auto_merge_takes_a_clean_receipt_as_the_review() {
        let c = ctx(TaskStatus::Delivering);
        let s = snapshot(HEAD);
        let none = crate::delivery::engine::decide::auto_merge::evidence(&s, &[], &c);
        assert!(none.contains("no clean"), "{none}");
        let marks = receipt_marks(&s.key(), &[receipt(HEAD, true, NOW)]);
        let got = crate::delivery::engine::decide::auto_merge::evidence(&s, &marks, &c);
        assert!(got.contains("clean local codex review"), "{got}");
    }
}
