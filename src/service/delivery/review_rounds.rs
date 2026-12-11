//! The effects of Axle's review rounds (docs/delivery.md, "Review rounds"): the delivery
//! engine's `review_round` rule decides (`delivery::engine::decide::review_round`); these
//! are the guarded writes and comments it performs. Codex reviews round 1 by itself when a PR opens; every later round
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
//! A rebase-only push changes no patch: the engine hashes each head's changed files with
//! their hunk headers stripped (`file_digest`, `patch_hash`), and a head whose hash equals
//! the last reviewed head's carries that review forward (`ReviewMark::Diff`) instead,
//! whether its round was clean or had findings.
//! Without a merge token nothing is posted: the owner's agent is told to post the request
//! (one note and wake per head) and Needs you shows "Review round needed".
//!
//! Every write is a guarded store write (`Store::mark_review`) made before anything is sent,
//! so a lost race posts nothing; a request whose post fails gives its claim back.

use super::{DeliveryError, DeliveryService};
use crate::delivery::github::api::PrFile;
use crate::delivery::github::client::GithubClient;
use crate::delivery::links::RepoRef;
use crate::delivery::patch;
use crate::domain::{Task, TaskPr, WakeTrigger};
use crate::store::{ReviewMark, ReviewMarkWrite};

/// The hidden marker in Axle's `@codex review` comments.
pub const REQUEST_MARKER: &str = "<!-- axl:review-request -->";
/// The hidden marker in Axle's "review cap reached" comment: seen in the conversation, the
/// comment is not posted again.
pub const CAP_MARKER: &str = "<!-- axl:review-cap -->";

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

    /// Review round `rounds` is due on `head` of `task`'s PR `pr`, and Axle cannot ask for it
    /// itself: tells the owner's agent to post `@codex review` (a note in the thread and a
    /// wake), once per head. Axle has no write token, or (`ignored_at`) Codex left Axle's own
    /// request at that time unanswered: it answers only requests from people, not from a bot
    /// account such as Axle's GitHub App. Whether it was told now.
    pub async fn review_round_wanted(
        &self,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        rounds: i64,
        max: i64,
        ignored_at: Option<time::OffsetDateTime>,
    ) -> Result<bool, DeliveryError> {
        let Some(number) = pr.number else {
            return Ok(false);
        };
        let short = &head[..head.len().min(7)];
        let at = super::auto_complete::place(pr);
        let why = match ignored_at {
            Some(t) => format!(
                "Axle asked Codex for it at {}, and Codex did not answer: it answers \
                 `@codex review` only from people, not from a bot account such as Axle's \
                 GitHub App. Axle will not ask again on this head, so",
                t.format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_else(|_| t.to_string())
            ),
            None => "Axle has no write credential (a GitHub App or AXL_GITHUB_MERGE_TOKEN) to \
                     ask for it, so"
                .to_string(),
        };
        let note = self.system_note(
            task,
            format!("Review round needed on PR #{number}{at}"),
            format!(
                "Review round needed on PR #{number}{at} ({}): Codex's last round had findings, \
                 they are resolved, and the head `{short}` has not been reviewed (round {rounds} \
                 of {max}). {why} comment `@codex review` on the PR yourself (as the owner, \
                 not as a bot), once.",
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
