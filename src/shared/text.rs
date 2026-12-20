//! Limits and small text helpers the hook and CLI apply before they send, the same ones the
//! server applies when it receives.

/// Longest brief kept, in bytes (cut at a character boundary).
pub const BRIEF_MAX: usize = 64 * 1024;

/// The harness tools that dispatch a subagent: Claude Code's `Agent` (formerly `Task`) and
/// Codex's `spawn_agent` (multi_agent_v2; `axl hook` translates its input into the
/// dispatch shape).
pub const AGENT_TOOLS: [&str; 3] = ["Agent", "Task", "spawn_agent"];

/// `s` cut to at most `max` bytes, at a character boundary.
pub fn cut_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A commit id's first 12 characters.
pub fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// Notes the SessionStart pointer and `whoami` name.
pub const SUMMARY_TOP: usize = 3;

/// A spec name's longest length, in characters.
pub const SPEC_NAME_MAX: usize = 60;

/// The longest `given`, `when`, `then` or `run`, in characters.
pub const SPEC_TEXT_MAX: usize = 500;

/// The most spec results one `axl check` report may carry.
pub const SPEC_MAX_REPORTED: usize = 200;
