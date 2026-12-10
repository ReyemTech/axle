//! Review rounds and findings, as the delivery engine reads them: a round is one
//! commit Codex reviewed (its review on the commit, or its receipt in the conversation), a
//! finding is a review comment that carries Codex's severity badge
//! (`![P1 Badge](https://img.shields.io/badge/P1-orange…)`). Pure text rules; the engine and
//! `DeliveryService` apply them.

use crate::domain::Severity;

/// The words that ask Codex for a review.
const REVIEW_REQUEST: &str = "@codex review";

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
