//! Review rounds and findings, read from what the poller already fetches: a round is one
//! commit Codex reviewed (its review on the commit, or its receipt in the conversation), a
//! finding is a review comment that carries Codex's severity badge
//! (`![P1 Badge](https://img.shields.io/badge/P1-orange…)`). Pure text rules; the poller and
//! `DeliveryService` apply them.

use super::api::{IssueComment, Review, ReviewComment, User};
use crate::domain::{FindingState, Severity};
use crate::store::NewFinding;

/// The words that ask Codex for a review.
const REVIEW_REQUEST: &str = "@codex review";

fn is_bot(user: &Option<User>) -> bool {
    user.as_ref().is_some_and(|u| u.login.ends_with("[bot]"))
}

/// Whether `body` asks for a review round: a line that starts with `@codex review` (any
/// case, then the end of the line or a non-word character). Quoting the words mid-sentence,
/// as Codex's own help text does, is not a request.
pub fn is_review_request(body: &str) -> bool {
    body.lines().any(|line| {
        let line = line.trim_start();
        line.get(..REVIEW_REQUEST.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(REVIEW_REQUEST))
            && line[REVIEW_REQUEST.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-')
    })
}

/// Whether `login` is Codex's (`chatgpt-codex-connector`, with or without `[bot]`).
pub fn is_codex(login: &str) -> bool {
    login.to_ascii_lowercase().contains("codex")
}

/// The commits Codex reviewed by what one read holds: the commit of each of its reviews, and
/// each commit a bot's receipt or summary in the conversation names. Lowercase, as given (a
/// receipt may name a prefix); `store::merge_commits` folds them into the stored ones.
pub fn codex_commits(reviews: &[Review], conversation: &[IssueComment]) -> Vec<String> {
    let mut out: Vec<String> = reviews
        .iter()
        .filter(|r| r.state != "PENDING")
        .filter(|r| r.user.as_ref().is_some_and(|u| is_codex(&u.login)))
        .filter_map(|r| r.commit_id.as_deref())
        .filter(|sha| !sha.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    for c in conversation.iter().filter(|c| is_bot(&c.user)) {
        out.extend(
            crate::service::delivery::auto_complete::receipts(&c.body)
                .into_iter()
                .map(|r| r.sha),
        );
    }
    out
}

/// The severity badge of a review comment: the first `![P<n> Badge]` image or
/// `badge/P<n>-` shield URL in it.
pub fn severity_badge(body: &str) -> Option<Severity> {
    let level = |c: u8| match c {
        b'0' => Some(Severity::P0),
        b'1' => Some(Severity::P1),
        b'2' => Some(Severity::P2),
        b'3' => Some(Severity::P3),
        _ => None,
    };
    let bytes = body.as_bytes();
    let mut best: Option<(usize, Severity)> = None;
    for (marker, after) in [("![P", " Badge]"), ("badge/P", "-")] {
        let mut from = 0;
        while let Some(at) = body[from..].find(marker) {
            let digit = from + at + marker.len();
            if let Some(s) = bytes.get(digit).copied().and_then(level)
                && body[digit + 1..].starts_with(after)
            {
                if best.is_none_or(|(b, _)| from + at < b) {
                    best = Some((from + at, s));
                }
                break;
            }
            from = digit;
        }
    }
    best.map(|(_, s)| s)
}

/// A finding's title: its first line with text once the badge image, HTML tags and bold
/// markers are taken out.
pub fn finding_title(body: &str) -> String {
    body.lines()
        .map(|line| {
            let mut out = String::new();
            let mut rest = line;
            while !rest.is_empty() {
                if let Some(img) = rest.strip_prefix("![") {
                    // `![alt](url)`: drop it whole.
                    if let Some(close) = img.find("](")
                        && let Some(end) = img[close..].find(')')
                    {
                        rest = &img[close + end + 1..];
                        continue;
                    }
                }
                if rest.starts_with('<')
                    && let Some(end) = rest.find('>')
                {
                    rest = &rest[end + 1..];
                    continue;
                }
                let c = rest.chars().next().expect("not empty");
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
            out.replace("**", "").trim().to_string()
        })
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

/// What the new review comments add and settle: findings to record (top-level comments with a
/// badge), and findings that are settled now: answered (a reply in its thread from someone
/// other than its author) or outdated (GitHub no longer places it on a line). `known` is the
/// authors of findings by comment id, for replies to findings recorded on an earlier read.
pub fn findings(
    comments: &[ReviewComment],
    known: &dyn Fn(i64) -> Option<String>,
) -> (Vec<NewFinding>, Vec<(i64, FindingState)>) {
    let mut new = Vec::new();
    let mut settled = Vec::new();
    let login = |u: &Option<User>| u.as_ref().map_or_else(String::new, |u| u.login.clone());
    for c in comments.iter().filter(|c| c.in_reply_to_id.is_none()) {
        let Some(severity) = severity_badge(&c.body) else {
            continue;
        };
        new.push(NewFinding {
            comment_id: c.id,
            severity,
            author: login(&c.user),
            title: finding_title(&c.body),
            path: c.path.clone(),
            line: c.line.or(c.original_line),
            url: c.html_url.clone(),
        });
        if c.line.is_none() && c.original_line.is_some() {
            settled.push((c.id, FindingState::Outdated));
        }
    }
    for c in comments {
        let Some(parent) = c.in_reply_to_id else {
            continue;
        };
        let author = new
            .iter()
            .find(|f| f.comment_id == parent)
            .map(|f| f.author.clone())
            .or_else(|| known(parent));
        if let Some(author) = author
            && login(&c.user) != author
        {
            settled.push((parent, FindingState::Answered));
        }
    }
    (new, settled)
}

/// Whether the new review comments are only the PR author's own replies in existing review
/// threads: an agent answering findings with `gh` posts as the human's account, which also
/// opened the PR. Such replies do not wake the owner (it wrote them). `false` with no
/// comments, with the author unknown, or as soon as one comment is someone else's (a bot
/// such as `chatgpt-codex-connector` included) or opens a new thread.
pub fn only_author_replies(comments: &[&ReviewComment], author: Option<&str>) -> bool {
    let Some(author) = author.filter(|a| !a.is_empty()) else {
        return false;
    };
    !comments.is_empty()
        && comments.iter().all(|c| {
            c.in_reply_to_id.is_some()
                && c.user
                    .as_ref()
                    .is_some_and(|u| u.login.eq_ignore_ascii_case(author))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(login: &str) -> Option<User> {
        Some(User {
            login: login.into(),
        })
    }

    #[test]
    fn review_requests_start_a_line() {
        assert!(is_review_request("@codex review"));
        assert!(is_review_request("Fixed the race.\n\n@Codex Review please"));
        assert!(is_review_request("  @codex review."));
        assert!(!is_review_request(
            "Try commenting \"@codex review\" to ask again."
        ));
        assert!(!is_review_request("@codex reviewer"));
        assert!(!is_review_request("@codex fix comments"));
        assert!(!is_review_request(""));
    }

    #[test]
    fn codex_commits_come_from_its_reviews_and_bot_receipts() {
        let review = |login: &str, state: &str, sha: Option<&str>| Review {
            id: 1,
            user: user(login),
            state: state.into(),
            body: None,
            html_url: None,
            commit_id: sha.map(str::to_string),
        };
        let c = |login: &str, body: &str| IssueComment {
            id: 1,
            user: user(login),
            body: body.into(),
        };
        let reviews = [
            review(
                "chatgpt-codex-connector[bot]",
                "COMMENTED",
                Some("AAAA1111"),
            ),
            review("chatgpt-codex-connector[bot]", "PENDING", Some("cccc3333")),
            review("mario", "APPROVED", Some("dddd4444")),
        ];
        let conversation = [
            c(
                "chatgpt-codex-connector[bot]",
                "Codex Review: Didn't find any major issues.\n\nReviewed commit: `bbbb2222`",
            ),
            c("mario", "Reviewed commit: `eeee5555`"),
            c("mario", "@codex review"),
        ];
        assert_eq!(
            codex_commits(&reviews, &conversation),
            ["aaaa1111", "bbbb2222"]
        );
    }

    #[test]
    fn badges_and_titles() {
        let body = "**<sub><sub>![P1 Badge](https://img.shields.io/badge/P1-orange?style=flat)\
                    </sub></sub>  Guard the cursor before posting**\n\nThe cursor moves first.";
        assert_eq!(severity_badge(body), Some(Severity::P1));
        assert_eq!(finding_title(body), "Guard the cursor before posting");
        assert_eq!(
            severity_badge("see https://img.shields.io/badge/P3-yellow"),
            Some(Severity::P3)
        );
        assert_eq!(
            severity_badge("![P0 Badge](x) then ![P2 Badge](y)"),
            Some(Severity::P0)
        );
        assert_eq!(severity_badge("P1: no badge here"), None);
        assert_eq!(severity_badge("![P7 Badge](x)"), None);
    }

    #[test]
    fn findings_settle_on_a_reply_from_someone_else_or_when_outdated() {
        let c = |id, login: &str, body: &str, line, reply| ReviewComment {
            id,
            user: user(login),
            body: body.into(),
            path: Some("src/a.rs".into()),
            line,
            original_line: Some(3),
            in_reply_to_id: reply,
            html_url: None,
        };
        let comments = [
            c(1, "codex", "![P2 Badge](u) Off by one", Some(3), None),
            c(2, "codex", "![P1 Badge](u) Stale", None, None),
            c(3, "codex", "also this", Some(3), Some(1)),
            c(4, "agent", "Fixed in abc123", Some(3), Some(9)),
            c(5, "agent", "plain comment", Some(4), None),
        ];
        let (new, settled) = findings(&comments, &|id| (id == 9).then(|| "codex".to_string()));
        assert_eq!(
            new.iter()
                .map(|f| (f.comment_id, f.severity))
                .collect::<Vec<_>>(),
            [(1, Severity::P2), (2, Severity::P1)]
        );
        assert_eq!(new[1].line, Some(3));
        assert_eq!(
            settled,
            [(2, FindingState::Outdated), (9, FindingState::Answered)]
        );
    }

    fn comment(id: i64, login: &str, reply_to: Option<i64>) -> ReviewComment {
        ReviewComment {
            id,
            user: user(login),
            body: "ok".into(),
            path: Some("src/a.rs".into()),
            line: Some(1),
            original_line: Some(1),
            in_reply_to_id: reply_to,
            html_url: None,
        }
    }

    #[test]
    fn only_author_replies_needs_every_comment_to_be_an_author_reply() {
        let own = comment(2, "mario", Some(1));
        let own_new_thread = comment(3, "mario", None);
        let bot = comment(4, "chatgpt-codex-connector[bot]", Some(1));
        let other = comment(5, "alice", Some(1));
        assert!(only_author_replies(&[&own], Some("mario")));
        assert!(
            only_author_replies(&[&own], Some("Mario")),
            "logins ignore case"
        );
        assert!(!only_author_replies(&[], Some("mario")), "nothing new");
        assert!(!only_author_replies(&[&own], None), "author unknown");
        assert!(!only_author_replies(&[&own_new_thread], Some("mario")));
        assert!(!only_author_replies(&[&own, &bot], Some("mario")));
        assert!(!only_author_replies(&[&own, &other], Some("mario")));
    }
}
