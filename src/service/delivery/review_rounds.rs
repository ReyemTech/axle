//! Axle requests Codex review rounds itself, from the GitHub poller (docs/delivery.md,
//! "Review rounds"). Codex reviews round 1 by itself when a PR opens; every later round
//! needs an `@codex review` comment, which Axle posts with the merge token once:
//!
//! - the PR is open, not a draft, CI is not failing, and its head is past every commit Codex
//!   reviewed (and no review was carried forward to it);
//! - Codex's last round had findings, and every review thread is resolved (or outdated);
//! - no request is pending on the head (one Axle claimed, or anyone's after Codex's last
//!   round);
//! - the PR has fewer than `review.max_rounds` rounds. At the cap Axle marks the PR so it
//!   never auto-completes (the owner decides) and, with a write token, posts one "review
//!   cap reached" comment instead.
//!
//! A rebase-only push changes no patch: the poller hashes each head's changed files with
//! their hunk headers stripped (`file_digest`, `patch_hash`), and a head whose hash equals
//! the last reviewed head's carries that review forward (`ReviewMark::Diff`) instead,
//! whether its round was clean or had findings.
//! Without a merge token nothing is posted: the owner's agent is told to post the request
//! (one note and wake per head) and Needs you shows "Review round needed".
//!
//! Every write is a guarded store write (`Store::mark_review`) made before anything is sent,
//! so a lost race posts nothing; a request whose post fails gives its claim back.

use super::auto_complete::Verdict;
use super::{DeliveryError, DeliveryService};
use crate::delivery::github::api::PrFile;
use crate::delivery::github::client::GithubClient;
use crate::delivery::links::RepoRef;
use crate::delivery::patch;
use crate::domain::{CiState, PrState, Task, TaskPr, WakeTrigger, merge_commits};
use crate::store::{ReviewMark, ReviewMarkWrite};

/// The hidden marker in Axle's `@codex review` comments.
pub const REQUEST_MARKER: &str = "<!-- axl:review-request -->";
/// The hidden marker in Axle's "review cap reached" comment: seen in the conversation, the
/// comment is not posted again.
pub const CAP_MARKER: &str = "<!-- axl:review-cap -->";

/// What `decide` says to do about a PR's next review round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundAction {
    Nothing,
    /// Codex reviewed the head, whose patch hash is not stored yet: store it, so a later
    /// rebase-only push can carry this review forward.
    RecordDiff,
    /// No round is due on the head, but Codex reviewed an earlier one: carry that review
    /// forward if the head's patch hash equals the stored one (a rebase-only push after a
    /// clean round, say), otherwise nothing.
    Carry,
    /// A round is due on the head: carry the last review forward if the head's patch hash
    /// equals the stored one, otherwise request round `rounds`.
    Request {
        rounds: i64,
    },
    /// A round would be due, but the PR has `rounds` rounds, at or past the cap: post the
    /// cap comment (once).
    Cap {
        rounds: i64,
    },
}

fn same(a: Option<&str>, b: &str) -> bool {
    a.is_some_and(|a| a.eq_ignore_ascii_case(b))
}

/// The rule (see the module comment) for `pr` as stored and `v`, its review state read on
/// GitHub this cycle, under `max_rounds`.
pub fn decide(pr: &TaskPr, v: &Verdict, max_rounds: i64) -> RoundAction {
    let Some(head) = pr.head_sha.as_deref() else {
        return RoundAction::Nothing;
    };
    if pr.state != PrState::Open
        || !v.open
        || v.draft
        || pr.ci_state == CiState::Failing
        || !v.head_sha.eq_ignore_ascii_case(head)
    {
        return RoundAction::Nothing;
    }
    let marks = &pr.review_marks;
    if v.codex_reviewed(head) || marks.codex_reviewed(head) {
        return if same(marks.diff_head.as_deref(), head) {
            RoundAction::Nothing
        } else {
            RoundAction::RecordDiff
        };
    }
    let Some(last) = v.last_round() else {
        // Codex has not reviewed anything yet: round 1 is its own.
        return RoundAction::Nothing;
    };
    if same(marks.diff_head.as_deref(), head) {
        // Carried forward to this head already.
        return RoundAction::Nothing;
    }
    if last.clean
        || !v.threads_settled()
        || same(marks.requested_head.as_deref(), head)
        || v.request_pending
    {
        return if marks.diff_hash.is_some() {
            RoundAction::Carry
        } else {
            RoundAction::Nothing
        };
    }
    let seen: Vec<String> = v.codex_rounds.iter().map(|r| r.sha.clone()).collect();
    let rounds = merge_commits(&marks.codex_commits, &seen).len() as i64;
    if rounds >= max_rounds {
        if marks.cap_noted {
            RoundAction::Nothing
        } else {
            RoundAction::Cap { rounds }
        }
    } else {
        RoundAction::Request { rounds: rounds + 1 }
    }
}

/// One changed file's part of a head's patch hash; see `crate::delivery::patch`.
pub fn file_digest(f: &PrFile) -> String {
    patch::file_digest(&patch::FilePatch {
        filename: &f.filename,
        previous_filename: f.previous_filename.as_deref(),
        status: f.status.as_deref(),
        patch: f.patch.as_deref(),
    })
}

pub use crate::delivery::patch::patch_hash;

/// What `request_round` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requested {
    /// The comment was posted.
    Posted,
    /// The head was claimed already (another writer won, or the PR moved): nothing sent.
    Lost,
    /// GitHub refused or could not be reached; the claim was given back.
    Failed(crate::delivery::github::client::GhError),
}

/// What `post_review_cap` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapNote {
    /// Marked now, and posted (or no post was asked for).
    Marked,
    /// Marked before: nothing written or sent.
    Already,
    /// The post failed; the mark was given back.
    Failed(crate::delivery::github::client::GhError),
}

impl DeliveryService {
    /// Claims `head` of `task`'s PR `pr` for review round `rounds`, then posts `@codex review`
    /// on it with the merge token (`client`). A lost claim sends nothing; a failed post gives
    /// the claim back, so a later cycle tries again.
    pub async fn request_round(
        &self,
        client: &GithubClient,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        rounds: i64,
    ) -> Result<Requested, DeliveryError> {
        let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
            return Ok(Requested::Lost);
        };
        let claim = ReviewMarkWrite {
            task: task.id,
            number,
            mark: ReviewMark::Request {
                head: head.to_string(),
                rounds,
            },
            note: None,
        };
        if !self.store.mark_review(&claim).await? {
            return Ok(Requested::Lost);
        }
        let body = format!("@codex review\n\n{REQUEST_MARKER}");
        match client.post_comment(&repo, number, &body).await {
            Ok(()) => Ok(Requested::Posted),
            Err(e) => {
                self.store
                    .mark_review(&ReviewMarkWrite {
                        task: task.id,
                        number,
                        mark: ReviewMark::Unrequest {
                            head: head.to_string(),
                            rounds: pr.review_rounds,
                        },
                        note: None,
                    })
                    .await?;
                Ok(Requested::Failed(e))
            }
        }
    }

    /// `request_round` for the replacement of an unanswered request on `head`: claims
    /// `head` again (`ReviewMark::Rerequest`), then posts. A failed post leaves the earlier
    /// request's mark as it was.
    pub async fn rerequest_round(
        &self,
        client: &GithubClient,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        rounds: i64,
    ) -> Result<Requested, DeliveryError> {
        let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
            return Ok(Requested::Lost);
        };
        let claim = ReviewMarkWrite {
            task: task.id,
            number,
            mark: ReviewMark::Rerequest {
                head: head.to_string(),
                rounds,
            },
            note: None,
        };
        if !self.store.mark_review(&claim).await? {
            return Ok(Requested::Lost);
        }
        let body = format!("@codex review\n\n{REQUEST_MARKER}");
        match client.post_comment(&repo, number, &body).await {
            Ok(()) => Ok(Requested::Posted),
            Err(e) => Ok(Requested::Failed(e)),
        }
    }

    /// A round is due on `task`'s PR `pr` at the cap: marks it, so the PR never auto-completes
    /// whether or not the cap comment can be posted. Whether it was marked now.
    pub async fn reach_review_cap(&self, task: &Task, pr: &TaskPr) -> Result<bool, DeliveryError> {
        let Some(number) = pr.number else {
            return Ok(false);
        };
        Ok(self
            .store
            .mark_review(&ReviewMarkWrite {
                task: task.id,
                number,
                mark: ReviewMark::CapReached,
                note: None,
            })
            .await?)
    }

    /// The cap is reached on `task`'s PR `pr` (`rounds` of `max` rounds): marks it, then posts
    /// the cap comment with `client` (`None`: the comment is on the PR already, only the mark
    /// is written). A post that fails gives the mark back for a later cycle. Whether the PR
    /// is marked now (`false` when it was marked before, or the post failed).
    pub async fn note_review_cap(
        &self,
        client: Option<&GithubClient>,
        task: &Task,
        pr: &TaskPr,
        rounds: i64,
        max: i64,
    ) -> Result<bool, DeliveryError> {
        Ok(
            match self.post_review_cap(client, task, pr, rounds, max).await? {
                CapNote::Marked => true,
                CapNote::Already => false,
                CapNote::Failed(e) => {
                    let number = pr.number.unwrap_or_default();
                    eprintln!("axl: github: cannot post the review-cap note on PR #{number}: {e}");
                    false
                }
            },
        )
    }

    /// `note_review_cap`, saying what happened.
    pub async fn post_review_cap(
        &self,
        client: Option<&GithubClient>,
        task: &Task,
        pr: &TaskPr,
        rounds: i64,
        max: i64,
    ) -> Result<CapNote, DeliveryError> {
        let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
            return Ok(CapNote::Already);
        };
        let marked = self
            .store
            .mark_review(&ReviewMarkWrite {
                task: task.id,
                number,
                mark: ReviewMark::CapNoted,
                note: None,
            })
            .await?;
        if !marked {
            return Ok(CapNote::Already);
        }
        if let Some(client) = client {
            let body = format!(
                "Review cap reached ({rounds} of {max} rounds): Axle stops requesting reviews; \
                 the owner decides.\n\n{CAP_MARKER}"
            );
            if let Err(e) = client.post_comment(&repo, number, &body).await {
                self.store
                    .mark_review(&ReviewMarkWrite {
                        task: task.id,
                        number,
                        mark: ReviewMark::CapUnnoted,
                        note: None,
                    })
                    .await?;
                return Ok(CapNote::Failed(e));
            }
        }
        Ok(CapNote::Marked)
    }

    /// Review round `rounds` is due on `head` of `task`'s PR `pr`, and Axle has no write token
    /// to ask for it: tells the owner's agent to post `@codex review` itself (a note in the
    /// thread and a wake), once per head. Whether it was told now.
    pub async fn review_round_wanted(
        &self,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        rounds: i64,
        max: i64,
    ) -> Result<bool, DeliveryError> {
        let Some(number) = pr.number else {
            return Ok(false);
        };
        let short = &head[..head.len().min(7)];
        let at = super::auto_complete::place(pr);
        let note = self.system_note(
            task,
            format!("Review round needed on PR #{number}{at}"),
            format!(
                "Review round needed on PR #{number}{at} ({}): Codex's last round had findings, \
                 they are resolved, and the head `{short}` has not been reviewed (round {rounds} \
                 of {max}). Axle has no write credential (a GitHub App or AXL_GITHUB_MERGE_TOKEN) to ask for it, so \
                 comment `@codex review` on the PR yourself, once.",
                pr.url
            ),
            true,
        );
        let told = self
            .store
            .mark_review(&ReviewMarkWrite {
                task: task.id,
                number,
                mark: ReviewMark::Wanted {
                    head: head.to_string(),
                },
                note: Some(note.clone()),
            })
            .await?;
        if told {
            self.notifier().message_created(&note).await;
            self.wake_for_github(task, WakeTrigger::ReviewActivity)
                .await;
        }
        Ok(told)
    }

    /// Stores `hash` as the patch hash of `head` of `task`'s PR `pr`: the head Codex reviewed,
    /// or one its last review is carried forward to (a rebase-only push). Whether it changed.
    pub async fn set_review_diff(
        &self,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        hash: &str,
    ) -> Result<bool, DeliveryError> {
        let Some(number) = pr.number else {
            return Ok(false);
        };
        Ok(self
            .store
            .mark_review(&ReviewMarkWrite {
                task: task.id,
                number,
                mark: ReviewMark::Diff {
                    head: head.to_string(),
                    hash: hash.to_string(),
                },
                note: None,
            })
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{PrLinkedBy, ReviewMarks, ReviewState, TaskId};
    use crate::service::delivery::auto_complete::{CodexRound, ThreadSeen};

    const HEAD: &str = "bbbb2222cccc";
    const OLD: &str = "aaaa1111dddd";

    fn pr(marks: ReviewMarks) -> TaskPr {
        TaskPr {
            task_id: TaskId::new(),
            project_id: crate::domain::ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(12),
            url: "https://github.com/acme/web/pull/12".into(),
            linked_by: PrLinkedBy::Agent,
            head_ref: Some("feat/x".into()),
            base_ref: Some("main".into()),
            head_sha: Some(HEAD.into()),
            title: None,
            state: PrState::Open,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: CiState::Passing,
            ci_failing: Vec::new(),
            checked_at: None,
            mergeable: Some("clean".into()),
            review_state: ReviewState::Commented,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 1,
            review_marks: marks,
            linked_at: time::OffsetDateTime::UNIX_EPOCH,
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
        }
    }

    fn v(rounds: &[(&str, bool)], resolved: bool) -> Verdict {
        Verdict {
            head_sha: HEAD.into(),
            open: true,
            draft: false,
            conflicting: false,
            reviewed_on_head: false,
            changes_requested: false,
            threads_complete: true,
            threads: vec![ThreadSeen {
                resolved,
                outdated: false,
                opened_at: None,
            }],
            codex_rounds: rounds
                .iter()
                .enumerate()
                .map(|(i, (sha, clean))| CodexRound {
                    sha: sha.to_string(),
                    clean: *clean,
                    at: Some(time::OffsetDateTime::UNIX_EPOCH + time::Duration::minutes(i as i64)),
                })
                .collect(),
            request_pending: false,
            cap_marker: false,
        }
    }

    #[test]
    fn a_round_is_requested_after_resolved_findings_on_an_older_commit() {
        let p = pr(ReviewMarks::default());
        assert_eq!(
            decide(&p, &v(&[(OLD, false)], true), 5),
            RoundAction::Request { rounds: 2 }
        );
        // Unresolved findings, a clean last round, or no round yet: nothing.
        assert_eq!(
            decide(&p, &v(&[(OLD, false)], false), 5),
            RoundAction::Nothing
        );
        assert_eq!(
            decide(&p, &v(&[(OLD, true)], true), 5),
            RoundAction::Nothing
        );
        assert_eq!(decide(&p, &v(&[], true), 5), RoundAction::Nothing);
        // With a reviewed head's patch hash stored, a rebase-only push can still carry it.
        let hashed = pr(ReviewMarks {
            diff_head: Some(OLD.into()),
            diff_hash: Some("h".into()),
            ..ReviewMarks::default()
        });
        assert_eq!(
            decide(&hashed, &v(&[(OLD, true)], true), 5),
            RoundAction::Carry
        );
        assert_eq!(
            decide(&hashed, &v(&[(OLD, false)], false), 5),
            RoundAction::Carry
        );
        // CI failing, a draft: nothing.
        let mut failing = p.clone();
        failing.ci_state = CiState::Failing;
        assert_eq!(
            decide(&failing, &v(&[(OLD, false)], true), 5),
            RoundAction::Nothing
        );
        let mut draft = v(&[(OLD, false)], true);
        draft.draft = true;
        assert_eq!(decide(&p, &draft, 5), RoundAction::Nothing);
        // Someone asked already.
        let mut asked = v(&[(OLD, false)], true);
        asked.request_pending = true;
        assert_eq!(decide(&p, &asked, 5), RoundAction::Nothing);
    }

    #[test]
    fn a_requested_or_reviewed_head_is_not_asked_again() {
        let requested = pr(ReviewMarks {
            requested_head: Some(HEAD.into()),
            ..ReviewMarks::default()
        });
        assert_eq!(
            decide(&requested, &v(&[(OLD, false)], true), 5),
            RoundAction::Nothing
        );
        // Codex reviewed the head: its patch hash is recorded once.
        let p = pr(ReviewMarks::default());
        assert_eq!(
            decide(&p, &v(&[(OLD, false), ("bbbb222", false)], true), 5),
            RoundAction::RecordDiff
        );
        let recorded = pr(ReviewMarks {
            diff_head: Some(HEAD.into()),
            ..ReviewMarks::default()
        });
        assert_eq!(
            decide(&recorded, &v(&[(OLD, false), (HEAD, false)], true), 5),
            RoundAction::Nothing
        );
        // A review carried forward to the head counts as its review.
        assert_eq!(
            decide(&recorded, &v(&[(OLD, false)], true), 5),
            RoundAction::Nothing
        );
    }

    #[test]
    fn at_the_cap_the_note_goes_out_once() {
        let p = pr(ReviewMarks {
            codex_commits: vec!["cccc".into(), "dddd".into()],
            ..ReviewMarks::default()
        });
        assert_eq!(
            decide(&p, &v(&[(OLD, false)], true), 3),
            RoundAction::Cap { rounds: 3 }
        );
        assert_eq!(
            decide(&p, &v(&[(OLD, false)], true), 4),
            RoundAction::Request { rounds: 4 }
        );
        let noted = pr(ReviewMarks {
            codex_commits: vec!["cccc".into(), "dddd".into()],
            cap_noted: true,
            ..ReviewMarks::default()
        });
        assert_eq!(
            decide(&noted, &v(&[(OLD, false)], true), 3),
            RoundAction::Nothing
        );
    }

    #[test]
    fn the_patch_hash_ignores_hunk_headers_and_file_order() {
        let file = |name: &str, patch: &str| PrFile {
            filename: name.into(),
            previous_filename: None,
            status: Some("modified".into()),
            patch: Some(patch.into()),
        };
        let a = [
            file("src/a.rs", "@@ -1,3 +1,4 @@ fn a()\n context\n-old\n+new"),
            file("src/b.rs", "@@ -9 +9 @@\n-x\n+y"),
        ];
        let rebased = [
            file("src/b.rs", "@@ -19 +19 @@\n-x\n+y"),
            file("src/a.rs", "@@ -11,3 +11,4 @@ fn a()\n context\n-old\n+new"),
        ];
        let changed = [
            file("src/a.rs", "@@ -1,3 +1,4 @@ fn a()\n context\n-old\n+newer"),
            file("src/b.rs", "@@ -9 +9 @@\n-x\n+y"),
        ];
        let hash = |fs: &[PrFile]| patch_hash(&fs.iter().map(file_digest).collect::<Vec<_>>());
        assert_eq!(hash(&a), hash(&rebased));
        assert_ne!(hash(&a), hash(&changed));
        assert!(hash(&a).is_some());
        // A binary or very large file GitHub sends no patch for: no hash at all.
        let mut binary = a.clone();
        binary[1].patch = None;
        assert_eq!(hash(&binary), None);
        // Nor does a rename without a patch: what changed is unknown.
        binary[1].status = Some("renamed".into());
        binary[1].previous_filename = Some("src/old.rs".into());
        assert_eq!(hash(&binary), None);
    }
}
