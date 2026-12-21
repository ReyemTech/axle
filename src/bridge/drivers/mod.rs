//! Pane drivers (session handoff, "Reset"): clear a session in place by typing `/clear`
//! into the terminal pane its harness runs in. herdr is verified (the pane names the
//! harness's own session); tmux is opt-in and unverified (only the pane's process ancestry
//! is checked). A driver types only fixed texts: `/clear`, and for a harness that starts no
//! turn by itself after a clear (Codex fires its SessionStart hook only with the next
//! prompt) the fixed follow-up `text::CLEAR_FOLLOW_UP`. It types only after it verified the
//! pane and waited for it to be idle; any doubt is a refusal, and the server asks the human.

pub mod herdr;
pub mod tmux;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::domain::PaneDriver;

/// How long a driver waits for the pane to go idle before it refuses.
pub const IDLE_WAIT: Duration = Duration::from_secs(30);
/// How long the driver waits after `/clear` before it waits for idle again and types the
/// follow-up: the harness needs a moment to start the fresh session.
pub const FOLLOW_UP_SETTLE: Duration = Duration::from_millis(500);
/// How long the driver waits for the cleared pane to be idle before it types the follow-up;
/// past it the follow-up is skipped (the server falls back to the human).
pub const FOLLOW_UP_WAIT: Duration = Duration::from_secs(5);
/// How long one driver command (`pane get`, `send-keys`, …) may take before it counts as
/// failed and is killed; the idle wait gets its own limit on top.
pub const COMMAND_LIMIT: Duration = Duration::from_secs(10);
/// The most of a driver's error output a report carries.
pub const DETAIL_MAX: usize = 300;

/// Whether the pane holds the session Axle expects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verify {
    Ok,
    /// It holds another session (or none Axle can name).
    Mismatch,
    /// The agent is waiting on a permission prompt or question: never touched.
    Blocked,
    /// The pane holds the session but its agent is not idle (a turn started).
    Busy,
    /// The driver could not tell (missing binary, unreadable answer).
    Unavailable(String),
}

/// How a reset turned out, as the bridge reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetOutcome {
    /// `/clear` was typed; the SessionStart hook confirms it.
    Sent,
    /// Nothing was typed: the pane did not verify or did not go idle.
    Refused(String),
    /// The command to type failed.
    Failed(String),
}

impl ResetOutcome {
    /// `(outcome, detail)` as `POST /v1/handoff/reset` takes them.
    pub fn report(&self) -> (&'static str, Option<String>) {
        match self {
            Self::Sent => ("sent", None),
            Self::Refused(d) => ("refused", Some(cut(d))),
            Self::Failed(d) => ("failed", Some(cut(d))),
        }
    }
}

fn cut(s: &str) -> String {
    s.chars().take(DETAIL_MAX).collect()
}

/// Asks the server, just before typing, whether the reset is still wanted (the owner may
/// have cancelled the handoff while the driver waited).
#[async_trait]
pub trait Authorize: Send + Sync {
    async fn still_wanted(&self) -> bool;
}

/// A terminal pane the harness runs in.
#[async_trait]
pub trait Driver: Send + Sync {
    fn kind(&self) -> PaneDriver;
    fn pane(&self) -> &str;
    /// Whether the driver's binary is there to run.
    async fn usable(&self) -> bool;
    /// Whether the pane still holds the harness session whose id hashes to `expect`.
    async fn verify(&self, expect: Option<&str>) -> Verify;
    /// [`Self::verify`], and the agent is idle right now: the last check before typing.
    async fn verify_idle(&self, expect: Option<&str>) -> Verify;
    /// Waits up to `limit` for the pane's agent to be idle; whether it is.
    async fn wait_idle(&self, limit: Duration) -> bool;
    /// What the pane showed when it did not go idle, for the refusal (herdr's status).
    async fn idle_detail(&self) -> Option<String> {
        None
    }
    /// Submits the fixed `text` as a prompt in the pane.
    async fn prompt(&self, text: &str) -> ResetOutcome;
    /// Types `/clear` into the pane.
    async fn clear(&self) -> ResetOutcome {
        self.prompt("/clear").await
    }
}

/// Where the harness runs, as its SessionStart hook saw it (`<pid>.pane.json`, 0600). Never
/// sent to the server except the driver and pane id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Locator {
    pub driver: PaneDriver,
    pub pane_id: String,
    /// `HERDR_BIN_PATH`.
    #[serde(default)]
    pub bin: Option<PathBuf>,
    /// Which server the pane belongs to: herdr's `HERDR_SOCKET_PATH`, or the tmux socket
    /// path from `$TMUX` (so a pane on a `-L`/`-S` server is reached on that server).
    #[serde(default)]
    pub socket: Option<String>,
}

impl Locator {
    /// The locator in this environment: the innermost multiplexer's pane. tmux started
    /// inside a herdr pane inherits `HERDR_PANE_ID`, but the harness runs in the tmux pane,
    /// so a tmux client (`$TMUX` and `$TMUX_PANE` both set) wins; else herdr's pane, else a
    /// bare `$TMUX_PANE`.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let get = |name: &str| {
            env(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let tmux_socket = get("TMUX").and_then(|t| tmux_socket(&t));
        if let (Some(socket), Some(pane)) = (&tmux_socket, get("TMUX_PANE")) {
            return Some(Self {
                driver: PaneDriver::Tmux,
                pane_id: pane,
                bin: None,
                socket: Some(socket.clone()),
            });
        }
        if let Some(pane) = get("HERDR_PANE_ID") {
            return Some(Self {
                driver: PaneDriver::Herdr,
                pane_id: pane,
                bin: get("HERDR_BIN_PATH").map(PathBuf::from),
                socket: get("HERDR_SOCKET_PATH"),
            });
        }
        get("TMUX_PANE").map(|pane| Self {
            driver: PaneDriver::Tmux,
            pane_id: pane,
            bin: None,
            socket: None,
        })
    }

    /// The driver for this locator, for the harness process `harness_pid`. `background_ok`:
    /// the harness's subagents survive a `/clear` (Claude Code), so a herdr pane `working`
    /// only on them counts as ready once the main turn is idle.
    pub fn driver(
        &self,
        home: Option<&Path>,
        harness_pid: u32,
        background_ok: bool,
    ) -> Box<dyn Driver> {
        let turn_file = home.map(|h| crate::bridge::session_file::turn_path(h, harness_pid));
        match self.driver {
            PaneDriver::Herdr => Box::new(herdr::Herdr {
                bin: self.bin.clone().unwrap_or_else(|| PathBuf::from("herdr")),
                pane: self.pane_id.clone(),
                socket: self.socket.clone(),
                limit: COMMAND_LIMIT,
                turn_file,
                background_ok,
            }),
            PaneDriver::Tmux => Box::new(tmux::Tmux {
                bin: PathBuf::from("tmux"),
                pane: self.pane_id.clone(),
                socket: self.socket.clone(),
                harness_pid,
                turn_file,
                limit: COMMAND_LIMIT,
            }),
        }
    }
}

/// The server socket path in a `$TMUX` value (`<socket path>,<server pid>,<session>`):
/// what `tmux -S` takes, so a server started with `-L <name>` or `-S <path>` is the one
/// addressed. `None` when the value is not of that shape.
pub fn tmux_socket(tmux: &str) -> Option<String> {
    // The path itself may hold commas; the last two fields never do.
    let mut parts = tmux.trim().rsplitn(3, ',');
    let (_session, _pid, path) = (parts.next()?, parts.next()?, parts.next()?);
    (!path.is_empty()).then(|| path.to_string())
}

/// `<home>/.axl/sessions/<harness_pid>.pane.json`.
pub fn pane_path(home: &Path, harness_pid: u32) -> PathBuf {
    crate::bridge::session_file::path(home, harness_pid).with_extension("pane.json")
}

/// The driver for this harness: the hook's `pane.json`, else the bridge's own environment.
pub fn detect(
    home: Option<&Path>,
    harness_pid: u32,
    env: &dyn Fn(&str) -> Option<String>,
    background_ok: bool,
) -> Option<Box<dyn Driver>> {
    locate(home, harness_pid, Locator::from_env(env), background_ok)
}

/// The driver for this harness: the hook's `pane.json`, else `fallback` (the pane the
/// process's environment named, read once at startup).
pub fn locate(
    home: Option<&Path>,
    harness_pid: u32,
    fallback: Option<Locator>,
    background_ok: bool,
) -> Option<Box<dyn Driver>> {
    let from_file = home.and_then(|h| {
        crate::bridge::session_file::read_json::<Locator>(&pane_path(h, harness_pid))
    });
    let locator = from_file.or(fallback)?;
    Some(locator.driver(home, harness_pid, background_ok))
}

/// Verifies the pane, waits for it to be idle, verifies it again, asks the server whether
/// the reset is still wanted, then types `/clear`. Nothing is typed unless every step
/// passed. With a `follow_up` (a fixed text, for a harness that starts no turn by itself
/// after a clear), it then waits briefly for the cleared pane to be idle and submits it; a
/// pane that does not go idle gets no follow-up (it is still `Sent`: the clear happened).
pub async fn run_reset(
    d: &dyn Driver,
    expect: Option<&str>,
    idle_wait: Duration,
    authorize: &dyn Authorize,
    follow_up: Option<&str>,
) -> ResetOutcome {
    let checked = |v: Verify| match v {
        Verify::Ok => None,
        Verify::Mismatch => Some(ResetOutcome::Refused(format!(
            "the {} pane {} does not hold this session",
            d.kind(),
            d.pane()
        ))),
        Verify::Blocked => Some(ResetOutcome::Refused(format!(
            "the {} pane {} is waiting on a prompt or question",
            d.kind(),
            d.pane()
        ))),
        Verify::Busy => Some(ResetOutcome::Refused(format!(
            "the {} pane {} is not idle any more (a turn started)",
            d.kind(),
            d.pane()
        ))),
        Verify::Unavailable(why) => Some(ResetOutcome::Refused(why)),
    };
    if let Some(no) = checked(d.verify(expect).await) {
        return no;
    }
    if !d.wait_idle(idle_wait).await {
        let seen = d
            .idle_detail()
            .await
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        return ResetOutcome::Refused(format!(
            "the {} pane {} did not go idle within {} s{seen}",
            d.kind(),
            d.pane(),
            idle_wait.as_secs()
        ));
    }
    // Again, and idle now: the pane may have changed hands, or a turn may have started,
    // since the wait.
    if let Some(no) = checked(d.verify_idle(expect).await) {
        return no;
    }
    // Last: the handoff may have been cancelled meanwhile.
    if !authorize.still_wanted().await {
        return ResetOutcome::Refused("the reset is no longer wanted (handoff cancelled)".into());
    }
    let cleared = d.clear().await;
    let Some(text) = follow_up.filter(|_| cleared == ResetOutcome::Sent) else {
        return cleared;
    };
    tokio::time::sleep(FOLLOW_UP_SETTLE).await;
    if !d.wait_idle(FOLLOW_UP_WAIT).await {
        return cleared;
    }
    match d.prompt(text).await {
        ResetOutcome::Failed(why) => {
            ResetOutcome::Failed(format!("cleared, but the follow-up prompt failed: {why}"))
        }
        _ => cleared,
    }
}

/// Whether the hooks' turn file `file` says the main turn is idle, settled for
/// `IDLE_SETTLE`. Subagents do not count: Stop reports idle while they run.
pub(crate) fn turn_idle(file: Option<&Path>) -> bool {
    let Some(file) = file else {
        return false;
    };
    matches!(
        crate::bridge::session_file::read_turn_at(file),
        Some((crate::domain::TurnState::Idle, Some(at)))
            if time::OffsetDateTime::now_utc() - at >= crate::shared::protocol::IDLE_SETTLE
    )
}

/// Runs `bin args`, with `envs` added, in its own process group (so it finishes even if
/// the clear restarts this bridge); `(exit code, stdout, first stderr line)`, or why it
/// could not run.
pub(crate) async fn run(
    bin: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    limit: Duration,
) -> Result<(i32, String, String), String> {
    let child = tokio::process::Command::new(bin)
        .args(args)
        .envs(envs.iter().copied())
        .stdin(std::process::Stdio::null())
        .process_group(0)
        // A command past its deadline is killed when its future is dropped.
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(limit, child)
        .await
        .map_err(|_| {
            format!(
                "{} did not finish within {} ms",
                bin.display(),
                limit.as_millis()
            )
        })?
        .map_err(|e| format!("cannot run {}: {e}", bin.display()))?;
    let stderr = String::from_utf8_lossy(&out.stderr)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr,
    ))
}

/// The executable named `bin`: a path as given, else the first match on `PATH`.
pub fn resolve_bin(bin: &Path) -> Option<PathBuf> {
    resolve_bin_in(bin, std::env::var("PATH").ok().as_deref())
}

/// [`resolve_bin`] against the search path `path` (colon-separated) instead of `PATH`.
pub fn resolve_bin_in(bin: &Path, path: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if bin.components().count() > 1 {
        return runnable(bin).then(|| bin.to_path_buf());
    }
    path?
        .split(':')
        .map(|dir| Path::new(dir).join(bin))
        .find(|p| runnable(p))
}
