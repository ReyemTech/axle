//! Fleets: the `/v1/fleet/*` wire types the server and the node daemon (`axl node`) share,
//! and the constants both read. Always compiled (the node daemon is client code).

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// The header every write from a run carries: the lease epoch its claim returned. A
/// mismatch, or a run that ended, is 409 `run_lost`, and the node kills the run.
pub const EPOCH_HEADER: &str = "x-axl-run-epoch";

/// The error code of a write from a run that is no longer the live claim.
pub const RUN_LOST: &str = "run_lost";

/// The harnesses a fleet runs in phase 2.
pub const HARNESSES: [&str; 2] = ["claude-code", "codex"];

/// The oldest harness version a node may offer, per harness: the versions the harness spike
/// ran (plan §1.4).
pub const MIN_VERSIONS: [(&str, &str); 2] = [("claude-code", "2.1.351"), ("codex", "0.179.0")];

/// Set in a fleet run's harness environment: the run's id. Hooks and the bridge read it.
pub const RUN_ENV: &str = "AXL_FLEET_RUN";
/// Set beside [`RUN_ENV`]: the run's lease epoch (sent as [`EPOCH_HEADER`]).
pub const EPOCH_ENV: &str = "AXL_FLEET_EPOCH";
/// The Codex profile a fleet run starts with (`codex exec -p axl-fleet`), written by the node
/// daemon to `$CODEX_HOME/axl-fleet.config.toml`.
pub const CODEX_PROFILE: &str = "axl-fleet";

/// Text in a harness's output that means its login failed (plan §1.4, from the recorded
/// fixtures in `tests/fixtures/fleet/`). Never a bare `401 Unauthorized` or `authentication
/// required`: the axl hook and other MCP servers print those into the same streams.
pub const AUTH_PATTERNS: [(&str, &[&str]); 2] = [
    (
        "claude-code",
        &[
            "\"error\":\"authentication_failed\"",
            "Not logged in · Please run /login",
            "Invalid API key · Fix external API key",
        ],
    ),
    (
        "codex",
        &[
            "Not logged in. Run `codex login`",
            "auth error: 401",
            "invalid_api_key",
        ],
    ),
];

/// Whether `output` (a harness run's output) shows that `harness`'s login failed.
pub fn auth_failed_in(harness: &str, output: &str) -> bool {
    AUTH_PATTERNS
        .iter()
        .find(|(h, _)| *h == harness)
        .is_some_and(|(_, pats)| pats.iter().any(|p| output.contains(p)))
}

/// Most bytes of one log line the server keeps; longer lines are cut.
pub const LOG_LINE_MAX: usize = 8 * 1024;
/// Most bytes of one log upload.
pub const LOG_BODY_MAX: usize = 64 * 1024;

/// Whether `version` (a `--version` string such as `2.1.351 (Claude Code)`) is at least the
/// harness's `MIN_VERSIONS` entry. An unknown harness, or a version that does not parse, is
/// refused.
pub fn version_accepted(harness: &str, version: &str) -> bool {
    let Some((_, min)) = MIN_VERSIONS.iter().find(|(h, _)| *h == harness) else {
        return false;
    };
    match (numbers(version), numbers(min)) {
        (Some(have), Some(want)) => have >= want,
        _ => false,
    }
}

/// The first dotted number in `s` (`2.1.351 (Claude Code)` → `[2, 1, 351]`).
fn numbers(s: &str) -> Option<Vec<u64>> {
    let start = s.find(|c: char| c.is_ascii_digit())?;
    let token: String = s[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    token
        .split('.')
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().ok())
        .collect()
}

/// One harness a node offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessOffer {
    /// `claude-code` or `codex`.
    pub name: String,
    pub version: String,
    /// `ok` or `needs_login`.
    pub login: String,
    /// Opaque reference for the subscription account the next run will launch with.
    /// `None` keeps compatibility with nodes that predate account-aware offers.
    #[serde(default)]
    pub account_ref: Option<String>,
}

impl HarnessOffer {
    pub fn signed_in(&self) -> bool {
        self.login == "ok"
    }
}

/// A run the node is running, as its heartbeat lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRun {
    pub run: Uuid,
    pub epoch: i64,
    #[serde(default)]
    pub phase: String,
}

/// `POST /v1/fleet/heartbeat`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    #[serde(default)]
    pub harnesses: Vec<HarnessOffer>,
    #[serde(default)]
    pub capacity: u32,
    #[serde(default)]
    pub free: u32,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub active: Vec<ActiveRun>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    /// `sandboxed` or `full`.
    #[serde(default)]
    pub permission_profile: String,
    /// `Some(true)` drains the node, `Some(false)` undrains it (`axl node drain`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<bool>,
}

/// The heartbeat's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatReply {
    /// The node is draining: claim nothing new.
    pub drain: bool,
    /// Listed runs that are no longer the node's live claim: kill them.
    pub cancel: Vec<Uuid>,
    pub keep_workdir_hours: u32,
    pub log_cap_bytes: u64,
}

/// `POST /v1/fleet/claim`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub free: u32,
    #[serde(default)]
    pub harnesses: Vec<HarnessOffer>,
}

/// The claim's 200 answer: everything the executor needs, the run token included (it goes
/// to the executor's stdin, never argv).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedRun {
    pub run: Uuid,
    pub epoch: i64,
    pub token: String,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    pub task: Uuid,
    pub short: String,
    pub project_key: String,
    pub repo_url: String,
    pub base_branch: Option<String>,
    pub harness: String,
    pub purpose: String,
    pub slot: u32,
    pub prompt: String,
}

// Hand-written so a stray `{:?}` cannot print the run token.
impl std::fmt::Debug for ClaimedRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimedRun")
            .field("run", &self.run)
            .field("epoch", &self.epoch)
            .field("token", &"<redacted>")
            .field("task", &self.task)
            .field("harness", &self.harness)
            .field("slot", &self.slot)
            .finish_non_exhaustive()
    }
}

/// `POST /v1/fleet/runs/{id}/phase`: only `preparing`; a run turns `running` when its
/// harness's session is created with the run token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseReport {
    pub phase: String,
    #[serde(default)]
    pub detail: Option<String>,
}

/// One batch of output lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogChunk {
    pub seq: i64,
    /// `stdout`, `stderr` or `node`.
    pub stream: String,
    pub text: String,
}

/// `POST /v1/fleet/runs/{id}/log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogUpload {
    pub chunks: Vec<LogChunk>,
}

/// The log upload's answer: `capped` means stop sending (keep the tail for `finish`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogReply {
    pub accepted: u32,
    pub capped: bool,
}

/// `POST /v1/fleet/runs/{id}/finish`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishReport {
    pub exit_code: i32,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub head_sha: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub log_tail: Option<String>,
    /// The harness's login expired (`9.5`): the node's harness reads `needs_login`.
    #[serde(default)]
    pub auth_failed: bool,
}

/// `POST /v1/fleet/runs/{id}/git-token`'s 200 answer.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitToken {
    pub token: String,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

/// A private credential file written under the run's config directory. The server sends a
/// filename only; absolute paths are constructed and checked on the node.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCredentialFile {
    pub env_name: String,
    pub file_name: String,
    pub contents: String,
}

/// One-time provider API credential delivery for a claimed run. Debug output never includes
/// environment values or file contents.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCredential {
    pub provider: String,
    pub env: Vec<(String, String)>,
    pub files: Vec<RunCredentialFile>,
}

impl Drop for RunCredential {
    fn drop(&mut self) {
        use secrecy::zeroize::Zeroize;
        for (_, value) in &mut self.env {
            value.zeroize();
        }
        for file in &mut self.files {
            file.contents.zeroize();
        }
    }
}

impl std::fmt::Debug for RunCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunCredential")
            .field("provider", &self.provider)
            .field("env", &"<redacted>")
            .field("files", &self.files.len())
            .finish()
    }
}

impl std::fmt::Debug for GitToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// `POST /v1/fleet/runs/{id}/bundle`'s answer: what a session in the run's project is
/// given, for the node to hand the harness before it starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunBundle {
    /// The composed instructions (`GET /v1/context`'s text, without plugin questions).
    pub instructions: String,
    pub bundle_rev: String,
    #[serde(default)]
    pub skills: Vec<BundleSkill>,
    /// Approved plugins of workspace sources with `auto_install` on (Claude Code runs).
    #[serde(default)]
    pub plugins: Vec<AutoPlugin>,
    /// Sources whose commit was still being read when the wait ran out: their skills are
    /// missing from this bundle (`skill_get` serves them once read).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
}

/// One served skill as files: `SKILL.md` first, each path relative to the skill's folder,
/// each text framed as its source's words (as `skill_get` serves it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleSkill {
    pub name: String,
    pub files: Vec<(String, String)>,
}

/// A plugin a run installs before it starts, pinned to the approved commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoPlugin {
    pub plugin: String,
    /// The marketplace's `owner/repo`.
    pub repo: String,
    /// The approved commit, which the install pins.
    pub commit: String,
    /// The commits an installed copy may report: the approved one, and the pinned commits of
    /// the approved external entries.
    pub allowed: Vec<String>,
}

/// A hint on `GET /v1/fleet/stream` (the SSE event name is `kind`). Hints only: the node
/// also polls every 30 s, and the stream replays nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHint {
    /// `run_queued`, `run_cancel` or `node_drain`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<Uuid>,
    /// For `run_cancel` sent for a task (the human closed or released it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(version_accepted("claude-code", "2.1.351 (Claude Code)"));
        assert!(version_accepted("claude-code", "2.1.351"));
        assert!(!version_accepted("claude-code", "2.1.259"));
        assert!(!version_accepted("claude-code", "2.1.99"));
        assert!(version_accepted("codex", "codex-cli 0.179.0"));
        assert!(!version_accepted("codex", "codex-cli 0.98.0"));
        assert!(!version_accepted("opencode", "1.0.0"));
        assert!(!version_accepted("codex", "unknown"));
    }
}
