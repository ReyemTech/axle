//! herdr (verified): `herdr pane get` names the Claude session the pane holds, `herdr agent
//! wait` waits for idle or done (both mean ready for input), and `herdr agent prompt <pane>
//! /clear` (never `--wait`: a clear never shows `working`) runs a real `/clear`; the
//! follow-up prompt goes the same way.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;

use super::{Driver, ResetOutcome, Verify};
use crate::bridge::natives::hash_native;
use crate::domain::PaneDriver;

pub struct Herdr {
    pub bin: PathBuf,
    pub pane: String,
    /// `HERDR_SOCKET_PATH` for every command, so it reaches the pane's herdr server.
    pub socket: Option<String>,
    /// The deadline of each command (`COMMAND_LIMIT`); the idle wait adds its own.
    pub limit: Duration,
    /// The hooks' turn file for the harness process.
    pub turn_file: Option<PathBuf>,
    /// The harness's subagents survive a `/clear` (Claude Code). herdr then shows `working`
    /// for background subagents alone; the pane counts as ready when the hooks' turn file
    /// says the main turn is idle.
    pub background_ok: bool,
}

impl Herdr {
    /// `pane get`: the session must be `expect`'s and the agent not blocked (and, with
    /// `idle`, idle).
    async fn check(&self, expect: Option<&str>, idle: bool) -> Verify {
        let pane = match self.pane_get().await {
            Ok(p) => p,
            Err(e) => return Verify::Unavailable(e),
        };
        let status = pane["agent_status"].as_str();
        if status == Some("blocked") {
            return Verify::Blocked;
        }
        let held = pane["agent_session"]["value"].as_str().map(hash_native);
        match (held, expect) {
            (Some(held), Some(expect)) if held == expect => {
                if idle && !self.ready(status) {
                    Verify::Busy
                } else {
                    Verify::Ok
                }
            }
            _ => Verify::Mismatch,
        }
    }

    /// Whether a pane in herdr `status` takes input: `idle` or `done`; or `working` on
    /// background subagents alone (`background_ok`) while the main turn is idle. `blocked`
    /// and `unknown` never are.
    fn ready(&self, status: Option<&str>) -> bool {
        match status {
            Some("idle" | "done") => true,
            Some("working") => self.background_ok && super::turn_idle(self.turn_file.as_deref()),
            _ => false,
        }
    }

    /// Whether the pane is ready right now (`ready` on a fresh `pane get`).
    async fn ready_now(&self) -> bool {
        self.pane_get()
            .await
            .is_ok_and(|p| self.ready(p["agent_status"].as_str()))
    }

    /// `pane get`'s `result.pane`.
    async fn pane_get(&self) -> Result<serde_json::Value, String> {
        let (code, out, err) = self.herdr(&["pane", "get", &self.pane]).await?;
        if code != 0 {
            return Err(format!("herdr pane get failed ({code}): {err}"));
        }
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&out) else {
            return Err("herdr pane get answered something unreadable".into());
        };
        Ok(v["result"]["pane"].take())
    }

    async fn herdr(&self, args: &[&str]) -> Result<(i32, String, String), String> {
        self.herdr_within(args, self.limit).await
    }

    async fn herdr_within(
        &self,
        args: &[&str],
        limit: Duration,
    ) -> Result<(i32, String, String), String> {
        let envs: Vec<(&str, &str)> = self
            .socket
            .as_deref()
            .map(|s| ("HERDR_SOCKET_PATH", s))
            .into_iter()
            .collect();
        super::run(&self.bin, args, &envs, limit).await
    }
}

#[async_trait]
impl Driver for Herdr {
    fn kind(&self) -> PaneDriver {
        PaneDriver::Herdr
    }

    fn pane(&self) -> &str {
        &self.pane
    }

    async fn usable(&self) -> bool {
        super::resolve_bin(&self.bin).is_some()
    }

    async fn verify(&self, expect: Option<&str>) -> Verify {
        self.check(expect, false).await
    }

    async fn verify_idle(&self, expect: Option<&str>) -> Verify {
        self.check(expect, true).await
    }

    async fn wait_idle(&self, limit: Duration) -> bool {
        // herdr shows `working` for as long as a background subagent runs; with the main
        // turn idle that is ready now, and waiting on herdr would only time out.
        if self.background_ok && self.ready_now().await {
            return true;
        }
        let ms = limit.as_millis().to_string();
        let args = [
            "agent",
            "wait",
            &self.pane,
            "--until",
            "idle",
            "--until",
            "done",
            "--timeout",
            &ms,
        ];
        matches!(
            self.herdr_within(&args, limit + self.limit).await,
            Ok((0, _, _))
        ) || self.ready_now().await
    }

    async fn idle_detail(&self) -> Option<String> {
        let pane = self.pane_get().await.ok()?;
        let status = pane["agent_status"].as_str().unwrap_or("unknown");
        Some(format!("herdr: {status}"))
    }

    async fn prompt(&self, text: &str) -> ResetOutcome {
        // Never `--wait`: a clear never shows `working`, so herdr would report it stalled.
        match self.herdr(&["agent", "prompt", &self.pane, text]).await {
            Ok((0, _, _)) => ResetOutcome::Sent,
            Ok((code, _, err)) => {
                ResetOutcome::Failed(format!("herdr agent prompt failed ({code}): {err}"))
            }
            Err(e) => ResetOutcome::Failed(e),
        }
    }
}
