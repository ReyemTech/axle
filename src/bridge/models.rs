//! The models a harness can run, for `work.planning_model`'s "best" (`POST /v1/models`):
//! Codex answers `model/list` on its app-server (`adapters::codex`); Claude Code lists them
//! in its answer to an SDK `initialize` control request, which starts no model call and
//! spends no tokens. Both fail open: no list is "nothing reported".

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::shared::models::ReportedModel;

/// How long the Claude Code probe may take before it is given up.
pub const CLAUDE_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The models of a Codex `model/list` answer (`{data: [Model]}`), without hidden ones. `id`
/// is the model slug `turn/start` takes (`model`, else `id`).
pub fn codex_models(answer: &Value) -> Vec<ReportedModel> {
    let Some(data) = answer.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    data.iter()
        .filter(|m| m.get("hidden").and_then(Value::as_bool) != Some(true))
        .filter_map(|m| {
            let id = m
                .get("model")
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)?;
            Some(ReportedModel {
                id: id.to_string(),
                display_name: text(m, "displayName"),
                resolved: None,
                is_default: m.get("isDefault").and_then(Value::as_bool) == Some(true),
            })
        })
        .collect()
}

/// The models of Claude Code's `initialize` control response
/// (`response.response.models[]`), without the `overflow` ones (older pinned models): `id`
/// is the alias the Agent tool's `model` takes (`value`), `resolved` the model it maps to.
pub fn claude_models(response: &Value) -> Vec<ReportedModel> {
    let Some(models) = response
        .pointer("/response/response/models")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    models
        .iter()
        .filter(|m| m.get("overflow").and_then(Value::as_bool) != Some(true))
        .filter_map(|m| {
            let id = m.get("value").and_then(Value::as_str)?;
            Some(ReportedModel {
                id: id.to_string(),
                display_name: text(m, "displayName"),
                resolved: m
                    .get("resolvedModel")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                is_default: id == "default",
            })
        })
        .collect()
}

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// The first executable `claude` in the `path_env` directories, if any.
pub fn find_claude(path_env: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path_env?)
        .map(|d| d.join("claude"))
        .find(|c| {
            std::fs::metadata(c)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Asks `bin` (Claude Code) for its models: `claude -p` in stream-json mode, one
/// `initialize` control request, the first `control_response` read, then the process is
/// killed. `AXL_SESSION=off` keeps Axle's own hooks out of it. `None` when it fails, times
/// out (`timeout`) or lists nothing.
pub async fn probe_claude(bin: &Path, timeout: Duration) -> Option<Vec<ReportedModel>> {
    let mut child = tokio::process::Command::new(bin)
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
        ])
        .env("AXL_SESSION", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let read = async move {
        let request = json!({
            "type": "control_request",
            "request_id": "axl-models",
            "request": {"subtype": "initialize"},
        });
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .ok()?;
        stdin.flush().await.ok()?;
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) == Some("control_response") {
                return Some(claude_models(&v));
            }
        }
        None
    };
    let models = tokio::time::timeout(timeout, read).await.ok().flatten();
    let _ = child.kill().await;
    models.filter(|m| !m.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_skips_hidden_and_marks_the_default() {
        let answer = json!({"data": [
            {"id": "gpt-6.3-astra", "model": "gpt-6.3-astra", "displayName": "GPT-6.3 Astra",
             "isDefault": true, "hidden": false},
            {"id": "x", "model": "gpt-secret", "displayName": "Secret", "isDefault": false,
             "hidden": true},
            {"id": "gpt-5.6-luna", "displayName": "Luna", "isDefault": false, "hidden": false},
        ], "nextCursor": null});
        let got = codex_models(&answer);
        let ids: Vec<_> = got.iter().map(|m| (m.id.as_str(), m.is_default)).collect();
        assert_eq!(ids, [("gpt-6.3-astra", true), ("gpt-5.6-luna", false)]);
        assert_eq!(got[0].display_name, "GPT-6.3 Astra");
        assert!(codex_models(&json!({"error": "x"})).is_empty());
    }

    #[test]
    fn claude_keeps_aliases_and_drops_overflow() {
        let response = json!({"type": "control_response", "response": {"response": {"models": [
            {"value": "default", "resolvedModel": "claude-opus-5-5",
             "displayName": "Default (recommended)"},
            {"value": "fable", "resolvedModel": "claude-fable-5-2", "displayName": "Fable"},
            {"value": "claude-fable-5-1", "resolvedModel": "claude-fable-5-1",
             "displayName": "Fable 5.1", "overflow": true},
        ]}}});
        let got = claude_models(&response);
        let ids: Vec<_> = got.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["default", "fable"]);
        assert!(got[0].is_default);
        assert_eq!(got[1].resolved.as_deref(), Some("claude-fable-5-2"));
    }
}
