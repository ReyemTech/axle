//! herdr (verified): `herdr pane get` names the Claude session the pane holds, `herdr agent
//! wait` waits for idle, and `herdr agent prompt <pane> /clear` (never `--wait`: a clear
//! never shows `working`) runs a real `/clear`; the follow-up prompt goes the same way.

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
}

impl Herdr {
    /// `pane get`: the session must be `expect`'s and the agent not blocked (and, with
    /// `idle`, idle).
    async fn check(&self, expect: Option<&str>, idle: bool) -> Verify {
        let (code, out, err) = match self.herdr(&["pane", "get", &self.pane]).await {
            Ok(r) => r,
            Err(e) => return Verify::Unavailable(e),
        };
        if code != 0 {
            return Verify::Unavailable(format!("herdr pane get failed ({code}): {err}"));
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&out) else {
            return Verify::Unavailable("herdr pane get answered something unreadable".into());
        };
        let pane = &v["result"]["pane"];
        if pane["agent_status"].as_str() == Some("blocked") {
            return Verify::Blocked;
        }
        let held = pane["agent_session"]["value"].as_str().map(hash_native);
        match (held, expect) {
            (Some(held), Some(expect)) if held == expect => {
                if idle && pane["agent_status"].as_str() != Some("idle") {
                    Verify::Busy
                } else {
                    Verify::Ok
                }
            }
            _ => Verify::Mismatch,
        }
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
        let ms = limit.as_millis().to_string();
        matches!(
            self.herdr_within(
                &[
                    "agent",
                    "wait",
                    &self.pane,
                    "--until",
                    "idle",
                    "--timeout",
                    &ms
                ],
                limit + self.limit,
            )
            .await,
            Ok((0, _, _))
        )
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
