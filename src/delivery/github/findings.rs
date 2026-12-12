//! Review rounds and findings, as the delivery engine reads them: a round is one
//! commit Codex reviewed (its review on the commit, or its receipt in the conversation), a
//! finding is a review comment that carries Codex's severity badge
//! (`![P1 Badge](https://img.shields.io/badge/P1-orange…)`). Pure text rules; the engine and
//! `DeliveryService` apply them.

use crate::domain::Severity;

/// The words Axle asked Codex with before `review.request_message`: a comment with them at
/// the start of a line still counts as a request, so PRs in flight keep their rounds.
const LEGACY_REQUEST: &str = "@codex review";

/// Who answers review requests and how Axle asks: `review.request_message` and
/// `review.reviewer_login`, read for one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerConfig {
    /// The text of Axle's request, above its attribution line.
    pub message: String,
    /// The account whose reviews and receipts are rounds (with or without `[bot]`).
    pub login: String,
}

impl Default for ReviewerConfig {
    fn default() -> Self {
        Self {
            message: crate::settings::DEFAULT_REVIEW_REQUEST_MESSAGE.to_string(),
            login: crate::settings::DEFAULT_REVIEWER_LOGIN.to_string(),
        }
    }
}

impl ReviewerConfig {
    /// The review settings of `e`.
    pub fn from_settings(e: &crate::settings::Effective) -> Self {
        Self {
            message: e.review_request_message(),
            login: e.reviewer_login(),
        }
    }

    /// Whether `login` is the reviewer's account: the same login, any case, with or without
    /// `[bot]` on either side.
    pub fn is_reviewer(&self, login: &str) -> bool {
        let mine = bare_login(&self.login);
        !mine.is_empty() && bare_login(login) == mine
    }

    /// Whether `body` asks for a review round: it carries Axle's request marker, or a line
    /// starts with the first line of `message` or with the old `@codex review` (any case, then
    /// the end of the line or a non-word character). Quoting the words mid-sentence, as
    /// Codex's own help text does, is not a request.
    pub fn is_request(&self, body: &str) -> bool {
        let words = self.message.lines().map(str::trim).find(|l| !l.is_empty());
        body.contains(crate::service::delivery::review_rounds::REQUEST_MARKER)
            || starts_a_line(body, LEGACY_REQUEST)
            || words.is_some_and(|w| starts_a_line(body, w))
    }
}

/// `login` trimmed, lowercase, without a `[bot]` suffix.
fn bare_login(login: &str) -> String {
    let l = login.trim();
    l.strip_suffix("[bot]").unwrap_or(l).to_ascii_lowercase()
}

/// Whether a line of `body` starts with `words` (any case), then ends or goes on with a
/// character that is not part of a word.
fn starts_a_line(body: &str, words: &str) -> bool {
    !words.is_empty()
        && body.lines().any(|line| {
            let line = line.trim_start();
            line.get(..words.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(words))
                && line[words.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-')
        })
}

/// `ReviewerConfig::is_request` under the default settings.
pub fn is_review_request(body: &str) -> bool {
    ReviewerConfig::default().is_request(body)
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_configured_request_is_recognised_by_its_words_or_marker() {
        use crate::service::delivery::review_rounds::REQUEST_MARKER;
        let cfg = ReviewerConfig {
            message: "/gemini review\nfocus on the cache".into(),
            login: "gemini-code-assist[bot]".into(),
        };
        assert!(cfg.is_request("/gemini review"));
        assert!(cfg.is_request("Done.\n/Gemini Review please"));
        assert!(!cfg.is_request("/gemini reviewer"));
        // Axle's own request, whatever its words: the marker.
        assert!(cfg.is_request(&format!("@someone else\n\n{REQUEST_MARKER}")));
        // An old request (Axle's before the setting, or a person's) still counts.
        assert!(cfg.is_request("@codex review"));
        assert!(cfg.is_request(&format!("@codex review\n\n{REQUEST_MARKER}")));
        assert!(!cfg.is_request("please run /gemini review later"));
    }

    #[test]
    fn the_reviewer_is_the_configured_login() {
        let d = ReviewerConfig::default();
        assert!(d.is_reviewer("chatgpt-codex-connector"));
        assert!(d.is_reviewer("chatgpt-codex-connector[bot]"));
        assert!(d.is_reviewer("ChatGPT-Codex-Connector[bot]"));
        assert!(!d.is_reviewer("coderabbitai[bot]"));
        let rabbit = ReviewerConfig {
            login: "coderabbitai".into(),
            ..ReviewerConfig::default()
        };
        assert!(rabbit.is_reviewer("coderabbitai[bot]"));
        assert!(!rabbit.is_reviewer("chatgpt-codex-connector[bot]"));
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
}
