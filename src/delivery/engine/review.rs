//! The review-service seam: how a reviewer (Codex now; CodeRabbit, Copilot or a local
//! reviewer later) is asked for a round, how its rounds and findings are recognised in a
//! forge-neutral snapshot, and who it is. The rules never name a reviewer; they ask the
//! `ReviewService` they are given.

use time::OffsetDateTime;

use super::model::{COMMENT_BODY_MAX, Comment, Person, PrSnapshot, ReplyMarks};
use crate::delivery::github::findings::{ReviewerConfig, severity_badge};
use crate::domain::Severity;
use crate::service::delivery::auto_complete::receipts;
use crate::service::delivery::review_rounds::{CAP_MARKER, REQUEST_MARKER};

/// Hidden marker on replies authored through Axle.
pub const AXLE_REVIEW_REPLY_MARKER: &str = "<!-- axl:review-thread-reply -->";

/// The marker is third-party text once posted to GitHub. Require the bot author and Axle's
/// terminal attribution too, so a reviewer quoting the marker cannot suppress a finding.
fn is_axle_reply(comment: &Comment) -> bool {
    comment.author.as_ref().is_some_and(|author| author.bot) && reply_marks(comment).axle
}

/// Whether a reply's whole `body` ends in Axle's terminal attribution: a `— <author> ·
/// axl-<8 hex>` line, then `AXLE_REVIEW_REPLY_MARKER` (`review_thread_reply`).
pub fn axle_attributed(body: &str) -> bool {
    let suffix = format!("\n{AXLE_REVIEW_REPLY_MARKER}");
    let Some(body) = body.strip_suffix(&suffix) else {
        return false;
    };
    let Some(footer) = body.lines().last() else {
        return false;
    };
    let Some((author, task)) = footer.rsplit_once(" · axl-") else {
        return false;
    };
    author.starts_with("— ") && task.len() == 8 && task.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The review marks of a reply's whole `body` (`Comment::reply`).
pub fn read_reply_marks(body: &str) -> ReplyMarks {
    ReplyMarks {
        verdict: reply_verdict(body).map(str::to_string),
        axle: axle_attributed(body),
    }
}

/// `c`'s review marks: as read from its whole body (`Comment::reply`), else from the kept
/// body. A kept body at the cut may be a prefix, so its end is no attribution.
fn reply_marks(c: &Comment) -> ReplyMarks {
    c.reply.clone().unwrap_or_else(|| ReplyMarks {
        verdict: reply_verdict(&c.body).map(str::to_string),
        axle: c.body.chars().count() < COMMENT_BODY_MAX && axle_attributed(&c.body),
    })
}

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
    /// The name in a reason: `Codex`, or the configured reviewer's login.
    fn name(&self) -> String;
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
    /// When `c` is this reviewer's reply that is no review (a setup message, a usage or rate
    /// limit, an error: `non_review_line`), its first line, short enough for a reason.
    fn non_review_reply(&self, c: &Comment) -> Option<String> {
        if is_axle_reply(c) {
            return None;
        }
        c.author
            .as_ref()
            .filter(|a| a.bot && self.is_reviewer(a))
            .and_then(|_| non_review_line(&c.body))
    }
    /// This reviewer under one project's review settings (`review.reviewer_login`,
    /// `review.request_message`); `None` keeps it as it is (the default).
    fn configured(&self, _cfg: &ReviewerConfig) -> Option<Box<dyn ReviewService>> {
        None
    }
}

/// Words in a review bot's reply that say it did not review: it wants setting up, it hit a
/// usage or rate limit, or it failed. Matched without case.
pub const NON_REVIEW_PHRASES: &[&str] = &[
    "create an environment",
    "set up an environment",
    "to use codex here",
    "usage limit",
    "rate limit",
    "limit reached",
    "reached your",
    "something went wrong",
    "an error occurred",
    "encountered an error",
    "unexpected error",
    "try again later",
    "unable to review",
    "could not review",
    "couldn't review",
    "cannot review",
    "can't review",
];

/// The most characters of a reply's first line a reason quotes.
const REPLY_LINE_MAX: usize = 80;

/// When a review bot's comment `body` says it did not review (`NON_REVIEW_PHRASES`) and is
/// neither a receipt nor a summary of a round, its first non-empty line with Markdown links
/// reduced to their text, cut at `REPLY_LINE_MAX` characters. The one place a non-review
/// reply is recognised.
pub fn non_review_line(body: &str) -> Option<String> {
    if !receipts(body).is_empty()
        || body.contains("Reviewed commit:")
        || body.contains("codex-review-state")
    {
        return None;
    }
    let lower = body.to_lowercase();
    if !NON_REVIEW_PHRASES.iter().any(|p| lower.contains(p)) {
        return None;
    }
    let line = body.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = link_text(line);
    let line = line.trim();
    Some(if line.chars().count() > REPLY_LINE_MAX {
        let cut: String = line.chars().take(REPLY_LINE_MAX - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        line.to_string()
    })
}

/// `line` with each Markdown link `[text](url)` reduced to `text`.
fn link_text(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        match after.find("](").and_then(|close| {
            after[close + 2..]
                .find(')')
                .map(|end| (close, close + 2 + end))
        }) {
            Some((close, end)) => {
                out.push_str(&rest[..open]);
                out.push_str(&after[..close]);
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    out.push_str(rest);
    out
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

/// The verdicts `pr_thread_reply` takes: the finding was wrong, or no longer applied.
pub const VERDICTS: &[&str] = &["invalid", "stale"];

/// The hidden marker a reply carries for `verdict` (one of `VERDICTS`).
pub fn verdict_marker(verdict: &str) -> String {
    format!("<!-- axl:verdict={verdict} -->")
}

/// The verdict a reply's `body` carries (`verdict_marker`), if any.
pub fn reply_verdict(body: &str) -> Option<&'static str> {
    VERDICTS
        .iter()
        .copied()
        .find(|v| body.contains(&verdict_marker(v)))
}

/// How long after a review's submitted time GitHub may stamp its inline comments (seen: 1s
/// later on Codex reviews).
const FINDING_SLACK: time::Duration = time::Duration::minutes(2);

/// The round of `rounds` a thread opened at `t` belongs to: the newest round at or before
/// `t` when `t` is within `FINDING_SLACK` of it (GitHub stamps a review's comments with it or
/// just after), else the first round after `t` (a comment drafted before its review was
/// submitted). Each thread has at most one round, so the slack never takes a later round's
/// own findings. Rounds without a time get none.
fn round_of(rounds: &[ReviewRound], t: OffsetDateTime) -> Option<usize> {
    let timed = || {
        rounds
            .iter()
            .enumerate()
            .filter_map(|(i, r)| Some((i, r.at?)))
    };
    timed()
        .filter(|(_, at)| *at <= t)
        .max_by_key(|(_, at)| *at)
        .filter(|(_, at)| t - *at <= FINDING_SLACK)
        .or_else(|| timed().filter(|(_, at)| *at > t).min_by_key(|(_, at)| *at))
        .map(|(i, _)| i)
}

/// For each of `rounds` (oldest first), whether it left valid blocking findings: it was not
/// clean, and a thread the reviewer opened in it (`round_of`) has a finding at or above
/// `cutoff` that is not rejected: a reply carries a trusted marker (`reply_verdict` of its
/// whole body, `reply_marks`, in a reply Axle posted, or one by the PR's author: the agent replying as the owner; anyone
/// else could copy the marker) and the reviewer has not replied after the latest one. Only
/// the thread's latest 20 replies are read (`Thread::replies`); a marker older than those is
/// lost and the finding blocks. A round whose time or threads are unknown (no time, not every thread read) is
/// blocking: unknown data counts.
pub fn blocking_rounds(
    rounds: &[ReviewRound],
    s: &PrSnapshot,
    reviewer: &dyn ReviewService,
    cutoff: Severity,
) -> Vec<bool> {
    let mut blocking: Vec<bool> = rounds
        .iter()
        .map(|r| !r.clean && (r.at.is_none() || !s.threads.complete))
        .collect();
    for t in &s.threads.items {
        let Some(first) = &t.first else { continue };
        if !reviewer
            .finding(first)
            .is_some_and(|sev| sev.blocks(cutoff))
        {
            continue;
        }
        // An older snapshot has no `replies`, only `last`.
        let replies = if t.replies.is_empty() {
            t.last.as_slice()
        } else {
            &t.replies
        };
        let marker = replies.iter().rposition(|l| {
            let trusted = is_axle_reply(l)
                || l.author.as_ref().is_some_and(|a| {
                    !reviewer.is_reviewer(a)
                        && s.change.author.as_ref().is_some_and(|o| o.login == a.login)
                });
            trusted && reply_marks(l).verdict.is_some()
        });
        // Only the reviewer answering the rejection reopens the finding.
        let rejected = marker.is_some_and(|i| {
            !replies[i + 1..]
                .iter()
                .any(|l| l.author.as_ref().is_some_and(|a| reviewer.is_reviewer(a)))
        });
        if rejected {
            continue;
        }
        if let Some(i) = round_of(rounds, first.created_at)
            && !rounds[i].clean
        {
            blocking[i] = true;
        }
    }
    blocking
}

/// How many of `rounds` were re-checks: a round after one that was not blocking
/// (`blocking_rounds`) does not count toward `review.max_rounds`.
pub fn rechecks(blocking: &[bool]) -> usize {
    blocking.windows(2).filter(|w| !w[0]).count()
}

/// A review bot on GitHub as `cfg` names it: its account's reviews and receipts are its
/// rounds, a request is Axle's marker or its request words, a finding is its comment with a
/// P-badge. Codex by default (`ReviewerConfig::default`).
#[derive(Debug, Clone, Default)]
pub struct Reviewer {
    pub cfg: ReviewerConfig,
}

/// Codex (`chatgpt-codex-connector`): asked with `@codex review`, answers with a review on
/// the commit or a receipt in the conversation, marks findings with a P-badge. A project's
/// review settings make it a `Reviewer` (`configured`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Codex;

fn add_round(seen: &mut Vec<ReviewRound>, sha: String, clean: bool, at: Option<OffsetDateTime>) {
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

impl ReviewService for Reviewer {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn name(&self) -> String {
        if self
            .cfg
            .is_reviewer(crate::settings::DEFAULT_REVIEWER_LOGIN)
        {
            "Codex".into()
        } else {
            let l = self.cfg.login.trim();
            l.strip_suffix("[bot]").unwrap_or(l).to_string()
        }
    }

    fn is_reviewer(&self, p: &Person) -> bool {
        self.cfg.is_reviewer(&p.login)
    }

    /// Each of the reviewer's reviews on a commit (clean when it holds no comments), and each
    /// commit its receipt names (clean) or its summary names (clean when it says no
    /// findings, or, when it does not say, unless its review with comments is on that
    /// commit). A commit seen twice is one round, clean only if every sighting is.
    fn rounds(&self, s: &PrSnapshot) -> Vec<ReviewRound> {
        let mut seen: Vec<ReviewRound> = Vec::new();
        let own_reviews: Vec<_> = s
            .reviews
            .items
            .iter()
            .filter(|r| self.is_reviewer(&r.reviewer))
            .collect();
        let findings_on = |sha: &str| {
            own_reviews.iter().any(|r| {
                r.comments.is_none_or(|n| n > 0)
                    && r.head_sha.as_deref().is_some_and(|h| {
                        let h = h.to_ascii_lowercase();
                        h.starts_with(sha) || sha.starts_with(h.as_str())
                    })
            })
        };
        for r in &own_reviews {
            if let Some(sha) = r.head_sha.as_deref().filter(|h| !h.is_empty()) {
                add_round(
                    &mut seen,
                    sha.to_ascii_lowercase(),
                    r.comments == Some(0),
                    r.submitted_at,
                );
            }
        }
        for c in &s.conversation.comments {
            if !c
                .author
                .as_ref()
                .is_some_and(|a| a.bot && self.is_reviewer(a))
            {
                continue;
            }
            if is_axle_reply(c) {
                continue;
            }
            for r in receipts(&c.body) {
                let clean = !r.summary || r.findings.map_or_else(|| !findings_on(&r.sha), |f| !f);
                add_round(&mut seen, r.sha, clean, Some(c.created_at));
            }
        }
        seen.sort_by_key(|r| r.at);
        seen
    }

    fn is_request(&self, body: &str) -> bool {
        self.cfg.is_request(body)
    }

    fn request_body(&self) -> String {
        format!("{}\n\n{REQUEST_MARKER}", self.cfg.message.trim())
    }

    fn is_cap_note(&self, body: &str) -> bool {
        body.contains(CAP_MARKER)
    }

    fn finding(&self, c: &Comment) -> Option<Severity> {
        if is_axle_reply(c) {
            return None;
        }
        c.author
            .as_ref()
            .filter(|a| self.is_reviewer(a))
            .and_then(|_| severity_badge(&c.body))
    }

    fn configured(&self, cfg: &ReviewerConfig) -> Option<Box<dyn ReviewService>> {
        Some(Box::new(Reviewer { cfg: cfg.clone() }))
    }
}

/// `Codex` is the default `Reviewer`.
fn codex() -> &'static Reviewer {
    static CODEX: std::sync::OnceLock<Reviewer> = std::sync::OnceLock::new();
    CODEX.get_or_init(Reviewer::default)
}

impl ReviewService for Codex {
    fn id(&self) -> &'static str {
        codex().id()
    }

    fn name(&self) -> String {
        codex().name()
    }

    fn is_reviewer(&self, p: &Person) -> bool {
        codex().is_reviewer(p)
    }

    fn rounds(&self, s: &PrSnapshot) -> Vec<ReviewRound> {
        codex().rounds(s)
    }

    fn is_request(&self, body: &str) -> bool {
        codex().is_request(body)
    }

    fn request_body(&self) -> String {
        codex().request_body()
    }

    fn is_cap_note(&self, body: &str) -> bool {
        codex().is_cap_note(body)
    }

    fn finding(&self, c: &Comment) -> Option<Severity> {
        if is_axle_reply(c) {
            return None;
        }
        codex().finding(c)
    }

    fn non_review_reply(&self, c: &Comment) -> Option<String> {
        codex().non_review_reply(c)
    }

    fn configured(&self, cfg: &ReviewerConfig) -> Option<Box<dyn ReviewService>> {
        codex().configured(cfg)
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
            reply: None,
        }
    }

    pub(crate) fn review(
        who: Person,
        head: &str,
        comments: Option<i64>,
        at: OffsetDateTime,
    ) -> Review {
        Review {
            id: None,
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
            fresh: Default::default(),
            stale: Default::default(),
            patches: Vec::new(),
            patched_at: None,
            repo: ForgeRepo {
                forge: ForgeKind::Github,
                host: "github.com".into(),
                path: "acme/web".into(),
            },
            change: ChangeRequest {
                updated_at: None,
                number: 7,
                state: CrState::Open,
                draft: false,
                title: "Add thing".into(),
                body: None,
                author: Some(person("octo", false)),
                source_branch: "feat/thing".into(),
                cross_repository: Some(false),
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
                hunks: None,
                merge_hunks: None,
                merge_base_hunks: None,
                patch_hash: Some("hash-1".into()),
                patch_failed_at: None,
                merge_commit_sha: None,
                merged_at: None,
                merge_method: None,
                opened_at: None,
                ready_at: None,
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
            read_started_at: None,
            observed_with: "env:AXL_GITHUB_TOKEN".into(),
            delivery: None,
            landing: None,
            extra: Default::default(),
            extra_errors: Default::default(),
            merge_queue: None,
            main: None,
            stack: None,
        }
    }

    pub(crate) fn codex() -> Person {
        person("chatgpt-codex-connector[bot]", true)
    }

    #[test]
    fn reply_verdict_reads_the_marker() {
        assert_eq!(verdict_marker("invalid"), "<!-- axl:verdict=invalid -->");
        assert_eq!(
            reply_verdict("Not a bug: the lock is held.\n\n<!-- axl:verdict=invalid -->"),
            Some("invalid")
        );
        assert_eq!(reply_verdict("<!-- axl:verdict=stale -->"), Some("stale"));
        assert_eq!(reply_verdict("<!-- axl:verdict=bogus -->"), None);
        assert_eq!(reply_verdict("fixed in abc1234"), None);
    }

    fn finding_thread(sev: &str, at: OffsetDateTime, last: Option<Comment>) -> Thread {
        Thread {
            resolved: true,
            outdated: false,
            path: None,
            line: None,
            side: None,
            first: Some(comment(
                "f",
                codex(),
                &format!("![{sev} Badge](https://img.shields.io/badge/{sev}-orange) fix"),
                at,
            )),
            number: None,
            repliers: Vec::new(),
            last,
            replies: Vec::new(),
        }
    }

    #[test]
    fn rounds_whose_findings_were_all_rejected_are_not_blocking() {
        let t1 = datetime!(2026-12-09 10:00 UTC);
        let t2 = datetime!(2026-12-09 11:00 UTC);
        let mut s = snapshot("cccccccc3");
        s.reviews
            .items
            .push(review(codex(), "aaaaaaaa1", Some(1), t1));
        s.reviews
            .items
            .push(review(codex(), "bbbbbbbb2", Some(2), t2));
        let reject = |v: &str| {
            Some(comment(
                "r",
                person("octo", false),
                &format!("Wrong.\n\n{}", verdict_marker(v)),
                t2 + time::Duration::minutes(5),
            ))
        };
        // Round 1: a P1 (its comment a second after the review, as GitHub stamps them).
        s.threads
            .items
            .push(finding_thread("P1", t1 + time::Duration::seconds(1), None));
        // Round 2: two P1s, both rejected.
        s.threads
            .items
            .push(finding_thread("P1", t2, reject("invalid")));
        s.threads.items.push(finding_thread(
            "P1",
            t2 - time::Duration::seconds(3),
            reject("stale"),
        ));
        let rounds = Codex.rounds(&s);
        let blocking = blocking_rounds(&rounds, &s, &Codex, Severity::P2);
        assert_eq!(blocking, [true, false]);
        // A third round after round 2 would be a re-check; so far none was.
        assert_eq!(rechecks(&blocking), 0);
        assert_eq!(rechecks(&[true, false, true, false, false]), 2);
        // Neither is a stranger's copy of the marker, nor the reviewer's own.
        s.threads.items[1].last.as_mut().unwrap().author = Some(person("mallory", false));
        assert_eq!(
            blocking_rounds(&rounds, &s, &Codex, Severity::P2),
            [true, true]
        );
        s.threads.items[1].last.as_mut().unwrap().author = Some(codex());
        assert_eq!(
            blocking_rounds(&rounds, &s, &Codex, Severity::P2),
            [true, true]
        );
        // Axle's own attributed reply (the App's) is trusted.
        s.threads.items[1].last = Some(comment(
            "r2",
            person("axle-engine[bot]", true),
            &format!(
                "Wrong.\n\n{}\n\n— mac/claude-code · axl-0123abcd\n{AXLE_REVIEW_REPLY_MARKER}",
                verdict_marker("invalid")
            ),
            t2 + time::Duration::minutes(6),
        ));
        assert_eq!(
            blocking_rounds(&rounds, &s, &Codex, Severity::P2),
            [true, false]
        );
        // Below the cutoff a finding does not block.
        assert_eq!(
            blocking_rounds(&rounds, &s, &Codex, Severity::P0),
            [false, false]
        );
        // Threads not all read: unknown, so blocking.
        s.threads.complete = false;
        assert_eq!(
            blocking_rounds(&rounds, &s, &Codex, Severity::P0),
            [true, true]
        );
    }

    /// One P1 round at `t`, its thread's replies `replies` (each one minute after the last).
    fn rejected_round(replies: &[(Person, &str)]) -> (Vec<ReviewRound>, PrSnapshot) {
        let t = datetime!(2026-12-09 10:00 UTC);
        let mut s = snapshot("aaaaaaaa1");
        s.reviews
            .items
            .push(review(codex(), "aaaaaaaa1", Some(1), t));
        let mut th = finding_thread("P1", t, None);
        th.replies = replies
            .iter()
            .zip(1..)
            .map(|((who, body), m)| {
                comment(
                    &format!("r{m}"),
                    who.clone(),
                    body,
                    t + time::Duration::minutes(m),
                )
            })
            .collect();
        th.last = th.replies.last().cloned();
        s.threads.items.push(th);
        (Codex.rounds(&s), s)
    }

    #[test]
    fn verdict_survives_later_reply() {
        let marker = format!("Wrong.\n\n{}", verdict_marker("invalid"));
        for later in [person("octo", false), person("mallory", false)] {
            let (rounds, s) = rejected_round(&[(person("octo", false), &marker), (later, "ok")]);
            assert_eq!(blocking_rounds(&rounds, &s, &Codex, Severity::P2), [false]);
        }
        // A copy of the marker by someone else is still not trusted.
        let (rounds, s) = rejected_round(&[(person("mallory", false), &marker)]);
        assert_eq!(blocking_rounds(&rounds, &s, &Codex, Severity::P2), [true]);
    }

    #[test]
    fn reviewer_reply_after_verdict_blocks_again() {
        let marker = format!("Wrong.\n\n{}", verdict_marker("invalid"));
        let (rounds, s) = rejected_round(&[
            (person("octo", false), &marker),
            (codex(), "Still a bug: the lock is not held here."),
        ]);
        assert_eq!(blocking_rounds(&rounds, &s, &Codex, Severity::P2), [true]);
        // A new trusted marker after the reviewer's reply rejects it again.
        let (rounds, s) = rejected_round(&[
            (person("octo", false), &marker),
            (codex(), "Still a bug."),
            (person("octo", false), &marker),
        ]);
        assert_eq!(blocking_rounds(&rounds, &s, &Codex, Severity::P2), [false]);
    }

    /// A verdict is read from the reply's whole body (`Comment::reply`, set where the body
    /// is cut); a kept body at the cut is never a trusted attribution.
    #[test]
    fn verdict_read_from_the_whole_reply() {
        let bot = person("axle-engine[bot]", true);
        let trusted = |marks: Option<ReplyMarks>, body: &str| {
            let (rounds, mut s) = rejected_round(&[(bot.clone(), body)]);
            let r = &mut s.threads.items[0].replies[0];
            r.reply = marks;
            s.threads.items[0].last = Some(r.clone());
            blocking_rounds(&rounds, &s, &Codex, Severity::P2) == [false]
        };
        let cut = "é".repeat(COMMENT_BODY_MAX);
        let whole = |verdict: Option<&str>, axle| {
            Some(ReplyMarks {
                verdict: verdict.map(str::to_string),
                axle,
            })
        };
        // Marker and attribution past the cut: read from the whole body.
        assert!(trusted(whole(Some("invalid"), true), &cut));
        // Attributed but no verdict, or a verdict without Axle's attribution.
        assert!(!trusted(whole(None, true), &cut));
        assert!(!trusted(whole(Some("stale"), false), &cut));
        // The marks of the whole body win over a kept body that looks attributed.
        let footer = format!(
            "{}\n\n— mac/claude-code · axl-0123abcd\n{AXLE_REVIEW_REPLY_MARKER}",
            verdict_marker("invalid")
        );
        assert!(!trusted(whole(Some("invalid"), false), &footer));
        // Without marks (an older snapshot) the kept body is read, unless it is at the cut.
        assert!(trusted(None, &footer));
        let at_cut: String = "x"
            .repeat(COMMENT_BODY_MAX - footer.chars().count())
            .chars()
            .chain(footer.chars())
            .collect();
        assert_eq!(at_cut.chars().count(), COMMENT_BODY_MAX);
        assert!(!trusted(None, &at_cut));
        // Valid marks on a human's reply still need the PR's author.
        let (rounds, mut s) = rejected_round(&[(person("mallory", false), "x")]);
        s.threads.items[0].replies[0].reply = whole(Some("invalid"), true);
        assert_eq!(blocking_rounds(&rounds, &s, &Codex, Severity::P2), [true]);
        // The reviewer reopening after a whole-body verdict blocks again.
        let (rounds, mut s) = rejected_round(&[(bot.clone(), &cut), (codex(), "Still a bug.")]);
        s.threads.items[0].replies[0].reply = whole(Some("invalid"), true);
        assert_eq!(blocking_rounds(&rounds, &s, &Codex, Severity::P2), [true]);
    }

    #[test]
    fn a_review_soon_after_another_keeps_its_own_findings() {
        // A clean review at 10:00, then one with a P1 at 10:01 (inside the slack).
        let t1 = datetime!(2026-12-09 10:00 UTC);
        let t2 = datetime!(2026-12-09 10:01 UTC);
        let mut s = snapshot("cccccccc3");
        s.reviews
            .items
            .push(review(codex(), "aaaaaaaa1", Some(0), t1));
        s.reviews
            .items
            .push(review(codex(), "bbbbbbbb2", Some(1), t2));
        s.threads.items.push(finding_thread("P1", t2, None));
        let rounds = Codex.rounds(&s);
        assert_eq!(
            blocking_rounds(&rounds, &s, &Codex, Severity::P2),
            [false, true]
        );
        // Stamped a second after its review, it still belongs to it.
        s.threads.items[0].first.as_mut().unwrap().created_at = t2 + time::Duration::seconds(1);
        assert_eq!(
            blocking_rounds(&rounds, &s, &Codex, Severity::P2),
            [false, true]
        );
        // Drafted before its review was submitted: the round after it.
        s.threads.items[0].first.as_mut().unwrap().created_at = t1 + time::Duration::seconds(30);
        let mut late = s.clone();
        late.reviews.items[0].submitted_at = Some(t1 - time::Duration::minutes(5));
        let rounds = Codex.rounds(&late);
        assert_eq!(
            blocking_rounds(&rounds, &late, &Codex, Severity::P2),
            [false, true]
        );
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
        assert_eq!(Codex.id(), "codex");
        assert_eq!(Codex.name(), "Codex");
    }

    #[test]
    fn a_configured_reviewer_counts_its_own_login_only() {
        let rabbit = Codex
            .configured(&ReviewerConfig {
                message: "@coderabbitai review".into(),
                login: "coderabbitai[bot]".into(),
            })
            .unwrap();
        let bot = person("coderabbitai[bot]", true);
        let mut s = snapshot("bbbbbbbb2");
        s.reviews.items.push(review(
            bot.clone(),
            "aaaaaaaa1",
            Some(2),
            datetime!(2026-12-09 10:00 UTC),
        ));
        // Codex's review and receipt are not the configured reviewer's rounds.
        s.reviews.items.push(review(
            codex(),
            "cccccccc3",
            Some(0),
            datetime!(2026-12-09 10:30 UTC),
        ));
        s.conversation.comments.push(comment(
            "c1",
            codex(),
            "Codex Review: Didn't find any major issues.\n\nReviewed commit: `bbbbbbbb2`",
            datetime!(2026-12-09 11:00 UTC),
        ));
        let rounds = rabbit.rounds(&s);
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        assert_eq!(rounds[0].sha, "aaaaaaaa1");
        assert!(rabbit.is_reviewer(&bot));
        assert!(!rabbit.is_reviewer(&codex()));
        assert_eq!(rabbit.name(), "coderabbitai");
        // Its request words, Axle's marker, and the old words all ask.
        assert!(rabbit.is_request("@coderabbitai review"));
        assert!(rabbit.is_request(&format!("anything\n{REQUEST_MARKER}")));
        assert!(rabbit.is_request("@codex review"));
        let at = datetime!(2026-12-09 10:00 UTC);
        let badge = "![P1 Badge](https://img.shields.io/badge/P1-orange?style=flat) Fix it";
        assert_eq!(
            rabbit.finding(&comment("t1", bot, badge, at)),
            Some(Severity::P1)
        );
        assert_eq!(rabbit.finding(&comment("t2", codex(), badge, at)), None);
        // Codex by default.
        assert_eq!(Codex.rounds(&s).len(), 2);
    }

    #[test]
    fn non_review_replies_are_recognised() {
        let setup = "To use Codex here, [create an environment for this repo](https://chatgpt.com/codex/settings/environments).";
        assert_eq!(
            non_review_line(setup).as_deref(),
            Some("To use Codex here, create an environment for this repo.")
        );
        assert!(
            non_review_line("You have reached your Codex usage limits for code reviews.").is_some()
        );
        assert!(non_review_line("Rate limit exceeded, please try again later").is_some());
        assert!(non_review_line("\n\nSomething went wrong. Try again.\n\nDetails").is_some());
        let long = format!("Something went wrong: {}", "x".repeat(200));
        let line = non_review_line(&long).unwrap();
        assert_eq!(line.chars().count(), 80);
        assert!(line.ends_with('…'));
        // A receipt or a summary is a round, never a non-review reply, even when it quotes
        // an error phrase.
        for body in [
            "Codex Review: Didn't find any major issues.\n\nReviewed commit: `bbbbbbbb2`",
            "Codex Review: Something went wrong? Not here.\n\nReviewed commit: `bbbbbbbb2`",
            "Codex summary\n\n<!-- codex-review-state:v1 {\"code_review\": {\"status\": \"completed\", \"commit_sha\": \"aaaaaaaa1\"}} -->",
            "Codex summary\n\n<!-- codex-review-state:v1 {\"code_review\": {\"status\": \"in_progress\"}} -->",
            "@codex review",
            "Summary\n* Fixed the parser",
        ] {
            assert_eq!(non_review_line(body), None, "{body}");
        }
        // Only the reviewer's own bot account replies for it.
        let at = datetime!(2026-12-09 10:00 UTC);
        assert!(
            Codex
                .non_review_reply(&comment("c1", codex(), setup, at))
                .is_some()
        );
        assert_eq!(
            Codex.non_review_reply(&comment("c2", person("octo", false), setup, at)),
            None
        );
        assert_eq!(
            Codex.non_review_reply(&comment(
                "c3",
                person("chatgpt-codex-connector", false),
                setup,
                at
            )),
            None
        );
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

    #[test]
    fn configured_reviewer_ignores_attributed_axle_replies_only() {
        let reviewer = Codex
            .configured(&ReviewerConfig {
                message: "@axle review".into(),
                login: "axle[bot]".into(),
            })
            .unwrap();
        let at = datetime!(2026-12-09 10:00 UTC);
        let app = person("axle[bot]", true);
        let badge = "![P1 Badge](https://img.shields.io/badge/P1-orange?style=flat) Finding";
        assert_eq!(
            reviewer.finding(&comment(
                "marked",
                app.clone(),
                &format!("{badge}\n\n— host/codex · axl-12345678\n{AXLE_REVIEW_REPLY_MARKER}"),
                at
            )),
            None
        );
        assert_eq!(
            reviewer.finding(&comment(
                "quoted-marker",
                app.clone(),
                &format!("{badge}\n{AXLE_REVIEW_REPLY_MARKER}"),
                at
            )),
            Some(Severity::P1)
        );
        assert_eq!(
            reviewer.finding(&comment("unmarked", app, badge, at)),
            Some(Severity::P1)
        );

        let receipt = "Reviewed commit: `aaaaaaaa1`";
        let mut snap = snapshot("aaaaaaaa1");
        snap.conversation
            .comments
            .push(comment("receipt", person("axle[bot]", true), receipt, at));
        assert_eq!(reviewer.rounds(&snap).len(), 1);
        snap.conversation.comments[0].body.push_str(&format!(
            "\n\n— host/codex · axl-12345678\n{AXLE_REVIEW_REPLY_MARKER}"
        ));
        assert!(reviewer.rounds(&snap).is_empty());

        let mut quoted = snapshot("aaaaaaaa1");
        quoted.conversation.comments.push(comment(
            "quoted-marker",
            person("axle[bot]", true),
            &format!("{receipt}\n{AXLE_REVIEW_REPLY_MARKER}"),
            at,
        ));
        assert_eq!(reviewer.rounds(&quoted).len(), 1);
    }
}
