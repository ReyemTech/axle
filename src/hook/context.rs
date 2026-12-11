//! How full a session's context is, read from its transcript at the Stop hook (session
//! handoff, "Context filling"): Claude Code's last main-chain assistant `message.usage`, or
//! Codex's last `token_count`. Only the transcript's tail is read.

use std::path::Path;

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
