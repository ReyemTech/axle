//! Whether a task's PR stack is ready for the owner's merge, read from the PR rows the
//! delivery engine keeps (`TaskPr`), for the board's Shipping tag ("Ready to merge", or
//! "needs your merge · conflicts").
//!
//! Pure over the rows: the board reads them once per render. The badge is never looser than
//! the engine's own clean check (`delivery::engine::decide::auto_complete::unclean`) on what
//! the rows carry; it may be stricter (it also wants GitHub's merge state `clean`).
//!
//! Review threads are not on the rows. They are covered by where the badge is shown: only a
//! `delivering` task is judged (`ui::views::ShipTag::with_readiness`), which the engine's
//! auto-complete reaches only once `unclean` (unresolved threads included) is clean, and the
//! engine's Reopen rule sends a delivering task back to claimed whenever its PR has
//! unresolved threads, so it leaves Ready. That covers threads opened after the completion
//! and threads already open when the agent completed the task itself (`task_complete` does
//! not run `unclean`). A claimed task with an open PR shows "PR open · agent
//! working", never Ready.

use crate::domain::{CiState, PrState, ReviewState, TaskPr};

/// A current-head queue removal, with the diagnostics the observer read for its failure.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RemovedFromQueue {
    pub reason: Option<String>,
    pub at: time::OffsetDateTime,
    pub failed_jobs: Vec<String>,
    pub failed_test: Option<String>,
    pub failed_lower_pr: Option<i64>,
}

/// Whether the snapshot's latest queue removal still describes the PR's current head. The
/// observer clears `removed` when a PR rejoins the queue; the head check clears it on push.
pub fn current_queue_removal(
    pr_head: &str,
    snapshot_head: &str,
    queued: bool,
    removed: Option<&crate::delivery::engine::merge_queue::QueueRemoval>,
    failed_lower_pr: Option<i64>,
) -> Option<RemovedFromQueue> {
    if queued || !pr_head.eq_ignore_ascii_case(snapshot_head) {
        return None;
    }
    let removed = removed?;
    let removed_head = removed.head_sha.as_deref()?;
    if !removed_head.eq_ignore_ascii_case(pr_head) {
        return None;
    }
    Some(RemovedFromQueue {
        reason: removed.reason.clone(),
        at: removed.at,
        failed_jobs: removed.failed_jobs.clone(),
        failed_test: removed.failed_test.clone(),
        failed_lower_pr,
    })
}

/// Why an open PR is not ready to merge. The order is importance: the most important reason
/// across a stack's PRs is the one the card names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Blocker {
    /// The latest queue event removed this PR at its current head, and it has not rejoined.
    RemovedFromQueue(RemovedFromQueue),
    /// Review threads are unresolved on it (how many), as the engine's clean check counts
    /// them (`auto_complete::unclean`: any head, outdated included, re-raised not), read from
    /// its snapshot: auto-merge does not queue it, and takes it out of the queue.
    UnresolvedThreads(usize),
    /// In its base branch's merge queue, at this position (1 is next).
    InMergeQueue(i64),
    /// A draft cannot merge.
    Draft,
    /// GitHub's merge state `dirty`.
    Conflicts,
    CiFailing,
    ChangesRequested,
    /// Axle stopped requesting review rounds at `review.max_rounds`.
    ReviewCap,
    /// GitHub's merge state `behind`: the default branch moved on (its name when known).
    Behind(Option<String>),
    /// GitHub's merge state `blocked` (a branch protection rule).
    MergeBlocked,
    CiRunning,
    /// No review yet (no PR review, no Codex round on the head and none carried to it), no
    /// review on the current head (`review_on_head`), or GitHub's merge state `unstable`.
    ReviewPending,
    NoCi,
}

impl Blocker {
    pub fn text(&self) -> String {
        match self {
            Self::RemovedFromQueue(removed) => {
                if let Some(lower) = removed.failed_lower_pr {
                    format!("removed from queue · below it, #{lower} failed")
                } else if !removed.failed_jobs.is_empty() {
                    format!(
                        "removed from queue · failed checks: {}",
                        removed.failed_jobs.join(", ")
                    )
                } else if let Some(reason) = &removed.reason {
                    format!("removed from queue: {reason}")
                } else {
                    "removed from queue".into()
                }
            }
            Self::UnresolvedThreads(1) => "1 unresolved review thread".into(),
            Self::UnresolvedThreads(n) => format!("{n} unresolved review threads"),
            Self::InMergeQueue(n) => format!("in merge queue #{n}"),
            Self::Draft => "draft".into(),
            Self::Conflicts => "conflicts".into(),
            Self::CiFailing => "CI failing".into(),
            Self::ChangesRequested => "changes requested".into(),
            Self::ReviewCap => "review cap reached".into(),
            Self::Behind(Some(b)) => format!("behind {b}"),
            Self::Behind(None) => "behind its base".into(),
            Self::MergeBlocked => "merge blocked".into(),
            Self::CiRunning => "CI running".into(),
            Self::ReviewPending => "review pending".into(),
            Self::NoCi => "no CI".into(),
        }
    }
}

/// A stack's most important blocker, and the PR it is on when that is not the card's
/// current PR (`store::current_pr`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeReason {
    pub blocker: Blocker,
    pub other_pr: Option<i64>,
}

impl MergeReason {
    /// "conflicts", or "PR #12: conflicts" when it is on another PR of the stack.
    pub fn text(&self) -> String {
        match self.other_pr {
            Some(n) => format!("PR #{n}: {}", self.blocker.text()),
            None => self.blocker.text(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// Every open PR of the stack: read by GitHub, CI passing, merge state clean, no change
    /// request, review cap not reached, not in the merge queue.
    Ready,
    NotReady(MergeReason),
    /// Nothing to judge by: no open PR, or none read by GitHub yet (or its merge state not
    /// known yet) and no reason found on the others.
    Unknown,
}

/// Whether `pr`'s review stands for its current head, as far as its row can tell, the way
/// the engine's clean check reads it (`auto_complete::unclean`):
///
/// - a review round Axle asked for (or wanted) on this head is answered only by a Codex
///   round on it (the row's request has no time, so a carried review does not answer it,
///   as in `requested_unanswered`);
/// - once Codex reviewed the PR, the head needs its own Codex round or a review carried
///   forward to it after a rebase-only push ("no review on its head"). Human reviews carry
///   no head on the row, so a PR Codex never reviewed relies on `review_state` alone.
fn review_on_head(pr: &TaskPr) -> bool {
    let Some(head) = pr.head_sha.as_deref().filter(|h| !h.is_empty()) else {
        return true;
    };
    let marks = &pr.review_marks;
    let on_head = |h: &Option<String>| {
        h.as_deref()
            .is_some_and(|h| !h.is_empty() && h.eq_ignore_ascii_case(head))
    };
    let rounded = marks.codex_reviewed(head);
    if (on_head(&marks.requested_head) || on_head(&marks.wanted_head)) && !rounded {
        return false;
    }
    marks.codex_commits.is_empty() || rounded || on_head(&marks.diff_head)
}

/// Whether a review stands for `pr`'s head without a PR review object: a clean Codex round
/// on the head (Codex can answer with only its summary comment, which GitHub keeps no review
/// for), or a review carried forward to the head after a rebase-only push. The engine's
/// clean check accepts both (`by_round`, `carried` in `auto_complete::unclean`), so a PR
/// whose `review_state` is `None` is reviewed when either holds. A round whose summary
/// reports findings is not: it may leave no review thread for the engine's Reopen rule, and
/// a task completed by hand skips the clean check.
fn reviewed_without_review(pr: &TaskPr) -> bool {
    let Some(head) = pr.head_sha.as_deref().filter(|h| !h.is_empty()) else {
        return false;
    };
    let marks = &pr.review_marks;
    marks.codex_clean(head)
        || marks
            .diff_head
            .as_deref()
            .is_some_and(|h| !h.is_empty() && h.eq_ignore_ascii_case(head))
}

/// The most important reason open PR `pr` cannot merge yet; `Err(())` when its merge state
/// is not known (not read, or GitHub still computing it) and nothing else stands.
fn blocker(pr: &TaskPr, removed: Option<&RemovedFromQueue>) -> Result<Option<Blocker>, ()> {
    let word = pr.mergeable.as_deref();
    let found = if let Some(removed) = removed {
        Some(Blocker::RemovedFromQueue(removed.clone()))
    } else if let Some(q) = &pr.merge_queue {
        Some(Blocker::InMergeQueue(q.position))
    } else if word == Some("draft") {
        Some(Blocker::Draft)
    } else if word == Some("dirty") {
        Some(Blocker::Conflicts)
    } else if pr.ci_state == CiState::Failing {
        Some(Blocker::CiFailing)
    } else if pr.review_state == ReviewState::ChangesRequested {
        Some(Blocker::ChangesRequested)
    } else if pr.review_marks.cap_reached {
        Some(Blocker::ReviewCap)
    } else if word == Some("behind") {
        Some(Blocker::Behind(
            pr.default_branch.clone().or_else(|| pr.base_ref.clone()),
        ))
    } else if word == Some("blocked") {
        Some(Blocker::MergeBlocked)
    } else if pr.ci_state == CiState::Pending {
        Some(Blocker::CiRunning)
    } else if (pr.review_state == ReviewState::None && !reviewed_without_review(pr))
        || !review_on_head(pr)
        || word == Some("unstable")
    {
        Some(Blocker::ReviewPending)
    } else if pr.ci_state == CiState::None {
        Some(Blocker::NoCi)
    } else {
        None
    };
    match (found, word) {
        (Some(b), _) => Ok(Some(b)),
        (None, Some("clean" | "has_hooks")) => Ok(None),
        (None, _) => Err(()),
    }
}

/// Whether the PR stack `stack` (a task's `task_prs` rows, in stack order) is ready for the
/// owner's merge (see `Readiness`).
pub fn merge_readiness(stack: &[TaskPr]) -> Readiness {
    merge_readiness_with_blockers(stack, &std::collections::HashMap::new())
}

/// As `merge_readiness`, with the blockers only a PR's stored snapshot shows
/// (`snapshot_blockers`, by PR URL): a queue removal that still matches its current head
/// (supplied only when the snapshot says it is the latest queue event and the PR is not
/// queued again; it stands for the PR), or unresolved review threads (added to what its row
/// shows).
pub fn merge_readiness_with_blockers(
    stack: &[TaskPr],
    blockers: &std::collections::HashMap<String, Blocker>,
) -> Readiness {
    let open = |p: &&TaskPr| p.state == PrState::Open && p.merged_at.is_none();
    let current = crate::store::current_pr(stack).map(|p| p.url.as_str());
    let mut unknown = false;
    let mut worst: Option<MergeReason> = None;
    let mut any = false;
    for pr in stack.iter().filter(open) {
        any = true;
        if let Some(found) = blockers.get(&pr.url) {
            let reason = MergeReason {
                blocker: found.clone(),
                other_pr: pr.number.filter(|_| Some(pr.url.as_str()) != current),
            };
            if worst.as_ref().is_none_or(|w| reason.blocker < w.blocker) {
                worst = Some(reason);
            }
            if matches!(found, Blocker::RemovedFromQueue(_)) {
                continue;
            }
        }
        if pr.checked_at.is_none() {
            unknown = true;
            continue;
        }
        match blocker(pr, None) {
            Ok(Some(b)) => {
                if worst.as_ref().is_none_or(|w| b < w.blocker) {
                    worst = Some(MergeReason {
                        blocker: b,
                        other_pr: pr.number.filter(|_| Some(pr.url.as_str()) != current),
                    });
                }
            }
            Ok(None) => {}
            Err(()) => unknown = true,
        }
    }
    match worst {
        Some(r) => Readiness::NotReady(r),
        None if !any || unknown => Readiness::Unknown,
        None => Readiness::Ready,
    }
}

/// The blockers only the stored snapshots show, for the open PRs on `stack`, for
/// `merge_readiness_with_blockers` (the board and the ready-to-merge wait read them alike):
/// unresolved review threads, and a current-head merge-queue removal (which stands for the
/// PR). The snapshot is structured forge state; `note_dequeued`'s ledger detail supplies the
/// lower-PR attribution added by the rule.
pub async fn snapshot_blockers(
    store: &dyn crate::store::Store,
    host: &str,
    stack: &[TaskPr],
) -> crate::store::StoreResult<std::collections::HashMap<String, Blocker>> {
    use crate::delivery::engine::model::PrSnapshot;
    use crate::store::{ActionOutcome, EngineActionFilter, PrKey};

    let mut removals = std::collections::HashMap::new();
    for pr in stack
        .iter()
        .filter(|p| p.state == crate::domain::PrState::Open)
    {
        let (Some(number), Some(head)) = (pr.number, pr.head_sha.as_deref()) else {
            continue;
        };
        let key = PrKey {
            forge: "github".into(),
            host: host.to_string(),
            repo_path: pr.repo.to_ascii_lowercase(),
            number,
        };
        let Some(stored) = store.pr_snapshot(&key).await? else {
            continue;
        };
        let Ok(snapshot) = serde_json::from_value::<PrSnapshot>(stored.snapshot) else {
            continue;
        };
        // The engine's marks prove which requests it posted, which tells a re-raised thread
        // (`PrSnapshot::re_raised`); read only when a thread could be re-raised at all.
        let marks = if snapshot.may_re_raise() {
            store.engine_marks(&key).await?
        } else {
            Vec::new()
        };
        let (open_threads, _) = snapshot.open_thread_counts(&marks);
        if open_threads > 0 {
            removals.insert(pr.url.clone(), Blocker::UnresolvedThreads(open_threads));
        }
        let Some(removed) = snapshot.dequeued() else {
            continue;
        };

        let actions = store
            .list_engine_actions(&EngineActionFilter {
                repo_path: Some(pr.repo.to_ascii_lowercase()),
                number: Some(number),
                head_sha: Some(head.to_string()),
                rule: Some("dequeue_note".into()),
                outcome: Some(ActionOutcome::Done),
                limit: 100,
                ..EngineActionFilter::default()
            })
            .await?;
        let removed_at = removed
            .at
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        let failed_lower_pr = actions
            .iter()
            .find(|action| {
                action.key.host == host
                    && action.key.forge == "github"
                    && action.action_kind.as_deref() == Some("note_dequeued")
                    && action.detail.get("at").and_then(serde_json::Value::as_str)
                        == Some(removed_at.as_str())
            })
            .and_then(|action| action.detail.get("failed_lower_pr"))
            .and_then(serde_json::Value::as_i64);
        if let Some(removed) = current_queue_removal(
            head,
            &snapshot.change.head_sha,
            snapshot.queued().is_some(),
            Some(removed),
            failed_lower_pr,
        ) {
            removals.insert(pr.url.clone(), Blocker::RemovedFromQueue(removed));
        }
    }
    Ok(removals)
}

#[cfg(test)]
pub(crate) mod tests {
    use time::macros::datetime;
    use uuid::Uuid;

    use super::*;
    use crate::domain::{PrLinkedBy, PrQueue, ProjectId, ReviewMarks, TaskId};

    /// Open PR `n` of acme/web, read by GitHub: CI passing, merge state clean, approved.
    pub(crate) fn ready_pr(n: i64) -> TaskPr {
        TaskPr {
            task_id: TaskId::from(Uuid::nil()),
            project_id: ProjectId::from(Uuid::nil()),
            repo: "acme/web".into(),
            number: Some(n),
            url: format!("https://github.com/acme/web/pull/{n}"),
            linked_by: PrLinkedBy::Agent,
            head_ref: Some(format!("feat/{n}")),
            base_ref: Some("main".into()),
            head_sha: Some("aaaaaaaa1".into()),
            title: None,
            state: PrState::Open,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: CiState::Passing,
            ci_failing: vec![],
            checked_at: Some(datetime!(2026-12-09 12:00 UTC)),
            mergeable: Some("clean".into()),
            review_state: ReviewState::Approved,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 0,
            review_marks: ReviewMarks::default(),
            linked_at: datetime!(2026-12-09 10:00 UTC),
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: Some("main".into()),
            ci_failing_since: None,
            closed_at: None,
            merge_queue: None,
        }
    }

    fn reason(r: Readiness) -> String {
        match r {
            Readiness::NotReady(r) => r.text(),
            other => panic!("expected a reason, got {other:?}"),
        }
    }

    #[test]
    fn a_clean_pr_is_ready_and_has_hooks_counts_as_clean() {
        assert_eq!(merge_readiness(&[ready_pr(7)]), Readiness::Ready);
        let mut p = ready_pr(7);
        p.mergeable = Some("has_hooks".into());
        p.review_state = ReviewState::Commented;
        assert_eq!(merge_readiness(&[p]), Readiness::Ready);
    }

    #[test]
    fn unknown_without_an_open_pr_a_read_or_a_merge_state() {
        assert_eq!(merge_readiness(&[]), Readiness::Unknown);
        let mut unread = ready_pr(7);
        unread.checked_at = None;
        assert_eq!(merge_readiness(&[unread]), Readiness::Unknown);
        let mut merged = ready_pr(7);
        merged.state = PrState::Merged;
        assert_eq!(merge_readiness(&[merged]), Readiness::Unknown);
        for word in [None, Some("unknown")] {
            let mut p = ready_pr(7);
            p.mergeable = word.map(str::to_string);
            assert_eq!(merge_readiness(&[p]), Readiness::Unknown, "{word:?}");
        }
        // A reason on a read PR still shows while another is unread.
        let mut unread = ready_pr(7);
        unread.checked_at = None;
        let mut failing = ready_pr(8);
        failing.ci_state = CiState::Failing;
        assert_eq!(
            merge_readiness(&[unread, failing]),
            Readiness::NotReady(MergeReason {
                blocker: Blocker::CiFailing,
                other_pr: None,
            })
        );
    }

    #[test]
    fn each_reason_in_words() {
        type Edit = fn(&mut TaskPr);
        let cases: [(Edit, &str); 12] = [
            (
                |p| {
                    p.merge_queue = Some(PrQueue {
                        state: "queued".into(),
                        position: 2,
                    })
                },
                "in merge queue #2",
            ),
            (|p| p.mergeable = Some("draft".into()), "draft"),
            (|p| p.mergeable = Some("dirty".into()), "conflicts"),
            (|p| p.ci_state = CiState::Failing, "CI failing"),
            (
                |p| p.review_state = ReviewState::ChangesRequested,
                "changes requested",
            ),
            (|p| p.review_marks.cap_reached = true, "review cap reached"),
            (|p| p.mergeable = Some("behind".into()), "behind main"),
            (|p| p.mergeable = Some("blocked".into()), "merge blocked"),
            (|p| p.ci_state = CiState::Pending, "CI running"),
            (|p| p.review_state = ReviewState::None, "review pending"),
            (|p| p.mergeable = Some("unstable".into()), "review pending"),
            (|p| p.ci_state = CiState::None, "no CI"),
        ];
        for (edit, want) in cases {
            let mut p = ready_pr(7);
            edit(&mut p);
            assert_eq!(reason(merge_readiness(&[p])), want);
        }
    }

    #[test]
    fn a_review_must_stand_for_the_current_head() {
        let head = "aaaaaaaa1";
        // Codex reviewed the earlier head; a push, and Axle asked for a round on this one.
        let mut p = ready_pr(7);
        p.review_marks.codex_commits = vec!["0ld00000".into()];
        p.review_marks.requested_head = Some(head.into());
        assert_eq!(reason(merge_readiness(&[p.clone()])), "review pending");
        // A carried review does not answer a request for this head.
        p.review_marks.diff_head = Some(head.into());
        assert_eq!(reason(merge_readiness(&[p.clone()])), "review pending");
        // Codex's round on this head answers it.
        p.review_marks.codex_commits.push("aaaaaaa".into());
        assert_eq!(merge_readiness(&[p]), Readiness::Ready);
        // A round wanted while Axle had no write token waits the same way.
        let mut w = ready_pr(7);
        w.review_marks.wanted_head = Some(head.into());
        assert_eq!(reason(merge_readiness(&[w])), "review pending");
        // No request yet, but Codex's last round is on an earlier head.
        let mut old = ready_pr(7);
        old.review_marks.codex_commits = vec!["0ld00000".into()];
        assert_eq!(reason(merge_readiness(&[old.clone()])), "review pending");
        // A rebase-only push carried that review to this head.
        old.review_marks.diff_head = Some(head.into());
        assert_eq!(merge_readiness(&[old]), Readiness::Ready);
        // A request for another head is not this head's.
        let mut other = ready_pr(7);
        other.review_marks.requested_head = Some("0ld00000".into());
        assert_eq!(merge_readiness(&[other]), Readiness::Ready);
    }

    #[test]
    fn a_codex_round_on_the_head_counts_without_a_review_object() {
        // #402: Codex answered with its summary comment only, so GitHub has no PR review
        // (`review_state` None), but the row records its round on the head.
        let mut p = ready_pr(7);
        p.review_state = ReviewState::None;
        p.review_marks.codex_commits = vec!["aaaaaaa".into()];
        // A round whose summary reports findings (no review threads) is no review.
        assert_eq!(reason(merge_readiness(&[p.clone()])), "review pending");
        // A clean round on the head is.
        p.review_marks.codex_clean_commits = vec!["aaaaaaa".into()];
        assert_eq!(merge_readiness(&[p.clone()]), Readiness::Ready);
        // A review carried forward to this head after a rebase-only push counts too.
        let mut carried = ready_pr(7);
        carried.review_state = ReviewState::None;
        carried.review_marks.codex_commits = vec!["0ld00000".into()];
        carried.review_marks.diff_head = Some("aaaaaaaa1".into());
        assert_eq!(merge_readiness(&[carried]), Readiness::Ready);
        // A round on an earlier head only is still pending.
        let mut old = ready_pr(7);
        old.review_state = ReviewState::None;
        old.review_marks.codex_commits = vec!["0ld00000".into()];
        assert_eq!(reason(merge_readiness(&[old])), "review pending");
        // The rest of `review_on_head` holds: a request for this head that only a carried
        // review answers is pending.
        let mut asked = ready_pr(7);
        asked.review_state = ReviewState::None;
        asked.review_marks.codex_commits = vec!["0ld00000".into()];
        asked.review_marks.diff_head = Some("aaaaaaaa1".into());
        asked.review_marks.requested_head = Some("aaaaaaaa1".into());
        assert_eq!(reason(merge_readiness(&[asked])), "review pending");
        // GitHub's merge state still decides: `unstable` waits.
        p.mergeable = Some("unstable".into());
        assert_eq!(reason(merge_readiness(&[p])), "review pending");
    }

    #[test]
    fn the_most_important_reason_wins_across_the_stack() {
        // On one PR: conflicts and CI failing → conflicts.
        let mut p = ready_pr(7);
        p.mergeable = Some("dirty".into());
        p.ci_state = CiState::Failing;
        assert_eq!(reason(merge_readiness(&[p])), "conflicts");
        // Across PRs: #7 (lower in the stack) is behind, the current #8 has CI running.
        let mut lower = ready_pr(7);
        lower.mergeable = Some("behind".into());
        let mut top = ready_pr(8);
        top.ci_state = CiState::Pending;
        assert_eq!(
            reason(merge_readiness(&[lower.clone(), top.clone()])),
            "PR #7: behind main"
        );
        // The current PR's own reason has no prefix.
        top.ci_state = CiState::Failing;
        assert_eq!(reason(merge_readiness(&[lower, top])), "CI failing");
        // One clean PR does not make a stack ready.
        let mut queued = ready_pr(8);
        queued.merge_queue = Some(PrQueue {
            state: "awaiting_checks".into(),
            position: 1,
        });
        assert_eq!(
            reason(merge_readiness(&[ready_pr(7), queued])),
            "in merge queue #1"
        );
        // A merged lower PR is not judged.
        let mut merged = ready_pr(7);
        merged.state = PrState::Merged;
        merged.mergeable = Some("dirty".into());
        assert_eq!(merge_readiness(&[merged, ready_pr(8)]), Readiness::Ready);
    }

    #[test]
    fn a_current_queue_removal_outranks_ready_and_queued() {
        let removed = RemovedFromQueue {
            reason: Some("failing checks".into()),
            at: datetime!(2026-12-09 12:30 UTC),
            failed_jobs: vec!["lint".into()],
            failed_test: Some("tests::broken".into()),
            failed_lower_pr: Some(8),
        };
        let removals = std::collections::HashMap::from([(
            ready_pr(7).url.clone(),
            Blocker::RemovedFromQueue(removed),
        )]);
        assert!(matches!(
            merge_readiness_with_blockers(&[ready_pr(7)], &removals),
            Readiness::NotReady(MergeReason {
                blocker: Blocker::RemovedFromQueue(_),
                other_pr: None,
            })
        ));

        let mut queued = ready_pr(7);
        queued.merge_queue = Some(crate::domain::PrQueue {
            state: "queued".into(),
            position: 1,
        });
        assert_eq!(
            reason(merge_readiness_with_blockers(&[queued], &removals)),
            "removed from queue · below it, #8 failed"
        );
    }

    #[test]
    fn unresolved_threads_from_the_snapshot_keep_a_clean_row_from_ready() {
        let threads = |n| {
            std::collections::HashMap::from([(
                ready_pr(7).url.clone(),
                Blocker::UnresolvedThreads(n),
            )])
        };
        assert_eq!(
            reason(merge_readiness_with_blockers(&[ready_pr(7)], &threads(2))),
            "2 unresolved review threads"
        );
        assert_eq!(
            reason(merge_readiness_with_blockers(&[ready_pr(7)], &threads(1))),
            "1 unresolved review thread"
        );
        // Added to the row's own reasons: the more important one is named.
        let mut queued = ready_pr(7);
        queued.merge_queue = Some(crate::domain::PrQueue {
            state: "queued".into(),
            position: 1,
        });
        assert_eq!(
            reason(merge_readiness_with_blockers(&[queued], &threads(2))),
            "2 unresolved review threads"
        );
        let mut draft = ready_pr(7);
        draft.mergeable = Some("draft".into());
        assert_eq!(
            reason(merge_readiness_with_blockers(&[draft], &threads(2))),
            "2 unresolved review threads"
        );
    }

    #[test]
    fn a_push_or_requeue_clears_the_removed_queue_blocker() {
        use crate::delivery::engine::merge_queue::QueueRemoval;

        let removal = QueueRemoval {
            id: "RFMQ_1".into(),
            at: datetime!(2026-12-09 12:30 UTC),
            reason: Some("failing checks".into()),
            head_sha: Some("aaaaaaaa1".into()),
            failed_jobs: vec!["lint".into()],
            failed_test: Some("tests::broken".into()),
            group_sha: None,
            run_url: None,
        };
        assert!(
            current_queue_removal("aaaaaaaa1", "aaaaaaaa1", false, Some(&removal), None).is_some()
        );
        assert!(
            current_queue_removal("bbbbbbbb2", "bbbbbbbb2", false, Some(&removal), None).is_none()
        );
        assert!(
            current_queue_removal("aaaaaaaa1", "aaaaaaaa1", true, Some(&removal), None).is_none()
        );
        let mut missing_head = removal;
        missing_head.head_sha = None;
        assert!(
            current_queue_removal("aaaaaaaa1", "aaaaaaaa1", false, Some(&missing_head), None,)
                .is_none()
        );
    }
}
