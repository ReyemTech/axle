//! tmux (opt-in, unverified): the pane's process must be the harness or one of its
//! ancestors (tmux cannot name the Claude session), the hooks' turn file must say idle, and
//! `send-keys` types `/clear` (or the follow-up prompt) then Enter.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;

use super::{Driver, ResetOutcome, Verify};
use crate::bridge::session_file::read_turn_at;
use crate::domain::{PaneDriver, TurnState};

pub struct Tmux {
    pub bin: PathBuf,
    pub pane: String,
    /// The tmux server's socket path (from `$TMUX`), passed as `-S` so a pane on a named
    /// (`-L`) or custom (`-S`) server is found; `None` is the default server.
    pub socket: Option<String>,
    /// The harness process the bridge runs under.
    pub harness_pid: u32,
    /// The hooks' turn file for that process.
    pub turn_file: Option<PathBuf>,
    /// The deadline of each command (`COMMAND_LIMIT`).
    pub limit: Duration,
}

impl Tmux {
    /// `args`, after `-S <socket>` when the pane is on a non-default server.
    fn argv<'a>(&'a self, args: &[&'a str]) -> Vec<&'a str> {
        let mut out = Vec::with_capacity(args.len() + 2);
        if let Some(socket) = &self.socket {
            out.extend(["-S", socket.as_str()]);
        }
        out.extend_from_slice(args);
        out
    }

    /// Whether the hooks' turn file says idle, settled for `IDLE_SETTLE`.
    fn idle_now(&self) -> bool {
        let Some(file) = &self.turn_file else {
            return false;
        };
        matches!(
            read_turn_at(file),
            Some((TurnState::Idle, Some(at)))
                if time::OffsetDateTime::now_utc() - at >= crate::shared::protocol::IDLE_SETTLE
        )
    }

    /// The pane's process id, as tmux reports it.
    async fn pane_pid(&self) -> Result<u32, String> {
        let (code, out, err) = super::run(
            &self.bin,
            &self.argv(&["display-message", "-p", "-t", &self.pane, "#{pane_pid}"]),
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

    /// The pane check, and the hooks' turn file says idle (settled) right now.
    async fn verify_idle(&self, expect: Option<&str>) -> Verify {
        match self.verify(expect).await {
            Verify::Ok if self.idle_now() => Verify::Ok,
            Verify::Ok => Verify::Busy,
            other => other,
        }
    }

    /// The hooks' turn file says idle, and has for `IDLE_SETTLE`.
    async fn wait_idle(&self, limit: Duration) -> bool {
        if self.turn_file.is_none() {
            return false;
        }
        let until = std::time::Instant::now() + limit;
        loop {
            if self.idle_now() {
                return true;
            }
            if std::time::Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn prompt(&self, text: &str) -> ResetOutcome {
        for keys in [&["-l", text][..], &["Enter"][..]] {
            let mut args = self.argv(&["send-keys", "-t", self.pane.as_str()]);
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
