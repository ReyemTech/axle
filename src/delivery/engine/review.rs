//! The review-service seam: how a reviewer (Codex now; CodeRabbit, Copilot or a local
//! reviewer later) is asked for a round, how its rounds and findings are recognised in a
//! forge-neutral snapshot, and who it is. The rules never name a reviewer; they ask the
//! `ReviewService` they are given.

use time::OffsetDateTime;

use super::model::{Comment, Person, PrSnapshot};
use crate::delivery::github::findings::{is_codex, is_review_request, severity_badge};
use crate::domain::Severity;
use crate::service::delivery::auto_complete::receipts;
use crate::service::delivery::review_rounds::{CAP_MARKER, REQUEST_MARKER};

/// One commit a reviewer reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRound {
    /// Lowercase; a receipt may give a prefix (7 characters or more).
    pub sha: String,
    /// No findings in the round.
    pub clean: bool,
    /// When it was posted (the latest sighting); `None` when the forge did not say.
    pub at: Option<OffsetDateTime>,
}

pub trait ReviewService: Send + Sync {
    /// The stored word: `codex`.
    fn id(&self) -> &'static str;
    /// The name in a reason: `Codex`.
    fn name(&self) -> &'static str;
    /// Whether `p` is this reviewer's account.
    fn is_reviewer(&self, p: &Person) -> bool;
    /// The reviewer's rounds on the snapshot, oldest first.
    fn rounds(&self, s: &PrSnapshot) -> Vec<ReviewRound>;
    /// Whether a comment body asks this reviewer for a round.
    fn is_request(&self, body: &str) -> bool;
    /// The comment Axle posts to ask for a round.
    fn request_body(&self) -> String;
    /// Whether a comment body is Axle's "review cap reached" note.
    fn is_cap_note(&self, body: &str) -> bool;
    /// The severity of a finding this reviewer left, if `c` is one.
    fn finding(&self, c: &Comment) -> Option<Severity>;
}

/// Whether `sha` is one of `rounds` (a prefix on either side matches, any case).
pub fn reviewed(rounds: &[ReviewRound], sha: &str) -> bool {
    let sha = sha.to_ascii_lowercase();
    !sha.is_empty()
        && rounds
            .iter()
            .any(|r| !r.sha.is_empty() && (r.sha.starts_with(&sha) || sha.starts_with(&r.sha)))
}

/// How many distinct commits `rounds` and `extra` (commits known from elsewhere, such as a
/// mark) name together; a prefix of another is the same commit.
pub fn distinct_rounds(rounds: &[ReviewRound], extra: &[String]) -> usize {
    let mut seen: Vec<String> = Vec::new();
    for sha in rounds
        .iter()
        .map(|r| r.sha.clone())
        .chain(extra.iter().cloned())
    {
        let sha = sha.to_ascii_lowercase();
        if sha.is_empty() {
            continue;
        }
        match seen
            .iter_mut()
            .find(|s| s.starts_with(&sha) || sha.starts_with(s.as_str()))
        {
            Some(s) if sha.len() > s.len() => *s = sha,
            Some(_) => {}
            None => seen.push(sha),
        }
    }
    seen.len()
}

/// Codex (`chatgpt-codex-connector`): asked with `@codex review`, answers with a review on
/// the commit or a receipt in the conversation, marks findings with a P-badge.
#[derive(Debug, Clone, Copy, Default)]
pub struct Codex;

impl Codex {
    fn add(seen: &mut Vec<ReviewRound>, sha: String, clean: bool, at: Option<OffsetDateTime>) {
        match seen
            .iter_mut()
            .find(|r| r.sha.starts_with(&sha) || sha.starts_with(r.sha.as_str()))
        {
            Some(r) => {
                r.clean &= clean;
                r.at = r.at.max(at);
                if sha.len() > r.sha.len() {
                    r.sha = sha;
                }
            }
            None => seen.push(ReviewRound { sha, clean, at }),
        }
    }
}

impl ReviewService for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn name(&self) -> &'static str {
        "Codex"
    }

    fn is_reviewer(&self, p: &Person) -> bool {
        is_codex(&p.login)
    }

    /// Each Codex review on a commit (clean when it holds no comments), and each commit a
    /// bot's receipt names (clean) or its summary names (clean when it says no findings, or,
    /// when it does not say, unless a Codex review with comments is on that commit). A
    /// commit seen twice is one round, clean only if every sighting is.
    fn rounds(&self, s: &PrSnapshot) -> Vec<ReviewRound> {
        let mut seen: Vec<ReviewRound> = Vec::new();
        let codex_reviews: Vec<_> = s
            .reviews
            .items
            .iter()
            .filter(|r| self.is_reviewer(&r.reviewer))
            .collect();
        let findings_on = |sha: &str| {
            codex_reviews.iter().any(|r| {
                r.comments.is_none_or(|n| n > 0)
                    && r.head_sha.as_deref().is_some_and(|h| {
                        let h = h.to_ascii_lowercase();
                        h.starts_with(sha) || sha.starts_with(h.as_str())
                    })
            })
        };
        for r in &codex_reviews {
            if let Some(sha) = r.head_sha.as_deref().filter(|h| !h.is_empty()) {
                Self::add(
                    &mut seen,
                    sha.to_ascii_lowercase(),
                    r.comments == Some(0),
                    r.submitted_at,
                );
            }
        }
        for c in &s.conversation.comments {
            if !c.author.as_ref().is_some_and(|a| a.bot) {
                continue;
            }
            for r in receipts(&c.body) {
                let clean = !r.summary || r.findings.map_or_else(|| !findings_on(&r.sha), |f| !f);
                Self::add(&mut seen, r.sha, clean, Some(c.created_at));
            }
        }
        seen.sort_by_key(|r| r.at);
        seen
    }

    fn is_request(&self, body: &str) -> bool {
        is_review_request(body)
    }

    fn request_body(&self) -> String {
        format!("@codex review\n\n{REQUEST_MARKER}")
    }

    fn is_cap_note(&self, body: &str) -> bool {
        body.contains(CAP_MARKER)
    }

    fn finding(&self, c: &Comment) -> Option<Severity> {
        c.author
            .as_ref()
            .filter(|a| self.is_reviewer(a))
            .and_then(|_| severity_badge(&c.body))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::model::*;

    pub(crate) fn person(login: &str, bot: bool) -> Person {
        Person {
            login: login.into(),
            bot,
        }
    }

    pub(crate) fn comment(id: &str, who: Person, body: &str, at: OffsetDateTime) -> Comment {
        Comment {
            id: id.into(),
            author: Some(who),
            body: body.into(),
            created_at: at,
            url: None,
        }
    }

    pub(crate) fn review(
        who: Person,
        head: &str,
        comments: Option<i64>,
        at: OffsetDateTime,
    ) -> Review {
        Review {
            reviewer: who,
            access: Access::None,
            verdict: Verdict::Commented,
            head_sha: Some(head.into()),
            submitted_at: Some(at),
            comments,
        }
    }

    /// An open PR on `head` with passing CI and nothing else.
    pub(crate) fn snapshot(head: &str) -> PrSnapshot {
        PrSnapshot {
            repo: ForgeRepo {
                forge: ForgeKind::Github,
                host: "github.com".into(),
                path: "acme/web".into(),
            },
            change: ChangeRequest {
                number: 7,
                state: CrState::Open,
                draft: false,
                title: "Add thing".into(),
                author: Some(person("octo", false)),
                source_branch: "feat/thing".into(),
                target_branch: "main".into(),
                default_branch: Some("main".into()),
                head_sha: head.into(),
                base_sha: "base".into(),
                mergeable: Some(true),
                merge_state: MergeState::Clean,
                commits: vec![],
                commits_complete: true,
                files: vec![],
                files_complete: true,
                files_listed: false,
                patch_hash: Some("hash-1".into()),
                patch_failed_at: None,
                merge_commit_sha: None,
                merged_at: None,
                merge_method: None,
            },
            checks: Checks {
                rollup: CheckRollup::Passing,
                items: vec![],
                complete: true,
            },
            reviews: Reviews {
                items: vec![],
                complete: true,
            },
            threads: Threads {
                items: vec![],
                complete: true,
            },
            conversation: Conversation {
                comments: vec![],
                complete: true,
            },
            taken_at: datetime!(2026-12-09 12:00 UTC),
            observed_with: "env:AXL_GITHUB_TOKEN".into(),
            delivery: None,
            landing: None,
            extra: Default::default(),
            extra_errors: Default::default(),
        }
    }

    pub(crate) fn codex() -> Person {
        person("chatgpt-codex-connector[bot]", true)
    }

    #[test]
    fn codex_rounds_from_review_and_receipt() {
        let mut s = snapshot("bbbbbbbb2");
        s.reviews.items.push(review(
            codex(),
            "aaaaaaaa1",
            Some(3),
            datetime!(2026-12-09 10:00 UTC),
        ));
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            "Codex Review: Didn't find any major issues.\n\nReviewed commit: `bbbbbbbb2`",
            datetime!(2026-12-09 11:00 UTC),
        ));
        let rounds = Codex.rounds(&s);
        assert_eq!(rounds.len(), 2);
        assert_eq!(rounds[0].sha, "aaaaaaaa1");
        assert!(!rounds[0].clean);
        assert_eq!(rounds[1].sha, "bbbbbbbb2");
        assert!(rounds[1].clean);
        assert!(reviewed(&rounds, "BBBBBBBB2"));
        assert!(reviewed(&rounds, "aaaaaaaa1ffff"));
        assert!(!reviewed(&rounds, "cccc"));
    }

    #[test]
    fn codex_round_with_comments_is_not_clean() {
        let mut s = snapshot("aaaaaaaa1");
        s.reviews.items.push(review(
            codex(),
            "aaaaaaaa1",
            Some(1),
            datetime!(2026-12-09 10:00 UTC),
        ));
        // A receipt for the same commit does not make a round with findings clean.
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            "Reviewed commit: `aaaaaaa`",
            datetime!(2026-12-09 10:01 UTC),
        ));
        let rounds = Codex.rounds(&s);
        assert_eq!(rounds.len(), 1);
        assert!(!rounds[0].clean);
        assert_eq!(rounds[0].at, Some(datetime!(2026-12-09 10:01 UTC)));
        // A human's review is not a round.
        let mut t = snapshot("aaaaaaaa1");
        t.reviews.items.push(review(
            person("octo", false),
            "aaaaaaaa1",
            Some(0),
            datetime!(2026-12-09 10:00 UTC),
        ));
        assert!(Codex.rounds(&t).is_empty());
    }

    #[test]
    fn every_codex_review_is_a_round() {
        // Two Codex reviews (the reviews hold every round, not only Codex's latest): two
        // rounds, and the older one with findings stays not clean even when a summary
        // receipt names that commit without saying whether it found anything.
        let mut s = snapshot("bbbbbbbb2");
        s.reviews.items.push(review(
            codex(),
            "aaaaaaaa1",
            Some(2),
            datetime!(2026-12-09 10:00 UTC),
        ));
        s.reviews.items.push(review(
            codex(),
            "bbbbbbbb2",
            Some(0),
            datetime!(2026-12-09 11:00 UTC),
        ));
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            "Codex summary\n\n<!-- codex-review-state:v1 {\"code_review\": {\"status\": \"completed\", \"commit_sha\": \"aaaaaaaa1\"}} -->",
            datetime!(2026-12-09 10:01 UTC),
        ));
        let rounds = Codex.rounds(&s);
        assert_eq!(rounds.len(), 2, "{rounds:?}");
        assert_eq!(distinct_rounds(&rounds, &[]), 2);
        assert_eq!(rounds[0].sha, "aaaaaaaa1");
        assert!(!rounds[0].clean, "the old round had findings");
        assert!(rounds[1].clean);
    }

    #[test]
    fn distinct_rounds_folds_prefixes() {
        let rounds = vec![ReviewRound {
            sha: "aaaaaaa".into(),
            clean: true,
            at: None,
        }];
        assert_eq!(
            distinct_rounds(&rounds, &["aaaaaaaa1".into(), "bbbbbbb".into()]),
            2
        );
    }

    #[test]
    fn codex_request_and_cap_markers() {
        assert!(Codex.is_request("@codex review"));
        assert!(Codex.is_request(&Codex.request_body()));
        assert!(!Codex.is_request("please run @codex review later"));
        assert!(Codex.request_body().contains(REQUEST_MARKER));
        assert!(Codex.is_cap_note(&format!("Review cap reached\n\n{CAP_MARKER}")));
        assert!(!Codex.is_cap_note("Review cap reached"));
        assert_eq!((Codex.id(), Codex.name()), ("codex", "Codex"));
    }

    #[test]
    fn codex_finding_needs_codex_and_badge() {
        let at = datetime!(2026-12-09 10:00 UTC);
        let badge = "**![P1 Badge](https://img.shields.io/badge/P1-orange?style=flat)** Fix it";
        assert_eq!(
            Codex.finding(&comment("t1", codex(), badge, at)),
            Some(Severity::P1)
        );
        assert_eq!(
            Codex.finding(&comment("t2", person("octo", false), badge, at)),
            None
        );
        assert_eq!(Codex.finding(&comment("t3", codex(), "nit", at)), None);
    }
}
