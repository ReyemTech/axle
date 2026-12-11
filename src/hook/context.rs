//! How full a session's context is, read from its transcript at the Stop hook (session
//! handoff, "Context filling"): Claude Code's last main-chain assistant `message.usage`, or
//! Codex's last `token_count`. Only the transcript's tail is read.
//!
//! For Claude Code a measured value wins over that estimate: the `context_window` Claude
//! Code gives only to its statusline, as `axl statusline` leaves it in
//! `~/.axl/sessions/<session_id>.ctx.json`, else as a third-party statusline leaves it in
//! `$TMPDIR/claude-ctx-<session_id>.json` (see [`measured_context`]).

use std::path::{Path, PathBuf};

use serde_json::Value;
use time::OffsetDateTime;

/// The most of a transcript's end that is read, in bytes.
pub const TAIL: u64 = 512 * 1024;

/// The last context size a transcript shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastContext {
    pub tokens: i64,
    /// The context window, when the transcript or the model names one.
    pub window: Option<i64>,
    pub model: Option<String>,
}

impl LastContext {
    /// Percent of the window in use, when the window is known.
    pub fn percent(&self) -> Option<f64> {
        let window = self.window.filter(|w| *w > 0)?;
        Some((self.tokens as f64 * 100.0 / window as f64).clamp(0.0, 100.0))
    }
}

/// The context window of a Claude model, from the major version in its id; `None` for a
/// model Axle does not know.
///
/// The major version is the first short number in the id, so `claude-opus-5-5`,
/// `claude-sonnet-4-5-20250929` and the older `claude-3-5-sonnet-20241022` read as 5, 4 and
/// 3 (a date is never a version). Claude 5 and later (Opus, Sonnet, Haiku, Fable 5.x, …)
/// have a 1M window; older models and a Claude id without a version have 200k. A `[1m]`
/// suffix always means 1M.
pub fn claude_window(model: &str) -> Option<i64> {
    let m = model.to_ascii_lowercase();
    if !m.starts_with("claude") {
        return None;
    }
    let major = m
        .split(['-', '.', '['])
        .find_map(|part| part.parse::<u32>().ok().filter(|n| *n < 100));
    Some(if m.ends_with("[1m]") || major.is_some_and(|n| n >= 5) {
        1_000_000
    } else {
        200_000
    })
}

/// Claude Code: input + cache read + cache creation + output tokens of the last assistant
/// message that is not a subagent's (`isSidechain`).
pub fn claude_last_context(transcript: &str) -> Option<LastContext> {
    transcript.lines().rev().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        if v["type"] != "assistant" || v["isSidechain"].as_bool() == Some(true) {
            return None;
        }
        let usage = &v["message"]["usage"];
        if !usage.is_object() {
            return None;
        }
        let n = |k: &str| usage[k].as_i64().unwrap_or(0);
        let model = v["message"]["model"].as_str().map(str::to_string);
        Some(LastContext {
            tokens: n("input_tokens")
                + n("cache_read_input_tokens")
                + n("cache_creation_input_tokens")
                + n("output_tokens"),
            window: model.as_deref().and_then(claude_window),
            model,
        })
    })
}

/// Codex: the last `token_count`'s `last_token_usage` total over its `model_context_window`.
pub fn codex_last_context(rollout: &str) -> Option<LastContext> {
    rollout.lines().rev().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        if v["type"] != "event_msg" || v["payload"]["type"] != "token_count" {
            return None;
        }
        let info = &v["payload"]["info"];
        let last = &info["last_token_usage"];
        if !last.is_object() {
            return None;
        }
        let n = |k: &str| last[k].as_i64();
        let tokens = n("total_tokens")
            .or_else(|| Some(n("input_tokens").unwrap_or(0) + n("output_tokens").unwrap_or(0)))?;
        Some(LastContext {
            tokens,
            window: info["model_context_window"].as_i64(),
            model: None,
        })
    })
}

/// How old a statusline reading may be and still count, in seconds.
pub const FRESH_SECS: i64 = 120;

/// The source of a reading from `axl statusline`'s context file.
pub const SOURCE_AXL: &str = "claude_statusline";
/// The source of a reading from a third-party statusline's `claude-ctx-<id>.json` file.
pub const SOURCE_THIRD_PARTY: &str = "claude_statusline_file";

/// A context reading measured by Claude Code itself (through a statusline), not estimated.
#[derive(Debug, Clone, PartialEq)]
pub struct Measured {
    pub percent: f64,
    /// Tokens in use, when the window is known.
    pub tokens: Option<i64>,
    pub window: Option<i64>,
    /// [`SOURCE_AXL`] or [`SOURCE_THIRD_PARTY`].
    pub source: &'static str,
    pub at: OffsetDateTime,
}

/// The temp directory a third-party statusline writes to: `TMPDIR`, else `/tmp`.
pub fn statusline_tmp_dir() -> PathBuf {
    std::env::var_os("TMPDIR")
        .filter(|t| !t.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

/// The measured context of Claude Code session `session_id` at `now`, in order:
/// `axl statusline`'s `<home>/.axl/sessions/<id>.ctx.json`, then a third-party
/// `<tmp>/claude-ctx-<id>.json` (`{session_id, remaining_percentage | used_pct, timestamp}`).
/// Each counts only for the same session and when at most [`FRESH_SECS`] old (and not from
/// the future); `None` sends the hook back to the transcript estimate.
pub fn measured_context(
    home: &Path,
    tmp: &Path,
    session_id: &str,
    now: OffsetDateTime,
) -> Option<Measured> {
    if !crate::statusline::safe_session_id(session_id) {
        return None;
    }
    let fresh = |at: i64| {
        let age = now.unix_timestamp() - at;
        // A few seconds of clock skew between processes are not "from the future".
        (-5..=FRESH_SECS).contains(&age)
    };
    let pct = |p: f64| p.is_finite().then(|| p.clamp(0.0, 100.0));
    let axl = || {
        let path = crate::statusline::ctx_path(home, session_id)?;
        let f: crate::statusline::CtxFile =
            serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        if f.session_id != session_id || !fresh(f.at) {
            return None;
        }
        let percent = pct(f.used_pct)?;
        let window = f.total_tokens.filter(|w| *w > 0);
        Some(Measured {
            percent,
            tokens: window.map(|w| (w as f64 * percent / 100.0).round() as i64),
            window,
            source: SOURCE_AXL,
            at: OffsetDateTime::from_unix_timestamp(f.at).ok()?,
        })
    };
    let third_party = || {
        let path = tmp.join(format!("claude-ctx-{session_id}.json"));
        let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        if v.get("session_id").and_then(Value::as_str) != Some(session_id) {
            return None;
        }
        let at = v.get("timestamp").and_then(Value::as_f64)?;
        if !at.is_finite() || !fresh(at as i64) {
            return None;
        }
        let num = |k: &str| v.get(k).and_then(Value::as_f64);
        let percent = num("remaining_percentage")
            .map(|r| 100.0 - r)
            .or_else(|| num("used_pct"))
            .and_then(pct)?;
        Some(Measured {
            percent,
            tokens: None,
            window: None,
            source: SOURCE_THIRD_PARTY,
            at: OffsetDateTime::from_unix_timestamp(at as i64).ok()?,
        })
    };
    axl().or_else(third_party)
}

/// The last `TAIL` bytes of the file at `path`, from its first whole line.
pub fn read_tail(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.take(TAIL).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    if start == 0 {
        return Some(text);
    }
    // Drop the partial first line.
    Some(
        text.split_once('\n')
            .map_or(String::new(), |(_, rest)| rest.to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant(
        sidechain: bool,
        model: &str,
        input: i64,
        read: i64,
        create: i64,
        out: i64,
    ) -> String {
        json!({
            "type": "assistant", "isSidechain": sidechain,
            "message": {"model": model, "usage": {
                "input_tokens": input, "cache_read_input_tokens": read,
                "cache_creation_input_tokens": create, "output_tokens": out}},
        })
        .to_string()
    }

    #[test]
    fn claude_last_context_skips_sidechain() {
        let t = [
            assistant(false, "claude-opus-5-5", 10, 1000, 100, 50),
            json!({"type": "user", "message": {"content": "hi"}}).to_string(),
            assistant(false, "claude-opus-5-5", 5, 140_000, 3_000, 2_000),
            assistant(true, "claude-haiku-5", 1, 9_999_999, 0, 1),
            "not json".to_string(),
        ]
        .join("\n");
        let c = claude_last_context(&t).unwrap();
        assert_eq!(c.tokens, 145_005);
        // Claude Code records Opus 5.5 without `[1m]`; its window is still 1M.
        assert_eq!(c.window, Some(1_000_000));
        assert_eq!(c.model.as_deref(), Some("claude-opus-5-5"));
        let p = c.percent().unwrap();
        assert!((p - 14.5005).abs() < 1e-9, "{p}");
        assert!(claude_last_context("").is_none());
    }

    #[test]
    fn windows_by_model() {
        const M: Option<i64> = Some(1_000_000);
        const K200: Option<i64> = Some(200_000);
        for (model, window) in [
            // Claude 5 and later: 1M, whatever the family.
            ("claude-opus-5-5", M),
            ("claude-sonnet-5-5", M),
            ("claude-haiku-5-5", M),
            ("claude-fable-5-2", M),
            ("claude-haiku-5", M),
            ("Claude-Opus-5-5", M),
            ("claude-opus-6-20270101", M),
            // Older: 200k, dated or not.
            ("claude-sonnet-4-5-20250929", K200),
            ("claude-opus-4-1", K200),
            ("claude-haiku-4-5", K200),
            ("claude-3-5-sonnet-20241022", K200),
            ("claude-3-7-sonnet-latest", K200),
            ("claude-2.1", K200),
            ("claude", K200),
            // `[1m]` forces 1M.
            ("claude-sonnet-4-5[1m]", M),
            ("claude-sonnet-5[1m]", M),
            ("claude-opus-5-5[1m]", M),
            // Not Claude.
            ("gpt-5", None),
            ("some-other-model", None),
        ] {
            assert_eq!(claude_window(model), window, "{model}");
        }
        let unknown = LastContext {
            tokens: 10,
            window: None,
            model: Some("gpt-5".into()),
        };
        assert_eq!(unknown.percent(), None);
    }

    #[test]
    fn codex_last_context_window() {
        let t = [
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "last_token_usage": {"input_tokens": 1000, "output_tokens": 10, "total_tokens": 1010},
                "model_context_window": 272_000}}})
            .to_string(),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": null}}).to_string(),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "last_token_usage": {"input_tokens": 190_000, "cached_input_tokens": 180_000,
                                     "output_tokens": 4_000, "total_tokens": 194_000},
                "model_context_window": 272_000}}})
            .to_string(),
        ]
        .join("\n");
        let c = codex_last_context(&t).unwrap();
        assert_eq!(c.tokens, 194_000);
        assert_eq!(c.window, Some(272_000));
        assert!(codex_last_context("{}").is_none());
    }

    struct Dirs {
        root: PathBuf,
    }

    impl Dirs {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("axl-ctx-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(root.join("home/.axl/sessions")).unwrap();
            std::fs::create_dir_all(root.join("tmp")).unwrap();
            Self { root }
        }
        fn home(&self) -> PathBuf {
            self.root.join("home")
        }
        fn tmp(&self) -> PathBuf {
            self.root.join("tmp")
        }
        fn axl(&self, id: &str, body: Value) {
            std::fs::write(
                crate::statusline::ctx_path(&self.home(), id).unwrap(),
                body.to_string(),
            )
            .unwrap();
        }
        fn third(&self, id: &str, body: Value) {
            std::fs::write(
                self.tmp().join(format!("claude-ctx-{id}.json")),
                body.to_string(),
            )
            .unwrap();
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    const NOW: OffsetDateTime = time::macros::datetime!(2026-12-01 12:00 UTC);
    const SID: &str = "00000000-0000-4000-8000-000000000001";

    #[test]
    fn measured_prefers_axl_then_third_party() {
        let d = Dirs::new();
        let now = NOW.unix_timestamp();
        let measured = || measured_context(&d.home(), &d.tmp(), SID, NOW);
        assert_eq!(measured(), None);
        // A third-party file alone, fresh and for this session.
        d.third(
            SID,
            json!({"session_id": SID, "remaining_percentage": 70, "used_pct": 12, "timestamp": now - 30}),
        );
        let m = measured().unwrap();
        assert_eq!(
            (m.percent, m.source, m.tokens),
            (30.0, SOURCE_THIRD_PARTY, None)
        );
        assert_eq!(m.at.unix_timestamp(), now - 30);
        // Axle's own file wins over it.
        d.axl(
            SID,
            json!({"session_id": SID, "used_pct": 41.5, "total_tokens": 1_000_000, "at": now - 5}),
        );
        let m = measured().unwrap();
        assert_eq!(m.source, SOURCE_AXL);
        assert_eq!(m.percent, 41.5);
        assert_eq!((m.tokens, m.window), (Some(415_000), Some(1_000_000)));
        // A stale Axle file falls back to the third-party one.
        d.axl(
            SID,
            json!({"session_id": SID, "used_pct": 41.5, "at": now - FRESH_SECS - 1}),
        );
        assert_eq!(measured().unwrap().source, SOURCE_THIRD_PARTY);
        // Another session's Axle file under this name does not count either.
        d.axl(
            SID,
            json!({"session_id": "other", "used_pct": 41.5, "at": now}),
        );
        assert_eq!(measured().unwrap().source, SOURCE_THIRD_PARTY);
    }

    #[test]
    fn measured_needs_fresh_same_session() {
        let d = Dirs::new();
        let now = NOW.unix_timestamp();
        let measured = || measured_context(&d.home(), &d.tmp(), SID, NOW);
        for body in [
            // Stale.
            json!({"session_id": SID, "remaining_percentage": 70, "timestamp": now - FRESH_SECS - 1}),
            // From the future.
            json!({"session_id": SID, "remaining_percentage": 70, "timestamp": now + 60}),
            // Another session.
            json!({"session_id": "someone-else", "remaining_percentage": 70, "timestamp": now}),
            // No percent.
            json!({"session_id": SID, "timestamp": now}),
            // No timestamp.
            json!({"session_id": SID, "remaining_percentage": 70}),
        ] {
            d.third(SID, body.clone());
            assert_eq!(measured(), None, "{body}");
        }
        // `used_pct` alone, at the edge of fresh.
        d.third(
            SID,
            json!({"session_id": SID, "used_pct": 12.5, "timestamp": now - FRESH_SECS}),
        );
        assert_eq!(measured().unwrap().percent, 12.5);
        // An unsafe id is never looked up.
        assert_eq!(measured_context(&d.home(), &d.tmp(), "../x", NOW), None);
    }

    #[test]
    fn read_tail_starts_at_a_line() {
        let dir = std::env::temp_dir().join(format!("axl-tail-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let line = format!("{}\n", "x".repeat(1000));
        std::fs::write(&path, line.repeat(600)).unwrap();
        let tail = read_tail(&path).unwrap();
        assert!(tail.len() as u64 <= TAIL);
        assert!(tail.lines().all(|l| l.len() == 1000));
        assert!(read_tail(&dir.join("missing")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
