//! The effects of Axle's review rounds (docs/delivery.md, "Review rounds"): the delivery
//! engine's `review_round` rule decides (`delivery::engine::decide::review_round`); these
//! are the guarded writes and comments it performs. Codex reviews round 1 by itself when a
//! PR opens; every later round needs a request comment (`review.request_message`,
//! `@codex review` by default, with Axle's attribution line and `REQUEST_MARKER` under it),
//! which Axle posts with the write credential, or the owner's own token under
//! `review.request_as = pat`, once:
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
//! With `review.request_as = none`, review rounds are not requested or handed back to an
//! agent. Review observation and the auto-complete clean-review gate still run.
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
use crate::delivery::github::client::{GithubClient, Poster};
use crate::delivery::github::credentials::ReviewContext;
use crate::delivery::links::RepoRef;
use crate::delivery::patch;
use crate::domain::{Task, TaskPr, WakeTrigger};
use crate::store::{ReviewMark, ReviewMarkWrite};

/// The hidden marker in Axle's review requests: how a request is recognised as Axle's,
/// whatever `review.request_message` says.
pub const REQUEST_MARKER: &str = "<!-- axl:review-request -->";
/// The hidden marker in Axle's "review cap reached" comment: seen in the conversation, the
/// comment is not posted again.
pub const CAP_MARKER: &str = "<!-- axl:review-cap -->";

/// What Axle asks of every requested round after the first, under its attribution line,
/// whatever `review.request_message` says.
pub const INCREMENTAL_GUIDANCE: &str = "Review only the changes since your last reviewed \
     head. Skip nits and pre-existing issues, and do not reopen resolved threads.";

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

/// The round a request asks for: `round` of `review.max_rounds`, or with `counted: false` a
/// re-check after a round without valid blocking findings, which does not count (`round` is
/// then the rounds used so far). A bare number is a counted round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundAsk {
    pub round: i64,
    pub counted: bool,
}

impl From<i64> for RoundAsk {
    fn from(round: i64) -> Self {
        Self {
            round,
            counted: true,
        }
    }
}

impl RoundAsk {
    /// "round 2 of 5", or "re-check (not counted; 1 of 5 rounds used)".
    pub fn label(self, max: i64) -> String {
        if self.counted {
            format!("round {} of {max}", self.round)
        } else {
            format!(
                "re-check (not counted; {} of {max} rounds used)",
                self.round
            )
        }
    }
}

/// The comment asking for review round `round` of `max` on `head` (or a re-check,
/// `RoundAsk::label`): the owner's `message`, then Axle's attribution line naming `owner`,
/// `INCREMENTAL_GUIDANCE` (after round 1), `note` (why it was not posted as asked) when there
/// is one, and `REQUEST_MARKER`.
pub fn request_body(
    message: &str,
    owner: &str,
    round: impl Into<RoundAsk>,
    max: i64,
    head: &str,
    note: Option<&str>,
) -> String {
    let round = round.into();
    let short = &head[..head.len().min(7)];
    let mut body = format!(
        "{}\n\n_Requested by Axle on behalf of {owner}, {}, head `{short}`_",
        message.trim(),
        round.label(max)
    );
    // Round 1 has no earlier round to build on: it reviews the whole PR.
    if round.round > 1 || !round.counted {
        body.push_str(&format!("\n_{INCREMENTAL_GUIDANCE}_"));
    }
    if let Some(note) = note {
        body.push_str(&format!("\n_{note}_"));
    }
    body.push_str(&format!("\n{REQUEST_MARKER}"));
    body
}

/// The head an Axle request comment names (`request_body`'s attribution line, "head
/// `abc1234`"), lowercase: a prefix of the commit it asked for. `None` for a comment without
/// `REQUEST_MARKER` (a manual request names no head) or whose attribution line names none.
pub fn request_head(body: &str) -> Option<String> {
    if !body.contains(REQUEST_MARKER) {
        return None;
    }
    body.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("_Requested by Axle"))
        .find_map(|l| {
            let rest = &l[l.rfind("head `")? + "head `".len()..];
            let sha = &rest[..rest.find('`')?];
            (sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| sha.to_ascii_lowercase())
        })
}

/// The round an Axle request comment asked for (`request_body`'s attribution line, "round
/// N of M"). `None` for a comment without `REQUEST_MARKER` or whose attribution line names
/// no round.
pub fn request_round(body: &str) -> Option<i64> {
    if !body.contains(REQUEST_MARKER) {
        return None;
    }
    body.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("_Requested by Axle"))
        .find_map(|l| {
            let rest = &l[l.find(", round ")? + ", round ".len()..];
            rest[..rest.find(' ')?].parse().ok()
        })
}

/// Whether `e`, from a post with the owner's token, is a definitive refusal of that token
/// (no access to the repo, not accepted, or no longer resolvable), so the App should post.
fn refuses_token(e: &crate::delivery::github::client::GhError) -> bool {
    use crate::delivery::github::client::GhError;
    matches!(
        e,
        GhError::NotFound | GhError::Unauthorized | GhError::NoToken | GhError::Credential(_)
    )
}

/// What `request_round` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requested {
    /// The comment was posted.
    Posted,
    /// The comment was posted with the write credential (the GitHub App) although
    /// `review.request_as` is `pat`: no usable token of the owner's. Why, in words.
    PostedWithApp(String),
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
    /// Claims `head` of `task`'s PR `pr` for review round `rounds`, then posts the request
    /// (`post_request`). A lost claim sends nothing; a failed post gives the claim back, so a
    /// later cycle tries again.
    pub async fn request_round(
        &self,
        client: &GithubClient,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        round: impl Into<RoundAsk>,
    ) -> Result<Requested, DeliveryError> {
        let round = round.into();
        let rounds = round.round;
        if crate::service::settings::effective_or_defaults(&*self.store, Some(task.project_id))
            .await
            .review_request_as()
            == "none"
        {
            return Ok(Requested::Lost);
        }
        let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
            return Ok(Requested::Lost);
        };
        let claim = ReviewMarkWrite {
            at: self.clock.now(),
            task: task.id,
            repo: pr.repo.clone(),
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
        let posted = self
            .post_request(client, task, &repo, number, head, round)
            .await;
        if let Requested::Failed(_) = &posted {
            self.store
                .mark_review(&ReviewMarkWrite {
                    at: self.clock.now(),
                    task: task.id,
                    repo: pr.repo.clone(),
                    number,
                    mark: ReviewMark::Unrequest {
                        head: head.to_string(),
                        rounds: pr.review_rounds,
                    },
                    note: None,
                })
                .await?;
        }
        Ok(posted)
    }

    /// `request_round` for the replacement of an unanswered request on `head`: claims
    /// `head` again (`ReviewMark::Rerequest`), then posts. A failed post leaves the earlier
    /// request's mark, and its open review round, as they were; a posted one opens its round
    /// (`ReviewMark::Rerequested`).
    pub async fn rerequest_round(
        &self,
        client: &GithubClient,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        round: impl Into<RoundAsk>,
    ) -> Result<Requested, DeliveryError> {
        let round = round.into();
        let rounds = round.round;
        if crate::service::settings::effective_or_defaults(&*self.store, Some(task.project_id))
            .await
            .review_request_as()
            == "none"
        {
            return Ok(Requested::Lost);
        }
        let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
            return Ok(Requested::Lost);
        };
        let claim = ReviewMarkWrite {
            at: self.clock.now(),
            task: task.id,
            repo: pr.repo.clone(),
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
        let posted = self
            .post_request(client, task, &repo, number, head, round)
            .await;
        if matches!(posted, Requested::Posted | Requested::PostedWithApp(_)) {
            // Only the timeline's round: a failed write must not turn the post into an error.
            let opened = ReviewMarkWrite {
                at: self.clock.now(),
                mark: ReviewMark::Rerequested {
                    head: head.to_string(),
                    rounds,
                },
                ..claim
            };
            if let Err(e) = self.store.mark_review(&opened).await {
                eprintln!("axl: review round span for PR #{number} of {repo}: {e}");
            }
        }
        Ok(posted)
    }

    /// Posts the request for round `rounds` on `head` of PR `number`, as the project's
    /// settings say: `review.request_message` with the attribution line, posted with the
    /// owner's own token under `review.request_as = pat` (when there is none, or it cannot be
    /// used, with the write credential and a note saying so in the comment and the log), else
    /// with the write credential. Settings that cannot be read: the defaults.
    async fn post_request(
        &self,
        client: &GithubClient,
        task: &Task,
        repo: &RepoRef,
        number: i64,
        head: &str,
        round: RoundAsk,
    ) -> Requested {
        let settings =
            crate::service::settings::effective_or_defaults(&*self.store, Some(task.project_id))
                .await;
        if settings.review_request_as() == "none" {
            return Requested::Lost;
        }
        let ctx = ReviewContext::of(task);
        let (poster, fallback) = if settings.review_request_as() == "pat" {
            match client.pat_source(repo, &ctx).await {
                Ok(Some(_)) => (Poster::Pat(ctx), None),
                Ok(None) => (
                    Poster::Write,
                    Some("no token of yours is stored (a merge token or AXL_GITHUB_MERGE_TOKEN)"),
                ),
                Err(e) => {
                    eprintln!(
                        "axl: github: review.request_as is pat, but the token cannot be used \
                         on PR #{number} of {repo}: {e}"
                    );
                    (
                        Poster::Write,
                        Some("your token cannot be used (the server log says why)"),
                    )
                }
            }
        } else {
            (Poster::Write, None)
        };
        let note = fallback
            .map(|why| format!("Posted with the GitHub App: review.request_as is pat, but {why}."));
        if let Some(note) = &note {
            eprintln!("axl: github: PR #{number} of {repo}: {note}");
        }
        // A token whose login is unknown is not the repo owner's (an organisation, say).
        let owner = match client.pat_login(&ctx).await {
            Some(login) => login,
            None if matches!(client.pat_source(repo, &ctx).await, Ok(Some(_))) => {
                "the merge token's account".to_string()
            }
            None => repo.owner.clone(),
        };
        let message = settings.review_request_message();
        let max = settings.review_max_rounds();
        let body = request_body(&message, &owner, round, max, head, note.as_deref());
        match client.post_comment_as(repo, number, &body, poster).await {
            Ok(()) => match note {
                Some(note) => Requested::PostedWithApp(note),
                None => Requested::Posted,
            },
            // GitHub refused the owner's token on this repo (no access, or not accepted):
            // the App posts instead, as when there is no token, and the log says why.
            Err(e) if matches!(poster, Poster::Pat(_)) && refuses_token(&e) => {
                eprintln!(
                    "axl: github: review.request_as is pat, but GitHub refused the token on \
                     PR #{number} of {repo}: {e}; posting with the GitHub App"
                );
                let note = "Posted with the GitHub App: review.request_as is pat, but GitHub \
                            refused your token on this repository (the server log says why)."
                    .to_string();
                let body = request_body(&message, &owner, round, max, head, Some(&note));
                match client
                    .post_comment_as(repo, number, &body, Poster::Write)
                    .await
                {
                    Ok(()) => Requested::PostedWithApp(note),
                    Err(e) => Requested::Failed(e),
                }
            }
            Err(e) => Requested::Failed(e),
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
                at: self.clock.now(),
                task: task.id,
                repo: pr.repo.clone(),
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
            match self
                .post_review_cap(client, task, pr, rounds, max, None)
                .await?
            {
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

    /// `note_review_cap`, saying what happened. `reviews`: the re-check ceiling
    /// (`domain::review_ceiling`) was reached at that many reviews, under the cap.
    pub async fn post_review_cap(
        &self,
        client: Option<&GithubClient>,
        task: &Task,
        pr: &TaskPr,
        rounds: i64,
        max: i64,
        reviews: Option<i64>,
    ) -> Result<CapNote, DeliveryError> {
        let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
            return Ok(CapNote::Already);
        };
        let marked = self
            .store
            .mark_review(&ReviewMarkWrite {
                at: self.clock.now(),
                task: task.id,
                repo: pr.repo.clone(),
                number,
                mark: ReviewMark::CapNoted,
                note: None,
            })
            .await?;
        if !marked {
            return Ok(CapNote::Already);
        }
        if let Some(client) = client {
            let what = match reviews {
                Some(n) => format!(
                    "Review re-check ceiling reached ({n} reviews, {rounds} of {max} counted rounds)"
                ),
                None => format!("Review cap reached ({rounds} of {max} rounds)"),
            };
            let body = format!(
                "{what}: Axle stops requesting reviews; the owner decides.\n\n{CAP_MARKER}"
            );
            if let Err(e) = client.post_comment(&repo, number, &body).await {
                self.store
                    .mark_review(&ReviewMarkWrite {
                        at: self.clock.now(),
                        task: task.id,
                        repo: pr.repo.clone(),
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
    /// itself: tells the owner's agent to post the request (`review.request_message`) itself
    /// (a note in the thread and a wake), once per head. Axle has no write token, or
    /// (`ignored_at`) the reviewer left Axle's own request at that time unanswered: it answers only requests from people, not from a bot
    /// account such as Axle's GitHub App. Whether it was told now.
    pub async fn review_round_wanted(
        &self,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        round: impl Into<RoundAsk>,
        max: i64,
        ignored_at: Option<time::OffsetDateTime>,
    ) -> Result<bool, DeliveryError> {
        let round = round.into();
        let Some(number) = pr.number else {
            return Ok(false);
        };
        let short = &head[..head.len().min(7)];
        let settings =
            crate::service::settings::effective_or_defaults(&*self.store, Some(task.project_id))
                .await;
        if settings.review_request_as() == "none" {
            return Ok(false);
        }
        let message = settings.review_request_message();
        let at = super::auto_complete::place(pr);
        // Round 1 reviews the whole PR (`request_body`).
        let incremental = if round.round > 1 || !round.counted {
            format!(", with this line under it: {INCREMENTAL_GUIDANCE}")
        } else {
            String::new()
        };
        let why = match ignored_at {
            Some(t) => format!(
                "Axle asked the reviewer for it at {}, and it did not answer: some review bots, \
                 Codex among them, answer only requests from people, not from a bot account \
                 such as Axle's GitHub App (set review.request_as to pat so Axle posts with \
                 your own token). Axle will not ask again on this head, so",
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
                "Review round needed on PR #{number}{at} ({}): {}, and the head `{short}` has \
                 not been reviewed ({}). {why} comment `{message}` on the PR yourself (as \
                 the owner, not as a bot), once{incremental}.",
                pr.url,
                if round.counted {
                    "the reviewer's last round had findings, they are resolved"
                } else {
                    "the reviewer's last round had no valid blocking findings"
                },
                round.label(max)
            ),
            true,
        );
        let told = self
            .store
            .mark_review(&ReviewMarkWrite {
                at: self.clock.now(),
                task: task.id,
                repo: pr.repo.clone(),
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
    fn a_request_names_its_head() {
        let head = "9E3D72Dabcdef0123456789abcdef0123456789";
        let body = request_body("@codex review", "mario", 3, 5, head, None);
        assert_eq!(request_head(&body).as_deref(), Some("9e3d72d"));
        // Every request asks for an incremental round, whatever the owner's message says.
        assert!(body.starts_with("@codex review\n\n_Requested by Axle"));
        assert!(body.contains(&format!("\n_{INCREMENTAL_GUIDANCE}_\n")));
        // Round 1 reviews the whole PR: no incremental line.
        let first = request_body("@codex review", "mario", 1, 5, head, None);
        assert!(!first.contains(INCREMENTAL_GUIDANCE));
        let noted = request_body(
            "@codex review",
            "mario",
            2,
            5,
            head,
            Some("posted as the App"),
        );
        assert_eq!(request_head(&noted).as_deref(), Some("9e3d72d"));
        assert_eq!(request_round(&body), Some(3));
        assert_eq!(request_round(&noted), Some(2));
        assert_eq!(request_round("@codex review"), None);
        // A manual request, or a marker without an attribution line, names no head.
        assert_eq!(request_head("@codex review"), None);
        assert_eq!(
            request_head(&format!("@codex review\n{REQUEST_MARKER}")),
            None
        );
        // An attribution line without the marker is not Axle's.
        assert_eq!(
            request_head("_Requested by Axle on behalf of x, round 2 of 3, head `abcdef1`_"),
            None
        );
    }

    #[test]
    fn the_patch_hash_ignores_hunk_headers_and_file_order() {
        let file = |name: &str, patch: &str| PrFile {
            filename: name.into(),
            previous_filename: None,
            status: Some("modified".into()),
            patch: Some(patch.into()),
            additions: 0,
            deletions: 0,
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
