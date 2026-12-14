//! How the UI shows a delivery-engine decision's reason and credential: a long reason (a
//! high-risk gate that lists several paths, or any reason past [`LONG_REASON`] characters)
//! gets a one-line summary with the full text behind a "Show all" `<details>`, so a table row
//! stays readable without JavaScript. Used by the Engine page's Activity tab, the task page's
//! "What Axle did and why" table and its "Why this did not auto-merge" panel
//! (`components/ui.html`'s `reason` macro renders a [`ReasonView`]).

/// A reason longer than this, in characters, is summarised.
pub const LONG_REASON: usize = 140;
/// How many paths a high-risk summary names before `+N`.
const PATHS_SHOWN: usize = 2;

/// A reason as the UI shows it: the full text, and a summary when the text is long.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasonView {
    pub full: String,
    /// `None`: show `full` as is.
    pub summary: Option<String>,
}

impl ReasonView {
    pub fn of(text: impl Into<String>) -> Self {
        let full = text.into();
        let summary = summarise(&full);
        Self { full, summary }
    }
}

/// The summary of a long reason, `None` for a short one.
fn summarise(text: &str) -> Option<String> {
    if let Some(s) = high_risk_summary(text) {
        return Some(s);
    }
    if text.chars().count() <= LONG_REASON {
        return None;
    }
    // Cut at the last space before the limit, so a word is not split.
    let cut: String = text.chars().take(LONG_REASON - 20).collect();
    let cut = match cut.rfind(' ') {
        Some(i) if i > LONG_REASON / 2 => &cut[..i],
        _ => cut.as_str(),
    };
    Some(format!("{}…", cut.trim_end_matches([',', ';', ':', ' '])))
}

/// "High risk: 3 paths — `a`, `b`, +1" for a high-risk gate reason naming two or more paths
/// (or any that is long); `None` otherwise.
fn high_risk_summary(text: &str) -> Option<String> {
    let (_, rest) = text.split_once("is high risk: ")?;
    let parts: Vec<&str> = rest.split(", ").collect();
    let mut paths: Vec<&str> = Vec::new();
    let mut more = 0usize;
    for p in &parts {
        if let Some(n) = p
            .strip_prefix("and ")
            .and_then(|r| r.strip_suffix(" more"))
            .and_then(|n| n.trim().parse::<usize>().ok())
        {
            more += n;
        } else if p.contains(" matches ") {
            // The path is the first backticked word: "`src/a.rs` matches `src/**`".
            let path = p
                .strip_prefix('`')
                .and_then(|r| r.split_once('`'))
                .map(|(path, _)| path)
                .unwrap_or(p);
            paths.push(path);
        }
    }
    let total = paths.len() + more;
    if total < 2 && text.chars().count() <= LONG_REASON {
        return None;
    }
    if paths.is_empty() {
        return None;
    }
    let named: Vec<String> = paths
        .iter()
        .take(PATHS_SHOWN)
        .map(|p| format!("`{p}`"))
        .collect();
    let rest = total - named.len();
    let tail = if rest > 0 {
        format!(", +{rest}")
    } else {
        String::new()
    };
    let noun = if total == 1 { "path" } else { "paths" };
    Some(format!(
        "High risk: {total} {noun} — {}{tail}",
        named.join(", ")
    ))
}

/// A credential label as a table shows it: `app:installation/7` → `App #7`,
/// `pat:stored/read/01900000` → `PAT read`; anything else as is. The full label goes in the
/// cell's `title`.
pub fn credential_short(label: &str) -> String {
    if let Some(id) = label.strip_prefix("app:installation/") {
        return format!("App #{id}");
    }
    if let Some(rest) = label.strip_prefix("pat:") {
        let purpose = rest
            .strip_prefix("stored/")
            .and_then(|r| r.split('/').next())
            .filter(|p| !p.is_empty());
        return match purpose {
            Some(p) => format!("PAT {p}"),
            None => "PAT".into(),
        };
    }
    label.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_reasons_stay_whole() {
        let r = ReasonView::of("CI failing on head aaaaaaa");
        assert_eq!(r.summary, None);
        let one = ReasonView::of("PR #9 is high risk: `Cargo.toml` matches `Cargo.toml`");
        assert_eq!(one.summary, None);
    }

    #[test]
    fn high_risk_reasons_name_two_paths_and_count_the_rest() {
        let r = ReasonView::of(
            "PR #390 is high risk: `src/delivery/engine/runner.rs` matches no glob and the \
             default is high, `src/events.rs` matches `src/events.rs`, `Cargo.toml` matches \
             `Cargo.toml`",
        );
        assert_eq!(
            r.summary.as_deref(),
            Some("High risk: 3 paths — `src/delivery/engine/runner.rs`, `src/events.rs`, +1")
        );
        let more = ReasonView::of(
            "PR #1 is high risk: `a` matches `a`, `b` matches `b`, `c` matches `c`, and 4 more",
        );
        assert_eq!(
            more.summary.as_deref(),
            Some("High risk: 7 paths — `a`, `b`, +5")
        );
    }

    #[test]
    fn long_reasons_cut_at_a_word() {
        let text = "word ".repeat(60);
        let r = ReasonView::of(text.trim());
        let s = r.summary.unwrap();
        assert!(s.ends_with("word…"), "{s}");
        assert!(s.chars().count() <= LONG_REASON);
    }

    #[test]
    fn credentials_shorten() {
        assert_eq!(credential_short("app:installation/7"), "App #7");
        assert_eq!(credential_short("pat:stored/read/01900000"), "PAT read");
        assert_eq!(credential_short("pat:env"), "PAT");
        assert_eq!(credential_short("other"), "other");
    }
}
