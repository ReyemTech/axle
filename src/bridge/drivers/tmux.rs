//! tmux (opt-in, unverified): the pane's process must be the harness or one of its
//! ancestors (tmux cannot name the Claude session), the hooks' turn file must say idle, and
//! `send-keys` types `/clear` then Enter.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;

use super::{Driver, ResetOutcome, Verify};
use crate::bridge::session_file::read_turn_at;
use crate::domain::{PaneDriver, TurnState};

pub struct Tmux {
    pub bin: PathBuf,
    pub pane: String,
    /// The harness process the bridge runs under.
    pub harness_pid: u32,
    /// The hooks' turn file for that process.
    pub turn_file: Option<PathBuf>,
    /// The deadline of each command (`COMMAND_LIMIT`).
    pub limit: Duration,
}

impl Tmux {
    /// The pane's process id, as tmux reports it.
    async fn pane_pid(&self) -> Result<u32, String> {
        let (code, out, err) = super::run(
            &self.bin,
            &["display-message", "-p", "-t", &self.pane, "#{pane_pid}"],
            &[],
            self.limit,
        )
        .await?;
        if code != 0 {
            return Err(format!("tmux display-message failed ({code}): {err}"));
        }
        out.trim()
            .parse()
            .map_err(|_| "tmux named no pane process".to_string())
    }
}

/// Whether `ancestor` is `pid` or one of its ancestors (pid 1 never counts: it is everyone's).
async fn is_ancestor(ancestor: u32, mut pid: u32, limit: Duration) -> bool {
    if ancestor <= 1 {
        return false;
    }
    for _ in 0..64 {
        if pid == ancestor {
            return true;
        }
        if pid <= 1 {
            return false;
        }
        let Ok((0, out, _)) = super::run(
            std::path::Path::new("ps"),
            &["-o", "ppid=", "-p", &pid.to_string()],
            &[],
            limit,
        )
        .await
        else {
            return false;
        };
        match out.trim().parse() {
            Ok(parent) => pid = parent,
            Err(_) => return false,
        }
    }
    false
}

#[async_trait]
impl Driver for Tmux {
    fn kind(&self) -> PaneDriver {
        PaneDriver::Tmux
    }

    fn pane(&self) -> &str {
        &self.pane
    }

    async fn usable(&self) -> bool {
        super::resolve_bin(&self.bin).is_some()
    }

    /// tmux cannot name the session: `expect` is not checked, only that the pane's process
    /// is the harness or an ancestor of it (one reason tmux is opt-in).
    async fn verify(&self, _expect: Option<&str>) -> Verify {
        match self.pane_pid().await {
            Ok(pid) if is_ancestor(pid, self.harness_pid, self.limit).await => Verify::Ok,
            Ok(_) => Verify::Mismatch,
            Err(e) => Verify::Unavailable(e),
        }
    }

    /// The hooks' turn file says idle, and has for `IDLE_SETTLE`.
    async fn wait_idle(&self, limit: Duration) -> bool {
        let Some(file) = &self.turn_file else {
            return false;
        };
        let settle = crate::service::wake::IDLE_SETTLE;
        let until = std::time::Instant::now() + limit;
        loop {
            if let Some((TurnState::Idle, Some(at))) = read_turn_at(file)
                && time::OffsetDateTime::now_utc() - at >= settle
            {
                return true;
            }
            if std::time::Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn clear(&self) -> ResetOutcome {
        for keys in [&["-l", "/clear"][..], &["Enter"][..]] {
            let mut args = vec!["send-keys", "-t", self.pane.as_str()];
            args.extend_from_slice(keys);
            match super::run(&self.bin, &args, &[], self.limit).await {
                Ok((0, _, _)) => {}
                Ok((code, _, err)) => {
                    return ResetOutcome::Failed(format!("tmux send-keys failed ({code}): {err}"));
                }
                Err(e) => return ResetOutcome::Failed(e),
            }
        }
        ResetOutcome::Sent
    }
}
