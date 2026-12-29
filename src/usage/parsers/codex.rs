//! `codex/1`: Codex rollout JSONL (checked against 0.172.0).
//!
//! Each line is `{"timestamp", "type", "payload"}`. A usage record is a `token_usage_record`
//! line, keyed by `payload.response_id`. Older rollouts only have `event_msg` lines with
//! `payload.type == "token_count"`; their `info.last_token_usage` is the fallback, keyed
//! `<session_meta id>:<ordinal>` and dropped from a file that also has real records
//! ([`super::drop_fallback`]). Codex repeats a `token_count` snapshot (a rate-limit update
//! re-sends the same totals), so a `token_count` yields a record, and takes the next
//! ordinal, only when its running `info.total_token_usage` moves past the last one that did
//! ([`ParserState::codex_total`]). The model is the latest `turn_context.model`.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::{Line, ParsedRecord, Parser, ParserState, RunningTotal};
use crate::shared::usage::UsageCounts;

pub(super) struct Codex;

impl Parser for Codex {
    fn id(&self) -> &'static str {
        "codex/1"
    }

    /// The rollout alone.
    fn files(&self, transcript: &Path) -> Vec<PathBuf> {
        vec![transcript.to_path_buf()]
    }

    fn line(&self, line: &[u8], state: &mut ParserState) -> Line {
        // The head names the line; only the four kinds below are read further, so a long
        // `response_item` is scanned once and nothing in it is kept.
        let Ok(head) = serde_json::from_slice::<Head>(line) else {
            return Line::Other;
        };
        let event = head.payload.and_then(|p| p.kind);
        match (head.kind.as_deref(), event.as_deref()) {
            (Some("session_meta"), _) => {
                let Some(meta) = payload::<SessionMeta>(line) else {
                    return Line::Other;
                };
                let branch = meta.git.as_ref().and_then(|g| g.get("branch"));
                let branch = branch.and_then(|b| b.as_str());
                state.branch_task = super::task_hint(branch, None);
                state.task = super::task_hint(branch, meta.cwd.as_ref().and_then(|c| c.as_str()));
                if let Some(id) = meta.id.filter(|id| !id.is_empty()) {
                    state.session_meta_id = Some(id);
                }
                Line::Other
            }
            (Some("turn_context"), _) => {
                let Some(turn) = payload::<TurnContext>(line) else {
                    return Line::Other;
                };
                // Each turn's folder sets the hint again (none when it names no task); the
                // branch from `session_meta` still wins. A turn without a `cwd` keeps it.
                if let Some(cwd) = turn.cwd.as_ref().and_then(|c| c.as_str()) {
                    state.task = state
                        .branch_task
                        .clone()
                        .or_else(|| super::task_hint(None, Some(cwd)));
                }
                if let Some(model) = turn.model.filter(|m| !m.is_empty()) {
                    state.model = Some(model);
                }
                Line::Other
            }
            (Some("token_usage_record"), _) => {
                let Some(TokenUsageRecord {
                    response_id,
                    usage: Some(usage),
                }) = payload::<TokenUsageRecord>(line)
                else {
                    return Line::UsageShaped;
                };
                let key = response_id.filter(|k| !k.is_empty());
                let (Some(key), Some(model), Some(at)) =
                    (key, state.model.clone(), timestamp(head.timestamp))
                else {
                    return Line::UsageShaped;
                };
                state.saw_records = true;
                Line::Record(record(key, at, model, &usage, false, state))
            }
            (Some("event_msg"), Some("token_count")) => {
                let Some(count) = payload::<TokenCount>(line) else {
                    return Line::UsageShaped;
                };
                // The newest rate-limit snapshot, whether or not the line counts usage.
                if let (Some(limits), Some(at)) = (
                    count.rate_limits.as_ref().filter(|l| l.is_object()),
                    timestamp(head.timestamp.clone()),
                ) && state.rate_limits.as_ref().is_none_or(|seen| seen.at < at)
                {
                    state.rate_limits = Some(super::RateLimitsSeen {
                        at,
                        snapshot: limits.clone(),
                    });
                }
                let Some(info) = count.info else {
                    return Line::Other;
                };
                let Some(usage) = info.last_token_usage else {
                    return Line::Other;
                };
                // Without the running total a repeat cannot be told from a new response.
                let Some(total) = info.total_token_usage.map(|t| t.running()) else {
                    return Line::UsageShaped;
                };
                let (Some(meta_id), Some(model), Some(at)) = (
                    state.session_meta_id.clone(),
                    state.model.clone(),
                    timestamp(head.timestamp),
                ) else {
                    return Line::UsageShaped;
                };
                if !total.advances(state.codex_total.as_ref()) {
                    // The same snapshot again: already counted.
                    return Line::Other;
                }
                state.codex_total = Some(total);
                state.ordinal += 1;
                let key = format!("{meta_id}:{}", state.ordinal);
                Line::Record(record(key, at, model, &usage, true, state))
            }
            _ => Line::Other,
        }
    }
}

/// The line's `payload` as `T`, or `None` when it does not read as one.
fn payload<T: DeserializeOwned>(line: &[u8]) -> Option<T> {
    serde_json::from_slice::<Envelope<T>>(line)
        .ok()
        .map(|e| e.payload)
}

fn timestamp(t: Option<String>) -> Option<OffsetDateTime> {
    t.and_then(|t| OffsetDateTime::parse(&t, &Rfc3339).ok())
}

fn record(
    key: String,
    at: OffsetDateTime,
    model: String,
    usage: &Usage,
    fallback: bool,
    state: &ParserState,
) -> ParsedRecord {
    ParsedRecord {
        key,
        at,
        model,
        counts: usage.counts(),
        speed: None,
        fallback,
        task: state.task.clone(),
    }
}

// The structs below name only the fields the record needs; serde skips every other field,
// so prompt and response text is never kept.

#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    payload: Option<HeadPayload>,
}

#[derive(Deserialize)]
struct HeadPayload {
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct Envelope<T> {
    payload: T,
}

#[derive(Deserialize)]
struct SessionMeta {
    #[serde(default)]
    id: Option<String>,
    // Values, so an odd shape here never loses the id or the model.
    #[serde(default)]
    cwd: Option<serde_json::Value>,
    #[serde(default)]
    git: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct TurnContext {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    cwd: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct TokenUsageRecord {
    #[serde(default)]
    response_id: Option<String>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct TokenCount {
    #[serde(default)]
    info: Option<TokenCountInfo>,
    /// The account's rate-limit windows (`primary` / `secondary`, `plan_type`); read as
    /// numbers only, by `usage::limits::snapshot_windows`.
    #[serde(default)]
    rate_limits: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct TokenCountInfo {
    #[serde(default)]
    last_token_usage: Option<Usage>,
    #[serde(default)]
    total_token_usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    cached_input_tokens: Option<i64>,
    #[serde(default)]
    cache_write_input_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
    #[serde(default)]
    reasoning_output_tokens: Option<i64>,
    #[serde(default)]
    total_tokens: Option<i64>,
}

impl Usage {
    fn running(&self) -> RunningTotal {
        let n = |v: Option<i64>| v.unwrap_or(0);
        RunningTotal {
            total_tokens: self.total_tokens,
            counts: [
                n(self.input_tokens),
                n(self.cached_input_tokens),
                n(self.cache_write_input_tokens),
                n(self.output_tokens),
                n(self.reasoning_output_tokens),
            ],
        }
    }

    fn counts(&self) -> UsageCounts {
        let n = |v: Option<i64>| v.unwrap_or(0);
        let cached = n(self.cached_input_tokens);
        UsageCounts {
            // Codex's input includes cached input, as in the OpenAI API.
            input: n(self.input_tokens).saturating_sub(cached).max(0),
            cache_read: cached,
            // UNVERIFIED (spec, settled question 3): this assumes `cache_write_input_tokens`
            // is NOT inside `input_tokens`, so it is not subtracted from input. If Codex does
            // count cache writes inside `input_tokens`, those tokens are priced twice (as input
            // and as a cache write). Settling it needs real rollouts, which tests may not read;
            // docs/harnesses/codex.md says how the owner can check.
            cache_write_5m: n(self.cache_write_input_tokens),
            cache_write_1h: 0,
            output: n(self.output_tokens),
            reasoning: n(self.reasoning_output_tokens),
        }
    }
}
