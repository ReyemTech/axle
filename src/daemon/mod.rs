//! Running `axl serve` (or the fleet node daemon, `axl node run`, or the local review worker,
//! `axl reviewer`) as a per-user background
//! service: a launchd agent on macOS, a systemd user unit on Linux. Every command goes through a [`Runner`], so tests record
//! what would run instead of touching the real service manager.

pub mod launchd;
pub mod systemd;

use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::client::{AxlDir, ClientError, load_config, save_config};

pub use launchd::{Launchd, launchd_plist, plist_path, plist_path_for};
pub use systemd::{Systemd, systemd_unit, unit_path, unit_path_for};

pub const DEFAULT_PORT: u16 = 7420;
pub const LABEL: &str = "com.reyemtech.axle";
pub const UNIT_NAME: &str = "axle.service";
pub const NODE_LABEL: &str = "com.reyemtech.axle.node";
pub const NODE_UNIT_NAME: &str = "axle-node.service";
pub const REVIEWER_LABEL: &str = "com.reyemtech.axle.reviewer";
pub const REVIEWER_UNIT_NAME: &str = "axle-reviewer.service";

/// Which unit: the server (`axl serve`), the fleet node daemon (`axl node run`) or the local
/// review worker (`axl reviewer`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnitKind {
    #[default]
    Server,
    Node,
    Reviewer,
}

impl UnitKind {
    /// The launchd label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Server => LABEL,
            Self::Node => NODE_LABEL,
            Self::Reviewer => REVIEWER_LABEL,
        }
    }

    /// The systemd unit file name.
    pub fn unit_name(self) -> &'static str {
        match self {
            Self::Server => UNIT_NAME,
            Self::Node => NODE_UNIT_NAME,
            Self::Reviewer => REVIEWER_UNIT_NAME,
        }
    }

    /// The arguments after `axl`.
    pub fn args(self) -> &'static [&'static str] {
        match self {
            Self::Server => &["serve"],
            Self::Node => &["node", "run"],
            Self::Reviewer => &["reviewer"],
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Server => "Axle coordination server",
            Self::Node => "Axle fleet node",
            Self::Reviewer => "Axle local reviewer",
        }
    }

    /// The log file name under `~/.axl/logs`.
    pub fn log_name(self) -> &'static str {
        match self {
            Self::Server => "axl.log",
            Self::Node => "node.log",
            Self::Reviewer => "reviewer.log",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("port {0} is in use; pick another with --port")]
    PortInUse(u16),
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Client(#[from] ClientError),
    /// A service-manager command that ran and failed.
    #[error("`{command}` failed: {detail}")]
    Command { command: String, detail: String },
}

/// What the service manager says about the unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    Running,
}

/// Everything a unit file needs.
#[derive(Clone, Debug, Default)]
pub struct UnitSpec {
    pub axl: PathBuf,
    pub home: PathBuf,
    pub port: u16,
    pub kind: UnitKind,
    /// The node and reviewer units' `PATH` (the installing shell's), so the daemon finds `claude`,
    /// `codex`, `git` and `gh`; launchd and systemd start units with a bare one.
    pub path: Option<String>,
}

impl UnitSpec {
    /// The fleet node unit for `axl` under `home`, with `path` as its `PATH`.
    pub fn node(axl: PathBuf, home: PathBuf, path: Option<String>) -> Self {
        Self {
            axl,
            home,
            kind: UnitKind::Node,
            path,
            ..Self::default()
        }
    }

    pub fn env(&self) -> Vec<(&'static str, String)> {
        match self.kind {
            UnitKind::Server => vec![
                (
                    "DATABASE_URL",
                    format!("sqlite://{}/.axl/axl.db", self.home.display()),
                ),
                ("AXL_BIND", format!("127.0.0.1:{}", self.port)),
                ("AXL_UI_AUTH", "auto".to_string()),
            ],
            UnitKind::Node | UnitKind::Reviewer => {
                self.path.iter().map(|p| ("PATH", p.clone())).collect()
            }
        }
    }

    pub fn log_path(&self) -> PathBuf {
        self.home
            .join(".axl")
            .join("logs")
            .join(self.kind.log_name())
    }
}

/// Runs an external program. Tests substitute a recorder.
pub trait Runner {
    fn run(&self, prog: &str, args: &[&str]) -> io::Result<Output>;
}

pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, prog: &str, args: &[&str]) -> io::Result<Output> {
        Command::new(prog).args(args).output()
    }
}

pub trait ServiceControl {
    fn install(&self, spec: &UnitSpec) -> Result<(), DaemonError>;
    fn uninstall(&self) -> Result<(), DaemonError>;
    fn start(&self) -> Result<(), DaemonError>;
    fn stop(&self) -> Result<(), DaemonError>;
    fn restart(&self) -> Result<(), DaemonError>;
    fn status(&self) -> Result<ServiceState, DaemonError>;
}

/// No launchd and no usable systemd user session: say how to run in the foreground.
#[derive(Debug)]
pub struct NoServiceManager {
    pub home: PathBuf,
    pub port: u16,
}

impl std::fmt::Display for NoServiceManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no service manager found (launchd, or a systemd user session). \
             Run the server in the foreground instead:\n  \
             DATABASE_URL=sqlite://{}/.axl/axl.db AXL_BIND=127.0.0.1:{} axl serve",
            self.home.display(),
            self.port
        )
    }
}

impl std::error::Error for NoServiceManager {}

/// The service manager for this machine.
pub fn platform(
    home: &Path,
    runner: Box<dyn Runner>,
) -> Result<Box<dyn ServiceControl>, NoServiceManager> {
    platform_for(std::env::consts::OS, home, runner)
}

/// As [`platform`], for a named OS (`"macos"`, `"linux"`), so tests need not run on it.
pub fn platform_for(
    os: &str,
    home: &Path,
    runner: Box<dyn Runner>,
) -> Result<Box<dyn ServiceControl>, NoServiceManager> {
    platform_unit(os, home, runner, UnitKind::Server)
}

/// As [`platform_for`], for the unit `kind`.
pub fn platform_unit(
    os: &str,
    home: &Path,
    runner: Box<dyn Runner>,
    kind: UnitKind,
) -> Result<Box<dyn ServiceControl>, NoServiceManager> {
    match os {
        "macos" => Ok(Box::new(Launchd::new(home, runner, uid()).for_unit(kind))),
        "linux" if Systemd::available(runner.as_ref()) => {
            Ok(Box::new(Systemd::new(home, runner).for_unit(kind)))
        }
        _ => Err(NoServiceManager {
            home: home.to_path_buf(),
            port: DEFAULT_PORT,
        }),
    }
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// True when nothing is listening on `127.0.0.1:<port>`.
pub fn port_free(port: u16) -> bool {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).is_ok()
}

/// Installs and starts the unit. The one place that checks the port (skipped only when
/// the service is already running on that very port, since it is then the one holding
/// it; a changed port is checked before anything is rewritten or restarted) and records
/// a non-default port in `config.toml`.
pub fn install_unit(
    ctl: &dyn ServiceControl,
    dir: &AxlDir,
    spec: &UnitSpec,
) -> Result<(), DaemonError> {
    let running = matches!(ctl.status(), Ok(ServiceState::Running));
    // The port the running service holds now: the saved one, else the default.
    let current = load_config(dir)?.port.unwrap_or(DEFAULT_PORT);
    let holds_it = running && current == spec.port;
    if !holds_it && !port_free(spec.port) {
        return Err(DaemonError::PortInUse(spec.port));
    }
    dir.ensure()?;
    std::fs::create_dir_all(dir.logs_dir())?;
    ctl.install(spec)?;
    save_port(dir, spec.port)?;
    Ok(())
}

/// Installs and starts the node or reviewer unit: no port (neither listens on one).
pub fn install_node_unit(
    ctl: &dyn ServiceControl,
    dir: &AxlDir,
    spec: &UnitSpec,
) -> Result<(), DaemonError> {
    dir.ensure()?;
    std::fs::create_dir_all(dir.logs_dir())?;
    ctl.install(spec)
}

/// Load-modify-save, so a server URL the user chose for a remote server survives.
fn save_port(dir: &AxlDir, port: u16) -> Result<(), ClientError> {
    let mut cfg = load_config(dir)?;
    if port != DEFAULT_PORT {
        cfg.port = Some(port);
        // A remote server the user logged in to stays; only unset or loopback URLs move.
        if cfg.server_url.as_deref().is_none_or(is_local_url) {
            cfg.server_url = Some(format!("http://127.0.0.1:{port}"));
        }
    } else if let Some(old) = cfg.port.take() {
        if cfg.server_url.as_deref() == Some(&format!("http://127.0.0.1:{old}")) {
            cfg.server_url = None;
        }
    } else {
        return Ok(());
    }
    save_config(dir, &cfg)
}

/// True for `http://127.0.0.1[:port]` and `http://localhost[:port]` (any path).
fn is_local_url(url: &str) -> bool {
    crate::client::url::parse_server(url)
        .is_some_and(|u| u.scheme() == "http" && crate::client::url::is_loopback(&u))
}

/// Deletes `axl.db` and its `-wal` / `-shm` companions, and nothing else (a user's
/// `axl.db.bak` stays).
pub fn purge_db(dir: &AxlDir) -> io::Result<()> {
    for name in ["axl.db", "axl.db-wal", "axl.db-shm"] {
        match std::fs::remove_file(dir.root.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Runs a command and turns a spawn error or non-zero exit into a [`DaemonError`].
pub(crate) fn run_ok(
    runner: &dyn Runner,
    prog: &str,
    args: &[&str],
) -> Result<Output, DaemonError> {
    let out = runner.run(prog, args)?;
    if out.status.success() {
        Ok(out)
    } else {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(DaemonError::Command {
            command: format!("{prog} {}", args.join(" ")),
            detail: if detail.is_empty() {
                out.status.to_string()
            } else {
                detail
            },
        })
    }
}
