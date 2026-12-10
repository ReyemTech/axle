//! The shadow comparator: per (PR, head, rule), did the engine decide to act, and did the
//! old poller act? The old poller is not instrumented, so it is judged by what it did: the
//! notes it posted into the task's thread and the review marks it wrote on `task_prs`.
//! Both sides always carry a reason, and a one-sided result is written only once
//! `SHADOW_WINDOW` has passed, so the slower side can catch up first.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::decide::RuleId;
use crate::domain::{ReviewMarks, sha_listed};
use crate::store::{DecisionKind, EngineAction, ShadowVerdict};

/// How long one side may lag the other before a difference is recorded.
pub const SHADOW_WINDOW: time::Duration = time::Duration::minutes(15);

/// The engine's side for one (PR, head, rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSide {
    /// The engine decided to act on this head at some point.
    pub acted: bool,
    /// The action kind it decided (when it acted).
    pub kind: Option<String>,
    pub reason: String,
    pub decision: DecisionKind,
    pub action_id: Option<Uuid>,
    /// When the engine first decided anything for this head and rule.
    pub first_seen: OffsetDateTime,
    /// When the engine first decided to act (the first action row), if it ever did. The
    /// engine-only window runs from here, not from `first_seen`: an earlier skip does not
    /// shorten the time the old poller gets to catch up with the action.
    pub acted_at: Option<OffsetDateTime>,
}

/// The engine's side from its rows for one (PR, head, rule): the first action row if it
/// ever acted (a later "request pending" skip does not hide the request it decided), else
/// the newest row. `None` without rows.
pub fn engine_side(rows: &[EngineAction]) -> Option<EngineSide> {
    let first_seen = rows.iter().map(|r| r.first_seen_at).min()?;
    let acted = rows
        .iter()
        .filter(|r| r.decision == DecisionKind::Action)
        .min_by_key(|r| (r.first_seen_at, r.id));
    let row = acted.or_else(|| rows.iter().max_by_key(|r| (r.last_seen_at, r.id)))?;
    Some(EngineSide {
        acted: acted.is_some(),
        kind: acted.and_then(|r| r.action_kind.clone()),
        reason: row.reason.clone(),
        decision: row.decision,
        action_id: Some(row.id),
        first_seen,
        acted_at: acted.map(|r| r.first_seen_at),
    })
}

/// A note in the task's thread, as the comparator reads it. The subject names the PR by
/// number only; the body carries the PR's URL, which names its repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteSeen {
    pub subject: String,
    pub body: String,
    pub at: OffsetDateTime,
}

/// The subject of the evidence entry the rule pass adds for the review-cap comment on the
/// PR (when it was posted): `cap_noted` is one flag per PR, so the comment's time is what
/// ties the cap to the head being compared. Not a real note's subject (it starts with NUL).
pub const CAP_COMMENT: &str = "\u{0}review cap comment";

/// What the old poller did for one (PR, head, rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldSide {
    pub acted: bool,
    /// The engine action kind that matches what it did.
    pub kind: Option<&'static str>,
    pub reason: String,
    /// When it acted, if known.
    pub at: Option<OffsetDateTime>,
}

fn when(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_else(|_| t.to_string())
}

/// `subject` starts with `prefix` and the PR number ends there (`#7` is not `#71`).
fn names_pr(subject: &str, prefix: &str) -> bool {
    subject
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_ascii_digit()))
}

/// `body` links PR `number` of `repo` (`owner/name`): it holds `/{repo}/pull/{number}`
/// with `/` before the owner and no digit after the number, ignoring ASCII case as GitHub
/// does. Two PRs with the same number in different repositories of one task are told apart
/// by this, since the note subjects name the number only.
fn links_pr(body: &str, repo: &str, number: i64) -> bool {
    let needle = format!("/{}/pull/{number}", repo.to_ascii_lowercase());
    let hay = body.to_ascii_lowercase();
    hay.match_indices(&needle).any(|(i, m)| {
        hay[i + m.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_digit())
    })
}

/// `body` names commit `head` (the CI note's `Head:` line, full SHA, ignoring ASCII case).
fn names_head(body: &str, head: &str) -> bool {
    let want = format!("head: {}", head.to_ascii_lowercase());
    body.to_ascii_lowercase().lines().any(|l| l.trim() == want)
}

/// The old poller's side: `ci_note` and `findings_note` by its notes at or after `since`
/// whose subject names PR `number`, whose body links that PR in `repo` and names the head
/// it is for (a note for an earlier head written inside the window is not this head's);
/// `review_round`
/// by `requested_head` or `wanted_head` equal to `head`, or `cap_noted` (marks are per PR
/// row, so already per repository).
pub fn old_side(
    rule: RuleId,
    repo: &str,
    number: i64,
    marks: &ReviewMarks,
    notes: &[NoteSeen],
    head: &str,
    since: OffsetDateTime,
) -> OldSide {
    let note = |prefixes: &[String], kind: &'static str, none: String, by_head: bool| match notes
        .iter()
        .filter(|n| n.at >= since)
        .filter(|n| prefixes.iter().any(|p| names_pr(&n.subject, p)))
        .filter(|n| links_pr(&n.body, repo, number))
        .filter(|n| !by_head || names_head(&n.body, head))
        .min_by_key(|n| n.at)
    {
        Some(n) => OldSide {
            acted: true,
            kind: Some(kind),
            reason: format!("noted \"{}\" at {}", n.subject, when(n.at)),
            at: Some(n.at),
        },
        None => OldSide {
            acted: false,
            kind: None,
            reason: none,
            at: None,
        },
    };
    match rule {
        RuleId::CiNote => note(
            &[format!("CI failing on PR #{number}")],
            "note_ci_failing",
            format!(
                "no \"CI failing on PR #{number}\" note for head {} since {}",
                &head[..head.len().min(7)],
                when(since)
            ),
            true,
        ),
        RuleId::FindingsNote => note(
            &[
                format!("New review comments on PR #{number}"),
                format!("Changes requested on PR #{number}"),
            ],
            "note_findings",
            format!(
                "no review-feedback note on PR #{number} for head {} since {}",
                &head[..head.len().min(7)],
                when(since)
            ),
            true,
        ),
        RuleId::ReviewRound => {
            let on_head = |h: &Option<String>| {
                h.as_deref()
                    .is_some_and(|h| sha_listed(&[h.to_string()], head))
            };
            let short = &head[..head.len().min(7)];
            let (kind, reason) = if on_head(&marks.requested_head) {
                (
                    Some("request_review"),
                    format!("requested a round for head {short}"),
                )
            } else if on_head(&marks.wanted_head) {
                (
                    Some("note_review_wanted"),
                    format!("told the owner a round is needed on head {short}"),
                )
            } else if marks.cap_noted
                && let Some(at) = notes
                    .iter()
                    .filter(|n| n.subject == CAP_COMMENT && n.at >= since)
                    .map(|n| n.at)
                    .min()
            {
                (
                    Some("note_review_cap"),
                    format!("posted the review-cap note at {}", when(at)),
                )
            } else {
                (
                    None,
                    format!("no round requested, wanted or capped for head {short}"),
                )
            };
            OldSide {
                acted: kind.is_some(),
                kind,
                reason,
                at: None,
            }
        }
    }
}

/// The verdict, or `None` while a one-sided result is inside the window. Both acted with
/// different action kinds is a `Mismatch` right away: both sides acted, so there is nothing
/// to wait for, and the diff keeps both kinds and reasons.
pub fn verdict(e: &EngineSide, o: &OldSide, now: OffsetDateTime) -> Option<ShadowVerdict> {
    match (e.acted, o.acted) {
        (true, true) if e.kind.as_deref() == o.kind || o.kind.is_none() => {
            Some(ShadowVerdict::Match)
        }
        (true, true) => Some(ShadowVerdict::Mismatch),
        (false, false) => Some(ShadowVerdict::Match),
        (true, _) => (now >= e.acted_at.unwrap_or(e.first_seen) + SHADOW_WINDOW)
            .then_some(ShadowVerdict::EngineOnly),
        (false, true) => {
            (now >= o.at.unwrap_or(e.first_seen) + SHADOW_WINDOW).then_some(ShadowVerdict::OldOnly)
        }
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::store::{ActionMode, ActionOutcome, PrKey};

    const T0: OffsetDateTime = datetime!(2026-12-09 10:00 UTC);

    fn row(
        decision: DecisionKind,
        kind: Option<&str>,
        reason: &str,
        at: OffsetDateTime,
    ) -> EngineAction {
        EngineAction {
            id: Uuid::now_v7(),
            key: PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: "bbbbbbbb2".into(),
            rule: "review_round".into(),
            task_id: None,
            decision,
            action_kind: kind.map(str::to_string),
            idempotency_key: None,
            reason: reason.into(),
            mode: ActionMode::Shadow,
            outcome: ActionOutcome::Pending,
            error_class: None,
            credential: None,
            detail: serde_json::json!({}),
            first_seen_at: at,
            last_seen_at: at,
            seen_count: 1,
            finished_at: None,
        }
    }

    /// A note as the old poller writes it: the subject names the number, the body links
    /// the PR in `acme/web`.
    fn note(subject: &str, at: OffsetDateTime) -> NoteSeen {
        note_in("acme/web", subject, at)
    }

    fn note_in(repo: &str, subject: &str, at: OffsetDateTime) -> NoteSeen {
        let number = subject
            .rsplit('#')
            .next()
            .unwrap_or_default()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>();
        NoteSeen {
            subject: subject.into(),
            body: format!(
                "{subject}: build\n\nChecks: https://github.com/{repo}/pull/{number}/checks\n\n\
                 Head: bbbbbbbb2"
            ),
            at,
        }
    }

    #[test]
    fn both_acted_is_match() {
        let e = engine_side(&[row(
            DecisionKind::Action,
            Some("note_ci_failing"),
            "CI failing",
            T0,
        )])
        .unwrap();
        let o = old_side(
            RuleId::CiNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &[note(
                "CI failing on PR #7 (1 of 2)",
                T0 + time::Duration::minutes(1),
            )],
            "bbbbbbbb2",
            e.first_seen - SHADOW_WINDOW,
        );
        assert!(o.acted);
        assert_eq!(
            o.reason,
            "noted \"CI failing on PR #7 (1 of 2)\" at 2026-12-09T10:01:00Z"
        );
        assert_eq!(verdict(&e, &o, T0), Some(ShadowVerdict::Match));
    }

    #[test]
    fn both_skipped_with_reasons_is_match() {
        let e = engine_side(&[row(
            DecisionKind::Skip,
            None,
            "CI is passing on head bbbbbbb",
            T0,
        )])
        .unwrap();
        let o = old_side(
            RuleId::CiNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &[],
            "bbbbbbbb2",
            T0,
        );
        assert_eq!(
            o.reason,
            "no \"CI failing on PR #7\" note for head bbbbbbb since 2026-12-09T10:00:00Z"
        );
        assert_eq!(e.reason, "CI is passing on head bbbbbbb");
        assert_eq!(verdict(&e, &o, T0), Some(ShadowVerdict::Match));
    }

    #[test]
    fn engine_only_waits_for_window() {
        let e = engine_side(&[row(
            DecisionKind::Action,
            Some("note_findings"),
            "open feedback",
            T0,
        )])
        .unwrap();
        let o = old_side(
            RuleId::FindingsNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &[],
            "bbbbbbbb2",
            T0,
        );
        assert_eq!(verdict(&e, &o, T0 + time::Duration::minutes(5)), None);
        assert_eq!(
            verdict(&e, &o, T0 + SHADOW_WINDOW),
            Some(ShadowVerdict::EngineOnly)
        );
    }

    #[test]
    fn old_only_after_window() {
        let e =
            engine_side(&[row(DecisionKind::Skip, None, "no open review feedback", T0)]).unwrap();
        let at = T0 + time::Duration::minutes(2);
        let o = old_side(
            RuleId::FindingsNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &[note("Changes requested on PR #7", at)],
            "bbbbbbbb2",
            T0 - SHADOW_WINDOW,
        );
        assert_eq!(verdict(&e, &o, at + time::Duration::minutes(1)), None);
        assert_eq!(
            verdict(&e, &o, at + SHADOW_WINDOW),
            Some(ShadowVerdict::OldOnly)
        );
    }

    #[test]
    fn engine_acted_earlier_on_head_matches_old_request() {
        // The engine decided to request at T0; once the old poller posted, it saw the request
        // pending and skipped. The first action row stands for the engine.
        let rows = [
            row(
                DecisionKind::Action,
                Some("request_review"),
                "request round 2",
                T0,
            ),
            row(
                DecisionKind::Skip,
                None,
                "a review request is pending",
                T0 + time::Duration::minutes(10),
            ),
        ];
        let e = engine_side(&rows).unwrap();
        assert!(e.acted);
        assert_eq!(e.reason, "request round 2");
        let marks = ReviewMarks {
            requested_head: Some("bbbbbbbb2".into()),
            ..ReviewMarks::default()
        };
        let o = old_side(
            RuleId::ReviewRound,
            "acme/web",
            7,
            &marks,
            &[],
            "bbbbbbbb2",
            T0,
        );
        assert_eq!(o.reason, "requested a round for head bbbbbbb");
        assert_eq!(verdict(&e, &o, T0), Some(ShadowVerdict::Match));
        // Both acted with different kinds: a mismatch at once, keeping both kinds.
        let wanted = ReviewMarks {
            wanted_head: Some("bbbbbbbb2".into()),
            ..ReviewMarks::default()
        };
        let o = old_side(
            RuleId::ReviewRound,
            "acme/web",
            7,
            &wanted,
            &[],
            "bbbbbbbb2",
            T0,
        );
        assert_eq!(o.kind, Some("note_review_wanted"));
        assert_eq!(e.kind.as_deref(), Some("request_review"));
        assert_eq!(verdict(&e, &o, T0), Some(ShadowVerdict::Mismatch));
        assert_eq!(
            verdict(&e, &o, T0 + SHADOW_WINDOW),
            Some(ShadowVerdict::Mismatch)
        );
    }

    #[test]
    fn ci_subject_does_not_match_longer_number() {
        let o = old_side(
            RuleId::CiNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &[note("CI failing on PR #71", T0)],
            "bbbbbbbb2",
            T0,
        );
        assert!(!o.acted);
        // A note before `since` belongs to an earlier head.
        let o = old_side(
            RuleId::CiNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &[note("CI failing on PR #7", T0 - time::Duration::hours(1))],
            "bbbbbbbb2",
            T0,
        );
        assert!(!o.acted);
    }

    #[test]
    fn note_for_same_number_in_another_repo_is_not_ours() {
        // One task, two PRs numbered 7: acme/web#7 and acme/api#7. A CI note for web#7 does
        // not stand for api#7.
        let notes = [note_in("acme/web", "CI failing on PR #7 (1 of 2)", T0)];
        let web = old_side(
            RuleId::CiNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &notes,
            "bbbbbbbb2",
            T0,
        );
        assert!(web.acted);
        let api = old_side(
            RuleId::CiNote,
            "acme/api",
            7,
            &ReviewMarks::default(),
            &notes,
            "bbbbbbbb2",
            T0,
        );
        assert!(!api.acted);
        // Nor a findings note, nor a link to a longer number or a longer owner, and the repo
        // is compared ignoring case.
        let findings = [note_in("acme/web", "Changes requested on PR #7", T0)];
        assert!(
            !old_side(
                RuleId::FindingsNote,
                "acme/api",
                7,
                &ReviewMarks::default(),
                &findings,
                "bbbbbbbb2",
                T0,
            )
            .acted
        );
        assert!(!links_pr(
            "https://github.com/acme/api/pull/71",
            "acme/api",
            7
        ));
        assert!(!links_pr(
            "https://github.com/xacme/api/pull/7",
            "acme/api",
            7
        ));
        assert!(links_pr(
            "(https://github.com/Acme/API/pull/7)",
            "acme/api",
            7
        ));
        // The engine acted on api#7 and the old poller only noted web#7: engine-only.
        let e = engine_side(&[row(
            DecisionKind::Action,
            Some("note_ci_failing"),
            "CI failing",
            T0,
        )])
        .unwrap();
        assert_eq!(
            verdict(&e, &api, T0 + SHADOW_WINDOW),
            Some(ShadowVerdict::EngineOnly)
        );
    }

    #[test]
    fn engine_only_window_runs_from_first_action_not_first_skip() {
        // Skipped at T0, acted at T0+20m: no engine-only before T0+20m+window.
        let acted = T0 + time::Duration::minutes(20);
        let e = engine_side(&[
            row(DecisionKind::Skip, None, "CI is passing", T0),
            row(
                DecisionKind::Action,
                Some("note_ci_failing"),
                "CI failing",
                acted,
            ),
        ])
        .unwrap();
        assert_eq!(e.first_seen, T0);
        assert_eq!(e.acted_at, Some(acted));
        let o = old_side(
            RuleId::CiNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &[],
            "bbbbbbbb2",
            e.first_seen - SHADOW_WINDOW,
        );
        assert!(!o.acted);
        assert_eq!(verdict(&e, &o, acted), None);
        assert_eq!(
            verdict(&e, &o, acted + SHADOW_WINDOW - time::Duration::seconds(1)),
            None
        );
        assert_eq!(
            verdict(&e, &o, acted + SHADOW_WINDOW),
            Some(ShadowVerdict::EngineOnly)
        );
    }

    #[test]
    fn ci_note_for_an_earlier_head_is_not_this_heads() {
        // A CI note for head aaaa written just before head bbbb appeared (inside the window)
        // does not stand for bbbb.
        let mut n = note("CI failing on PR #7", T0);
        n.body = n.body.replace("Head: bbbbbbbb2", "Head: aaaaaaaa1");
        let o = old_side(
            RuleId::CiNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            std::slice::from_ref(&n),
            "bbbbbbbb2",
            T0 - SHADOW_WINDOW,
        );
        assert!(!o.acted, "{o:?}");
        let o = old_side(
            RuleId::CiNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            &[n],
            "aaaaaaaa1",
            T0 - SHADOW_WINDOW,
        );
        assert!(o.acted);
    }

    #[test]
    fn findings_note_for_an_earlier_head_is_not_this_heads() {
        let mut n = note("Changes requested on PR #7", T0);
        n.body = n.body.replace("Head: bbbbbbbb2", "Head: aaaaaaaa1");
        let o = old_side(
            RuleId::FindingsNote,
            "acme/web",
            7,
            &ReviewMarks::default(),
            std::slice::from_ref(&n),
            "bbbbbbbb2",
            T0 - SHADOW_WINDOW,
        );
        assert!(!o.acted, "{o:?}");
        assert_eq!(
            o.reason,
            "no review-feedback note on PR #7 for head bbbbbbb since 2026-12-09T09:45:00Z"
        );
    }

    #[test]
    fn cap_note_counts_only_for_the_head_it_was_posted_on() {
        // The cap was noted (one flag per PR) with a comment at T0, on an earlier head; for a
        // head first seen an hour later it is not this head's action.
        let marks = ReviewMarks {
            cap_noted: true,
            ..ReviewMarks::default()
        };
        let cap = NoteSeen {
            subject: CAP_COMMENT.into(),
            body: String::new(),
            at: T0,
        };
        let later = T0 + time::Duration::hours(1);
        let o = old_side(
            RuleId::ReviewRound,
            "acme/web",
            7,
            &marks,
            std::slice::from_ref(&cap),
            "bbbbbbbb2",
            later - SHADOW_WINDOW,
        );
        assert_eq!(o.kind, None, "{o:?}");
        let o = old_side(
            RuleId::ReviewRound,
            "acme/web",
            7,
            &marks,
            &[cap],
            "bbbbbbbb2",
            T0 - SHADOW_WINDOW,
        );
        assert_eq!(o.kind, Some("note_review_cap"));
    }
}
