//! Picker searches (`Store::agent_options`, `Store::task_options`): the rows a searchable
//! picker offers for typed text, best match first and capped, for `/ui/options/{kind}`.

use time::OffsetDateTime;

use crate::domain::{Agent, ProjectId, TaskId, TaskStatus};

/// Most rows one picker search returns, whatever `limit` asks.
pub const OPTION_LIMIT_MAX: u32 = 50;

/// One picker search.
#[derive(Debug, Clone, Default)]
pub struct OptionSearch {
    /// Only rows of this project (an agent's home project; a task's project or one it
    /// spans). `None`: every project.
    pub project: Option<ProjectId>,
    /// The typed text, trimmed; `None` or blank matches every row. Matched as a substring
    /// whose `%`, `_` and `\` are literal, ignoring case for ASCII letters on both backends
    /// (Postgres folds other letters too).
    pub text: Option<String>,
    /// Most rows returned (capped at [`OPTION_LIMIT_MAX`]).
    pub limit: u32,
}

impl OptionSearch {
    /// The typed text, when there is any.
    pub fn text(&self) -> Option<&str> {
        self.text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }

    /// `limit`, capped.
    pub fn capped(&self) -> u32 {
        self.limit.min(OPTION_LIMIT_MAX)
    }

    /// `(contains, prefix)` LIKE patterns of the text (backslash escapes).
    pub fn patterns(&self) -> (Option<String>, Option<String>) {
        match self.text() {
            Some(t) => (Some(super::like_pattern(t)), Some(prefix_pattern(t))),
            None => (None, None),
        }
    }

    /// The hex digits a short id starts with (`axl-1a2b`, or `1a2b`), lowercased, when the
    /// text is one: 1 to 8 hex digits after an optional `axl-`.
    pub fn short_prefix(&self) -> Option<String> {
        let lower = self.text()?.to_ascii_lowercase();
        let digits = lower.strip_prefix("axl-").unwrap_or(&lower);
        (!digits.is_empty() && digits.len() <= 8 && digits.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| format!("{digits}%"))
    }
}

/// `q` as a LIKE prefix pattern with `\` as the escape: `q%`.
fn prefix_pattern(q: &str) -> String {
    let mut p = super::like_pattern(q);
    p.remove(0);
    p
}

/// One agent a picker search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMatch {
    pub agent: Agent,
    /// Its sessions' latest tool call; `None` when it never had a session.
    pub last_active_at: Option<OffsetDateTime>,
}

/// One task a picker search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskMatch {
    pub id: TaskId,
    pub project_id: ProjectId,
    pub title: String,
    pub status: TaskStatus,
    pub updated_at: OffsetDateTime,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(text: &str) -> OptionSearch {
        OptionSearch {
            text: Some(text.into()),
            limit: 500,
            ..OptionSearch::default()
        }
    }

    #[test]
    fn patterns_escape_and_anchor() {
        assert_eq!(
            search(" 50%_off ").patterns(),
            (Some("%50\\%\\_off%".into()), Some("50\\%\\_off%".into()))
        );
        assert_eq!(search("  ").patterns(), (None, None));
        assert_eq!(search("x").capped(), OPTION_LIMIT_MAX);
    }

    #[test]
    fn short_prefix_takes_hex_after_an_optional_prefix() {
        assert_eq!(search("AXL-1a2B").short_prefix().as_deref(), Some("1a2b%"));
        assert_eq!(
            search("1a2b3c4d").short_prefix().as_deref(),
            Some("1a2b3c4d%")
        );
        assert_eq!(search("1a2b3c4d5").short_prefix(), None);
        assert_eq!(search("axl-").short_prefix(), None);
        assert_eq!(search("board").short_prefix(), None);
    }
}
