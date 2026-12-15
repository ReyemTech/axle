//! The shadow comparator: per (PR, head, rule), did the engine decide to act, and did the
//! old poller act? The old poller is not instrumented, so it is judged by what it did: the
//! notes it posted into the task's thread and the review marks it wrote on `task_prs`.
//! Both sides always carry a reason, and a one-sided result is written only once
//! `SHADOW_WINDOW` has passed, so the slower side can catch up first.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::decide::RuleId;
use crate::domain::{
    DeliveryStage, ReviewMarks, TaskEvent, TaskEventKind, TaskStageRow, sha_listed,
};
use crate::store::{DecisionKind, EngineAction, ShadowVerdict};

/// How long one side may lag the other before a difference is recorded.
pub const SHADOW_WINDOW: time::Duration = time::Duration::minutes(15);
/// How long a task that left the old poller's in-flight set (done, or at its last stage)
/// is still decided and compared, so an old action the engine had no chance to see first is
/// not hidden.
pub const SETTLED_FOLLOW: time::Duration = time::Duration::minutes(30);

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
    /// It did not act, but its newest decision says the effect is already there
    /// (`Decision::Satisfied`, `detail.satisfied`).
    pub satisfied: bool,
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
        satisfied: acted.is_none() && row.detail.get("satisfied") == Some(&serde_json::json!(true)),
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

/// What the old poller left for one PR and head: its notes in the task's thread, the task's
/// events and stages, and its review marks on `task_prs`.
#[derive(Debug, Clone, Copy)]
pub struct OldEvidence<'a> {
    /// The PR's repository, `owner/name`: a task can hold PRs with the same number in
    /// different repositories.
    pub repo: &'a str,
    pub number: i64,
    pub head: &'a str,
    pub marks: &'a ReviewMarks,
    pub notes: &'a [NoteSeen],
    pub events: &'a [TaskEvent],
    pub stages: &'a [TaskStageRow],
    /// The PR's merge commit, when merged.
    pub merge_sha: Option<&'a str>,
    /// Notes before this belong to an earlier head.
    pub since: OffsetDateTime,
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
pub(crate) fn names_pr(subject: &str, prefix: &str) -> bool {
    subject
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_ascii_digit()))
}

/// `body` links PR `number` of `repo` (`owner/name`): it holds `/{repo}/pull/{number}`
/// with `/` before the owner and no digit after the number, ignoring ASCII case as GitHub
/// does. Two PRs with the same number in different repositories of one task are told apart
/// by this, since the note subjects name the number only.
pub(crate) fn links_pr(body: &str, repo: &str, number: i64) -> bool {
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
/// `body` has a `Head:` line (notes written since they name their head).
pub(crate) fn names_any_head(body: &str) -> bool {
    body.lines()
        .any(|l| l.trim().to_ascii_lowercase().starts_with("head: "))
}

pub(crate) fn names_head(body: &str, head: &str) -> bool {
    let want = format!("head: {}", head.to_ascii_lowercase());
    body.to_ascii_lowercase().lines().any(|l| l.trim() == want)
}

/// An event payload names `repo` (`owner/name`, ignoring ASCII case), or names no repo (an
/// event recorded before it carried one; its head SHA still ties it to one PR).
pub(crate) fn payload_repo_is(p: &serde_json::Value, repo: &str) -> bool {
    p["repo"]
        .as_str()
        .is_none_or(|r| r.eq_ignore_ascii_case(repo))
}

/// The reason the old side carries for a rule the old poller does not have.
pub const NO_LEGACY: &str = "no legacy rule";

/// The old poller's side, or `None` for a rule it does not have (an embedder's): `ci_note`
/// and `findings_note` by its notes at or after `since` whose subject names PR `number`
/// and whose body links that PR in `repo`; `review_round` by `requested_head` or
/// `wanted_head` equal to `head`, or `cap_noted` (marks are per PR row, so per repository).
pub fn old_side(rule: RuleId, ev: &OldEvidence) -> Option<OldSide> {
    let OldEvidence {
        repo,
        number,
        head,
        marks,
        notes,
        since,
        ..
    } = *ev;
    // A CI note also names the head it is for (one note per head): a note for an earlier
    // head written inside the window is not this head's.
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
    Some(match rule {
        RuleId::CI_NOTE => note(
            &[format!("CI failing on PR #{number}")],
            "note_ci_failing",
            format!(
                "no \"CI failing on PR #{number}\" note for head {} since {}",
                &head[..head.len().min(7)],
                when(since)
            ),
            true,
        ),
        RuleId::FINDINGS_NOTE => note(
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
        RuleId::REVIEW_ROUND => {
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
        RuleId::STACK_RETARGET => {
            let prefix = format!("Stacked PR #{number} retargeted after parent PR #");
            let patched = format!("Parent PR merged; PR #{number} now targets");
            match notes
                .iter()
                .filter(|n| n.subject.starts_with(&prefix))
                // The note links the retargeted PR: two PRs of a task can share a number.
                .filter(|n| links_pr(&n.body, repo, number))
                .min_by_key(|n| n.at)
            {
                Some(n) => OldSide {
                    acted: true,
                    kind: Some(if n.body.starts_with(&patched) {
                        "retarget_pr"
                    } else {
                        "note_retarget_command"
                    }),
                    reason: format!("noted \"{}\" at {}", n.subject, when(n.at)),
                    at: Some(n.at),
                },
                None => OldSide {
                    acted: false,
                    kind: None,
                    reason: format!("no retarget note for PR #{number}"),
                    at: None,
                },
            }
        }
        RuleId::CONFLICT_NOTE => {
            let short = &head[..head.len().min(7)];
            match ev.events.iter().find(|e| {
                e.kind == TaskEventKind::PrConflict
                    && e.payload.as_ref().is_some_and(|p| {
                        p["conflicting"] == true
                            && p["number"].as_i64() == Some(number)
                            && payload_repo_is(p, repo)
                            && p["head_sha"].as_str() == Some(head)
                    })
            }) {
                Some(e) => OldSide {
                    acted: true,
                    kind: Some("note_conflict"),
                    reason: format!("recorded a conflict on head {short} at {}", when(e.at)),
                    at: Some(e.at),
                },
                None => OldSide {
                    acted: false,
                    kind: None,
                    reason: format!("no conflict recorded for PR #{number} on head {short}"),
                    at: None,
                },
            }
        }
        RuleId::AUTO_COMPLETE => {
            let short = &head[..head.len().min(7)];
            match old_completion(ev) {
                Some((e, kind, what)) => OldSide {
                    acted: true,
                    kind: Some(kind),
                    reason: format!("{what} at {}", when(e.at)),
                    at: Some(e.at),
                },
                None => OldSide {
                    acted: false,
                    kind: None,
                    reason: format!("no auto-completion recorded for PR #{number} at {short}"),
                    at: None,
                },
            }
        }
        RuleId::STAGE_MERGED => stage_side(ev.stages, DeliveryStage::Merged, "advance_merged"),
        RuleId::RELEASE_STAGE => stage_side(ev.stages, DeliveryStage::Released, "advance_released"),
        RuleId::DEPLOY_STAGE => stage_side(ev.stages, DeliveryStage::Deployed, "advance_deployed"),
        _ => return None,
    })
}

/// The shadow-diff key of `auto_complete`'s reopen comparison. A task can be completed and
/// then reopened on one head, so the two lifecycle actions are compared separately: the
/// completion under `auto_complete`, the reopen under this key.
pub const AUTO_COMPLETE_REOPEN: &str = "auto_complete:reopen";

/// The old poller's earliest completion for this head (a clean stack at `head`, or the merge
/// with `merge_sha`): the event, the matching engine kind and what it did.
fn old_completion<'a>(ev: &OldEvidence<'a>) -> Option<(&'a TaskEvent, &'static str, String)> {
    let short = &ev.head[..ev.head.len().min(7)];
    ev.events
        .iter()
        .filter(|e| e.kind == TaskEventKind::Done)
        .filter_map(|e| {
            let p = e.payload.as_ref()?;
            if p["auto"] == "clean_pr" && p["head_sha"].as_str() == Some(ev.head) {
                Some((
                    e,
                    "complete_clean",
                    format!("auto-completed the clean stack at {short}"),
                ))
            } else if p["auto"] == "merged"
                && ev.merge_sha.is_some()
                && p["merge_commit_sha"].as_str() == ev.merge_sha
            {
                Some((
                    e,
                    "complete_merged",
                    "auto-completed on the merge".to_string(),
                ))
            } else {
                None
            }
        })
        .min_by_key(|(e, _, _)| e.at)
}

/// When the old poller completed the task for this head, if it did.
pub fn old_completed_at(ev: &OldEvidence) -> Option<OffsetDateTime> {
    old_completion(ev).map(|(e, _, _)| e.at)
}

/// The old poller's side of the reopen comparison: its earliest `reopened` event for this PR
/// and head after `after` (the completion it undoes; any time when `None`).
pub fn old_reopen_side(ev: &OldEvidence, after: Option<OffsetDateTime>) -> OldSide {
    let short = &ev.head[..ev.head.len().min(7)];
    let found = ev
        .events
        .iter()
        .filter(|e| e.kind == TaskEventKind::Reopened)
        .filter(|e| after.is_none_or(|t| e.at > t))
        .filter(|e| {
            e.payload.as_ref().is_some_and(|p| {
                p["number"].as_i64() == Some(ev.number)
                    && payload_repo_is(p, ev.repo)
                    && p["head_sha"].as_str() == Some(ev.head)
            })
        })
        .min_by_key(|e| e.at);
    match found {
        Some(e) => OldSide {
            acted: true,
            kind: Some("reopen_task"),
            reason: format!("reopened on findings at {short} at {}", when(e.at)),
            at: Some(e.at),
        },
        None => OldSide {
            acted: false,
            kind: None,
            reason: match after {
                Some(t) => format!(
                    "no reopen recorded for PR #{} at {short} after the completion at {}",
                    ev.number,
                    when(t)
                ),
                None => format!("no reopen recorded for PR #{} at {short}", ev.number),
            },
            at: None,
        },
    }
}

/// `auto_complete`'s rows for one (PR, head) split by lifecycle: the completion side (every
/// row but a reopen action) and the reopen actions.
pub fn split_lifecycle(rows: Vec<EngineAction>) -> (Vec<EngineAction>, Vec<EngineAction>) {
    rows.into_iter().partition(|r| {
        !(r.decision == DecisionKind::Action && r.action_kind.as_deref() == Some("reopen_task"))
    })
}

/// The engine's side of the reopen comparison: its first reopen action, else its newest
/// decision for the head, which did not reopen (a satisfied completion does not count as a
/// reopen). `None` without rows.
pub fn engine_reopen_side(
    completion: &[EngineAction],
    reopens: &[EngineAction],
) -> Option<EngineSide> {
    if !reopens.is_empty() {
        return engine_side(reopens);
    }
    let first_seen = completion.iter().map(|r| r.first_seen_at).min()?;
    let row = completion.iter().max_by_key(|r| (r.last_seen_at, r.id))?;
    Some(EngineSide {
        acted: false,
        kind: None,
        reason: format!("no reopen decided; last decision: {}", row.reason),
        decision: DecisionKind::Skip,
        action_id: Some(row.id),
        first_seen,
        acted_at: None,
        satisfied: false,
    })
}

/// The old side of a stage rule: the task's row for `stage`, observed or implied.
fn stage_side(stages: &[TaskStageRow], stage: DeliveryStage, kind: &'static str) -> OldSide {
    match stages.iter().find(|r| r.stage == stage) {
        Some(r) => OldSide {
            acted: true,
            kind: Some(kind),
            reason: format!(
                "recorded {}{} at {}",
                stage.as_str(),
                if r.implied {
                    " (implied by a later stage)"
                } else {
                    ""
                },
                when(r.reached_at)
            ),
            at: Some(r.reached_at),
        },
        None => OldSide {
            acted: false,
            kind: None,
            reason: format!("the task has no {} stage", stage.as_str()),
            at: None,
        },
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
        (false, true) if e.satisfied => Some(ShadowVerdict::Match),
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
            source: None,
        }
    }

    fn old(
        rule: RuleId,
        marks: &ReviewMarks,
        notes: &[NoteSeen],
        since: OffsetDateTime,
    ) -> Option<OldSide> {
        old_side(
            rule,
            &OldEvidence {
                repo: "acme/web",
                number: 7,
                head: "bbbbbbbb2",
                marks,
                notes,
                events: &[],
                stages: &[],
                merge_sha: None,
                since,
            },
        )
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
        let o = old(
            RuleId::CI_NOTE,
            &ReviewMarks::default(),
            &[note(
                "CI failing on PR #7 (1 of 2)",
                T0 + time::Duration::minutes(1),
            )] as &[NoteSeen],
            e.first_seen - SHADOW_WINDOW,
        )
        .unwrap();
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
        let o = old(
            RuleId::CI_NOTE,
            &ReviewMarks::default(),
            &[] as &[NoteSeen],
            T0,
        )
        .unwrap();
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
        let o = old(
            RuleId::FINDINGS_NOTE,
            &ReviewMarks::default(),
            &[] as &[NoteSeen],
            T0,
        )
        .unwrap();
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
        let o = old(
            RuleId::FINDINGS_NOTE,
            &ReviewMarks::default(),
            &[note("Changes requested on PR #7", at)] as &[NoteSeen],
            T0 - SHADOW_WINDOW,
        )
        .unwrap();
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
        let o = old(RuleId::REVIEW_ROUND, &marks, &[] as &[NoteSeen], T0).unwrap();
        assert_eq!(o.reason, "requested a round for head bbbbbbb");
        assert_eq!(verdict(&e, &o, T0), Some(ShadowVerdict::Match));
        // Both acted with different kinds: a mismatch at once, keeping both kinds.
        let wanted = ReviewMarks {
            wanted_head: Some("bbbbbbbb2".into()),
            ..ReviewMarks::default()
        };
        let o = old(RuleId::REVIEW_ROUND, &wanted, &[] as &[NoteSeen], T0).unwrap();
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
        let o = old(
            RuleId::CI_NOTE,
            &ReviewMarks::default(),
            &[note("CI failing on PR #71", T0)] as &[NoteSeen],
            T0,
        )
        .unwrap();
        assert!(!o.acted);
        // A note before `since` belongs to an earlier head.
        let o = old(
            RuleId::CI_NOTE,
            &ReviewMarks::default(),
            &[note("CI failing on PR #7", T0 - time::Duration::hours(1))] as &[NoteSeen],
            T0,
        )
        .unwrap();
        assert!(!o.acted);
    }

    fn event(kind: TaskEventKind, payload: serde_json::Value) -> TaskEvent {
        TaskEvent {
            id: Uuid::now_v7(),
            task_id: crate::domain::TaskId::new(),
            at: T0,
            actor: crate::domain::Actor::Human,
            kind,
            note: None,
            payload: Some(payload),
        }
    }

    fn evidence<'a>(
        notes: &'a [NoteSeen],
        events: &'a [TaskEvent],
        stages: &'a [TaskStageRow],
        marks: &'a ReviewMarks,
    ) -> OldEvidence<'a> {
        OldEvidence {
            repo: "acme/web",
            number: 7,
            head: "bbbbbbbb2",
            marks,
            notes,
            events,
            stages,
            merge_sha: Some("mmmmmmmm1"),
            since: T0,
        }
    }

    #[test]
    fn conflict_event_matches() {
        let marks = ReviewMarks::default();
        let events = [event(
            TaskEventKind::PrConflict,
            serde_json::json!({ "conflicting": true, "number": 7, "head_sha": "bbbbbbbb2" }),
        )];
        let o = old_side(RuleId::CONFLICT_NOTE, &evidence(&[], &events, &[], &marks)).unwrap();
        assert_eq!((o.acted, o.kind), (true, Some("note_conflict")));
        // Another head or a cleared episode is not this conflict.
        let events = [event(
            TaskEventKind::PrConflict,
            serde_json::json!({ "conflicting": false, "number": 7, "head_sha": "bbbbbbbb2" }),
        )];
        let o = old_side(RuleId::CONFLICT_NOTE, &evidence(&[], &events, &[], &marks)).unwrap();
        assert!(!o.acted);
    }

    #[test]
    fn retarget_note_matches_by_body() {
        let marks = ReviewMarks::default();
        let mut n = note("Stacked PR #7 retargeted after parent PR #5 merged", T0);
        n.body = "Parent PR merged; PR #7 now targets `main`. \n\nPR: https://github.com/acme/web/pull/7"
            .into();
        let notes = [n];
        let o = old_side(RuleId::STACK_RETARGET, &evidence(&notes, &[], &[], &marks)).unwrap();
        assert_eq!(o.kind, Some("retarget_pr"));
        let mut n = note("Stacked PR #7 retargeted after parent PR #5 merged", T0);
        n.body = "Parent PR merged. Retarget this child with `gh pr edit 7 --base main`.\n\nPR: \
                  https://github.com/acme/web/pull/7"
            .into();
        let notes = [n];
        let o = old_side(RuleId::STACK_RETARGET, &evidence(&notes, &[], &[], &marks)).unwrap();
        assert_eq!(o.kind, Some("note_retarget_command"));
    }

    #[test]
    fn auto_complete_events_match() {
        let marks = ReviewMarks::default();
        for (payload, kind, want) in [
            (
                serde_json::json!({ "auto": "clean_pr", "head_sha": "bbbbbbbb2" }),
                TaskEventKind::Done,
                Some("complete_clean"),
            ),
            (
                serde_json::json!({ "auto": "merged", "merge_commit_sha": "mmmmmmmm1" }),
                TaskEventKind::Done,
                Some("complete_merged"),
            ),
            // A reopen is compared on its own (`old_reopen_side`), never as a completion.
            (
                serde_json::json!({ "number": 7, "head_sha": "bbbbbbbb2", "threads": 1 }),
                TaskEventKind::Reopened,
                None,
            ),
            (
                serde_json::json!({ "auto": "clean_pr", "head_sha": "other" }),
                TaskEventKind::Done,
                None,
            ),
        ] {
            let events = [event(kind, payload)];
            let o = old_side(RuleId::AUTO_COMPLETE, &evidence(&[], &events, &[], &marks)).unwrap();
            assert_eq!(o.kind, want);
        }
    }

    /// Complete then reopen on one head: the completion compares with the completion, the
    /// reopen with the `reopened` event after it.
    #[test]
    fn reopen_compares_apart_from_the_completion() {
        let marks = ReviewMarks::default();
        let mut done = event(
            TaskEventKind::Done,
            serde_json::json!({ "auto": "clean_pr", "head_sha": "bbbbbbbb2" }),
        );
        done.at = T0;
        let mut reopened = event(
            TaskEventKind::Reopened,
            serde_json::json!({ "number": 7, "head_sha": "bbbbbbbb2", "threads": 1 }),
        );
        reopened.at = T0 + time::Duration::minutes(5);
        let mut complete = row(
            DecisionKind::Action,
            Some("complete_clean"),
            "every open PR is clean",
            T0,
        );
        complete.rule = "auto_complete".into();
        let mut satisfied = row(
            DecisionKind::Skip,
            None,
            "task is already delivering; the stack is clean",
            T0 + time::Duration::minutes(1),
        );
        satisfied.detail = serde_json::json!({ "satisfied": true });
        let mut reopen = row(
            DecisionKind::Action,
            Some("reopen_task"),
            "1 unresolved review thread(s)",
            T0 + time::Duration::minutes(5),
        );
        reopen.rule = "auto_complete".into();
        let later = T0 + time::Duration::minutes(30);

        // Only the old side reopens: the completion matches, the reopen is old-only.
        let events = [done.clone(), reopened.clone()];
        let ev = evidence(&[], &events, &[], &marks);
        let (completion, reopens) = split_lifecycle(vec![complete.clone(), satisfied.clone()]);
        let e = engine_side(&completion).unwrap();
        let o = old_side(RuleId::AUTO_COMPLETE, &ev).unwrap();
        assert_eq!(o.kind, Some("complete_clean"));
        assert_eq!(verdict(&e, &o, later), Some(ShadowVerdict::Match));
        let er = engine_reopen_side(&completion, &reopens).unwrap();
        let or = old_reopen_side(&ev, old_completed_at(&ev));
        assert_eq!(or.kind, Some("reopen_task"));
        assert!(!er.acted && !er.satisfied, "{er:?}");
        assert_eq!(verdict(&er, &or, later), Some(ShadowVerdict::OldOnly));

        // Both reopen: both comparisons match.
        let (completion, reopens) =
            split_lifecycle(vec![complete.clone(), satisfied, reopen.clone()]);
        assert_eq!(reopens.len(), 1);
        let e = engine_side(&completion).unwrap();
        assert_eq!(e.kind.as_deref(), Some("complete_clean"));
        assert_eq!(verdict(&e, &o, later), Some(ShadowVerdict::Match));
        let er = engine_reopen_side(&completion, &reopens).unwrap();
        assert_eq!(verdict(&er, &or, later), Some(ShadowVerdict::Match));

        // Only the engine reopens: engine-only. A reopen before the completion is not one.
        let mut early = reopened.clone();
        early.at = T0 - time::Duration::minutes(5);
        let events = [early, done];
        let ev = evidence(&[], &events, &[], &marks);
        let or = old_reopen_side(&ev, old_completed_at(&ev));
        assert!(!or.acted);
        assert_eq!(verdict(&er, &or, later), Some(ShadowVerdict::EngineOnly));
    }

    #[test]
    fn stage_rows_match_and_satisfied_skip_matches() {
        let marks = ReviewMarks::default();
        let stages = [TaskStageRow {
            task_id: crate::domain::TaskId::new(),
            stage: DeliveryStage::Merged,
            reached_at: T0,
            implied: false,
            signal_id: None,
            detail: None,
        }];
        let o = old_side(RuleId::STAGE_MERGED, &evidence(&[], &[], &stages, &marks)).unwrap();
        assert_eq!(o.kind, Some("advance_merged"));
        assert!(o.reason.starts_with("recorded merged at"));
        let o2 = old_side(RuleId::RELEASE_STAGE, &evidence(&[], &[], &stages, &marks)).unwrap();
        assert!(!o2.acted);
        // A satisfied skip matches the old action; a plain skip does not.
        let mut r = row(DecisionKind::Skip, None, "task is already at merged", T0);
        r.detail = serde_json::json!({ "satisfied": true });
        let e = engine_side(&[r]).unwrap();
        assert!(e.satisfied);
        assert_eq!(verdict(&e, &o, T0), Some(ShadowVerdict::Match));
        let e = engine_side(&[row(DecisionKind::Skip, None, "PR is open", T0)]).unwrap();
        assert_eq!(
            verdict(&e, &o, T0 + SHADOW_WINDOW),
            Some(ShadowVerdict::OldOnly)
        );
    }

    #[test]
    fn custom_rule_has_no_old_side() {
        let marks = ReviewMarks::default();
        assert!(old_side(RuleId("acme.ping"), &evidence(&[], &[], &[], &marks)).is_none());
    }

    #[test]
    fn note_for_same_number_in_another_repo_is_not_ours() {
        // One task, two PRs numbered 7: acme/web#7 and acme/api#7. A CI note for web#7 does
        // not stand for api#7.
        let marks = ReviewMarks::default();
        let notes = [note_in("acme/web", "CI failing on PR #7 (1 of 2)", T0)];
        let mut ev = evidence(&notes, &[], &[], &marks);
        assert!(old_side(RuleId::CI_NOTE, &ev).unwrap().acted);
        ev.repo = "acme/api";
        let api = old_side(RuleId::CI_NOTE, &ev).unwrap();
        assert!(!api.acted);
        // Nor a findings note, nor a link to a longer number or a longer owner, and the repo
        // is compared ignoring case.
        let findings = [note_in("acme/web", "Changes requested on PR #7", T0)];
        let mut ev = evidence(&findings, &[], &[], &marks);
        ev.repo = "acme/api";
        assert!(!old_side(RuleId::FINDINGS_NOTE, &ev).unwrap().acted);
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
        let o = old(
            RuleId::CI_NOTE,
            &ReviewMarks::default(),
            &[],
            e.first_seen - SHADOW_WINDOW,
        )
        .unwrap();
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
        let marks = ReviewMarks::default();
        let mut n = note("CI failing on PR #7", T0);
        n.body = n.body.replace("Head: bbbbbbbb2", "Head: aaaaaaaa1");
        let notes = [n];
        let mut ev = evidence(&notes, &[], &[], &marks);
        assert!(!old_side(RuleId::CI_NOTE, &ev).unwrap().acted);
        ev.head = "aaaaaaaa1";
        assert!(old_side(RuleId::CI_NOTE, &ev).unwrap().acted);
    }

    #[test]
    fn retarget_conflict_and_reopen_evidence_is_per_repository() {
        // acme/api#7's retarget note, conflict episode and reopen are not acme/web#7's.
        let marks = ReviewMarks::default();
        let mut n = note("Stacked PR #7 retargeted after parent PR #5 merged", T0);
        n.body = "Parent PR merged; PR #7 now targets `main`. \n\nPR: https://github.com/acme/api/pull/7"
            .into();
        let notes = [n];
        assert!(
            !old_side(RuleId::STACK_RETARGET, &evidence(&notes, &[], &[], &marks))
                .unwrap()
                .acted
        );
        let events = [
            event(
                TaskEventKind::PrConflict,
                serde_json::json!({ "conflicting": true, "number": 7, "head_sha": "bbbbbbbb2",
                                    "repo": "acme/api" }),
            ),
            event(
                TaskEventKind::Reopened,
                serde_json::json!({ "number": 7, "head_sha": "bbbbbbbb2", "repo": "acme/api" }),
            ),
        ];
        let ev = evidence(&[], &events, &[], &marks);
        assert!(!old_side(RuleId::CONFLICT_NOTE, &ev).unwrap().acted);
        assert!(!old_reopen_side(&ev, None).acted);
        // The same events for acme/web (or naming no repo, as before) are this PR's.
        let mut ev = evidence(&[], &events, &[], &marks);
        ev.repo = "acme/API";
        assert!(old_side(RuleId::CONFLICT_NOTE, &ev).unwrap().acted);
        assert!(old_reopen_side(&ev, None).acted);
    }

    #[test]
    fn cap_note_counts_only_for_the_head_it_was_posted_on() {
        // The cap was noted (one flag per PR) with a comment at T0, on an earlier head; for a
        // head first seen an hour later it is not this head's action.
        let marks = ReviewMarks {
            cap_noted: true,
            ..ReviewMarks::default()
        };
        let cap = [NoteSeen {
            subject: CAP_COMMENT.into(),
            body: String::new(),
            at: T0,
        }];
        let later = T0 + time::Duration::hours(1);
        let o = old(RuleId::REVIEW_ROUND, &marks, &cap, later - SHADOW_WINDOW).unwrap();
        assert_eq!(o.kind, None, "{o:?}");
        let o = old(RuleId::REVIEW_ROUND, &marks, &cap, T0 - SHADOW_WINDOW).unwrap();
        assert_eq!(o.kind, Some("note_review_cap"));
    }

    #[test]
    fn decided_at_is_the_first_action_not_a_later_skip() {
        // The engine asked for a round at T0; 14 minutes later Codex answered and the rule
        // skips. The engine side, and the diff's decision row, is the T0 action.
        let act = row(
            DecisionKind::Action,
            Some("request_review"),
            "request round 2 of 3",
            T0,
        );
        let mut skip = row(
            DecisionKind::Skip,
            None,
            "Codex reviewed head bbbbbbb",
            T0 + time::Duration::minutes(14),
        );
        skip.last_seen_at = T0 + time::Duration::minutes(20);
        let e = engine_side(&[act.clone(), skip]).unwrap();
        assert_eq!(e.action_id, Some(act.id));
        assert_eq!(e.acted_at, Some(T0));
        assert_eq!(e.reason, "request round 2 of 3");
    }
}
