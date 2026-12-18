//! `axl upgrade`, and the version check interactive commands run first.
//!
//! The check asks the server's `/healthz` for `X-Axl-Server-Version` / `X-Axl-Min-Client`:
//! a client below the minimum fails, an older or newer one gets a one-line notice, anything
//! unknown is silent. `axl upgrade` works out how this binary was installed and prints (and,
//! when asked, runs) the matching upgrade command, then runs the upgraded binary's
//! `axl install --refresh` so harness configs match the new axl.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::flow::Level;
use super::install::{Prompt, RESTART_PREFIX};
use crate::client::ClientError;
use crate::daemon::{NoServiceManager, ServiceControl, ServiceState};
use crate::version::{self, Compat, ServerVersions, VERSION};

/// How long the version check waits for the server before saying nothing.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// The release installer, as `docs/getting-started.md` gives it (what `axl upgrade` shows).
pub const INSTALLER: &str = "curl --proto '=https' --tlsv1.2 -LsSf \
     https://github.com/ReyemTech/axle/releases/latest/download/axle-mcp-installer.sh | sh";

/// What `axl upgrade` runs for the shell installer. Unlike `curl … | sh`, whose status is
/// sh's (a failed download pipes nothing to sh, which exits 0), it downloads to a temp file
/// first and stops on a failed or empty download; the installer's own status is the result.
pub const INSTALLER_SCRIPT: &str = "set -eu
tmp=$(mktemp \"${TMPDIR:-/tmp}/axle-installer.XXXXXX\")
trap 'rm -f \"$tmp\"' EXIT
if ! curl --proto '=https' --tlsv1.2 -fLsS -o \"$tmp\" \
    https://github.com/ReyemTech/axle/releases/latest/download/axle-mcp-installer.sh; then
  echo 'axl upgrade: downloading the installer failed' >&2
  exit 1
fi
if [ ! -s \"$tmp\" ]; then
  echo 'axl upgrade: the downloaded installer is empty' >&2
  exit 1
fi
sh \"$tmp\"";

/// The server's advertised versions, from `GET <url>/healthz`; `None` when it cannot be
/// reached in `CHECK_TIMEOUT` or sends no version headers (a server from before them).
pub async fn server_versions(url: &str) -> Option<ServerVersions> {
    let http = reqwest::Client::builder()
        .default_headers(version::client_headers())
        .timeout(CHECK_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let res = http
        .get(format!("{}/healthz", url.trim_end_matches('/')))
        .send()
        .await
        .ok()?;
    ServerVersions::from_headers(res.headers())
}

/// The version check before an interactive command: `Err` (naming `axl upgrade`) when this
/// axl is below the server's `min_client`, else the notice to print, if any.
pub async fn preflight(url: &str) -> Result<Option<String>, ClientError> {
    let Some(server) = server_versions(url).await else {
        return Ok(None);
    };
    if server.compat() == Some(Compat::TooOld) {
        return Err(ClientError::TooOld(version::too_old_text(
            VERSION,
            url.trim_end_matches('/'),
            &server.min_client,
        )));
    }
    Ok(version::notice(url.trim_end_matches('/'), &server))
}

/// How this `axl` was installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallMethod {
    Homebrew,
    /// The release shell installer (dist), which leaves a receipt.
    Installer,
    /// `cargo install` or `cargo binstall`.
    Cargo,
    Unknown,
}

impl InstallMethod {
    pub fn describe(&self) -> &'static str {
        match self {
            Self::Homebrew => "Homebrew",
            Self::Installer => "the shell installer",
            Self::Cargo => "cargo install",
            Self::Unknown => "an unknown method",
        }
    }

    /// The upgrade command as argv; `None` for an unknown install.
    pub fn command(&self) -> Option<Vec<String>> {
        let argv: &[&str] = match self {
            // Tap-qualified, so another `axle` formula can never be picked.
            Self::Homebrew => &["brew", "upgrade", "reyemtech/tap/axle"],
            Self::Installer => &["sh", "-c", INSTALLER_SCRIPT],
            Self::Cargo => &["cargo", "install", "axle-mcp", "--locked"],
            Self::Unknown => return None,
        };
        Some(argv.iter().map(|s| (*s).to_string()).collect())
    }

    /// The command as a user would type it.
    pub fn display(&self) -> Option<String> {
        match self {
            Self::Installer => Some(INSTALLER.to_string()),
            other => other.command().map(|a| a.join(" ")),
        }
    }
}

/// Works out the install method from the running binary's canonical path. `env` reads
/// `CARGO_HOME` and `XDG_CONFIG_HOME`.
pub fn detect(exe: &Path, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> InstallMethod {
    let path = exe.to_string_lossy();
    if path.contains("/Cellar/")
        || path.starts_with("/opt/homebrew/")
        || path.starts_with("/home/linuxbrew/.linuxbrew/")
    {
        return InstallMethod::Homebrew;
    }
    let set = |k: &str| env(k).filter(|v| !v.trim().is_empty()).map(PathBuf::from);
    let cargo_home = set("CARGO_HOME").unwrap_or_else(|| home.join(".cargo"));
    let bin = cargo_home.join("bin");
    let bin = bin.canonicalize().unwrap_or(bin);
    if exe.parent() != Some(bin.as_path()) {
        return InstallMethod::Unknown;
    }
    let config = set("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    if config
        .join("axle-mcp")
        .join("axle-mcp-receipt.json")
        .is_file()
    {
        return InstallMethod::Installer;
    }
    let lists_us = |file: &str| {
        std::fs::read_to_string(cargo_home.join(file)).is_ok_and(|s| s.contains("\"axle-mcp "))
    };
    if lists_us(".crates.toml") || lists_us(".crates2.json") {
        return InstallMethod::Cargo;
    }
    InstallMethod::Unknown
}

/// Runs the upgrade command with the terminal attached; whether it succeeded.
pub trait CommandRunner {
    fn run(&self, argv: &[String]) -> io::Result<bool>;
    /// Runs `argv` with stdout captured (stderr and stdin stay attached): whether it
    /// succeeded, and what it printed.
    fn capture(&self, argv: &[String]) -> io::Result<(bool, String)>;
}

/// True when `AXL_NO_INSTALL` asks `axl upgrade` to skip `axl install --refresh`: set to
/// anything but empty, `0`, `false` or `no`.
pub fn no_install_env(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("AXL_NO_INSTALL").is_some_and(|v| {
        let v = v.trim().to_ascii_lowercase();
        !matches!(v.as_str(), "" | "0" | "false" | "no")
    })
}

pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, argv: &[String]) -> io::Result<bool> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::other("empty command"))?;
        Ok(std::process::Command::new(prog)
            .args(args)
            .status()?
            .success())
    }

    fn capture(&self, argv: &[String]) -> io::Result<(bool, String)> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::other("empty command"))?;
        let out = std::process::Command::new(prog)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .output()?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ))
    }
}

pub struct UpgradeArgs {
    /// Run the command without asking.
    pub yes: bool,
    /// Skip `axl install --refresh` after the upgrade (`--no-install`, `AXL_NO_INSTALL=1`).
    pub no_install: bool,
    /// Where the upgraded `axl` is, to run its `install --refresh` (never this process's
    /// own code: the new binary writes the new config).
    pub new_axl: PathBuf,
}

/// How the post-upgrade `axl install --refresh` went.
#[derive(Debug, PartialEq, Eq)]
enum Refresh {
    /// Ran; these harnesses (display names) changed.
    Changed(Vec<String>),
    Skipped,
    /// Did not finish; these harnesses had changed before it stopped.
    Failed(Vec<String>),
}

pub struct UpgradeEnv<'a> {
    pub method: InstallMethod,
    /// Both stdin and stdout are a terminal: the question can be asked.
    pub interactive: bool,
    pub prompt: &'a dyn Prompt,
    pub out: &'a mut dyn Write,
    pub runner: &'a dyn CommandRunner,
    /// This machine's background service, to remind about a restart when it is installed.
    pub service: &'a dyn Fn() -> Result<Box<dyn ServiceControl>, NoServiceManager>,
    /// The configured server and what it advertises, when it answered.
    pub server: Option<(String, ServerVersions)>,
}

/// What `axl upgrade` did.
#[derive(Debug, PartialEq, Eq)]
pub enum UpgradeOutcome {
    Upgraded,
    /// Printed the command (or the instructions) and ran nothing.
    Printed,
    Failed,
}

pub fn upgrade(env: &mut UpgradeEnv<'_>, args: UpgradeArgs) -> io::Result<UpgradeOutcome> {
    let f = super::flow::current();
    f.intro("axl upgrade");
    f.try_say(env.out, Level::Info, format!("This axl is {VERSION}."))?;
    if let Some((url, server)) = &env.server {
        f.try_say(
            env.out,
            Level::Info,
            format!(
                "The server at {url} runs axl {} and accepts clients from {}.",
                server.version, server.min_client
            ),
        )?;
    }
    let (Some(argv), Some(shown)) = (env.method.command(), env.method.display()) else {
        let ways = format!(
            "  Homebrew:         brew upgrade reyemtech/tap/axle\n  Shell installer:  \
             {INSTALLER}\n  cargo:            cargo install axle-mcp --locked\n  From source:      \
             git pull && cargo build --release"
        );
        if f.styled() {
            f.extra(
                Level::Warning,
                "Could not tell how this axl was installed. Upgrade it the way you installed it:",
            );
            f.note(env.out, "Upgrade commands", &ways, "");
            f.outro("Nothing was run");
        } else {
            writeln!(
                env.out,
                "Could not tell how this axl was installed. Upgrade it the way you installed it:"
            )?;
            writeln!(env.out, "{ways}")?;
        }
        return Ok(UpgradeOutcome::Printed);
    };
    if f.styled() {
        f.extra(
            Level::Step,
            format!(
                "Installed with {}. Upgrade command:\n{shown}",
                env.method.describe()
            ),
        );
    } else {
        writeln!(
            env.out,
            "Installed with {}. Upgrade command:",
            env.method.describe()
        )?;
        writeln!(env.out, "  {shown}")?;
    }
    let run = if args.yes {
        true
    } else if env.interactive {
        env.prompt
            .choose("Run it now?", &["yes, run it", "no, just print it"])?
            == 0
    } else {
        writeln!(env.out, "Run it yourself, or re-run `axl upgrade --yes`.")?;
        false
    };
    if !run {
        f.outro("Nothing was run");
        return Ok(UpgradeOutcome::Printed);
    }
    env.out.flush()?;
    // The command draws on the terminal itself, so no spinner here.
    f.extra(Level::Step, format!("Running {shown}"));
    match env.runner.run(&argv) {
        Ok(true) => {}
        Ok(false) => {
            f.try_say(
                env.out,
                Level::Error,
                "The upgrade failed, so axl was not upgraded; see the output above.",
            )?;
            f.outro_cancel("Not upgraded");
            return Ok(UpgradeOutcome::Failed);
        }
        Err(e) => {
            f.try_say(
                env.out,
                Level::Error,
                format!(
                    "Could not run `{}` ({e}), so axl was not upgraded.",
                    argv[0]
                ),
            )?;
            f.outro_cancel("Not upgraded");
            return Ok(UpgradeOutcome::Failed);
        }
    }
    f.try_say(env.out, Level::Success, "Upgraded.")?;
    let refresh = if args.no_install {
        Refresh::Skipped
    } else {
        refresh(env, &args.new_axl)?
    };
    let service = (env.service)()
        .ok()
        .filter(|ctl| ctl.status().ok() == Some(ServiceState::Running));
    if let Some(service) = service {
        let spinner = f.spinner("Restarting this machine's background service");
        match service.restart() {
            Ok(()) => {
                spinner.stop("Background service: restarted");
                f.try_say(
                    env.out,
                    Level::Success,
                    "This machine's background service restarted.",
                )?
            }
            Err(e) => {
                spinner.error("Background service: not restarted");
                f.try_say(
                    env.out,
                    Level::Warning,
                    format!(
                        "The package upgrade succeeded, but the background service could not be restarted ({e}); run `axl service restart` manually."
                    ),
                )?
            }
        }
    }
    let closing = match refresh {
        Refresh::Changed(names) if !names.is_empty() => format!(
            "Harness configs changed. Restart these harness sessions to load the new axl: {}.",
            names.join(", ")
        ),
        Refresh::Changed(_) => "No harness changes. Running sessions switch to the new axl in \
             place within about a minute on Unix; restart a session only on other platforms, \
             with AXL_BRIDGE_AUTO_REEXEC=off, or if its Axle tools look stale."
            .to_string(),
        Refresh::Skipped => "Skipped `axl install --refresh` (--no-install or AXL_NO_INSTALL); \
             run it to update harness configs. Restart sessions to pick up the new axl."
            .to_string(),
        Refresh::Failed(names) if !names.is_empty() => format!(
            "Restart these harness sessions to load the new axl: {}; restart the rest once \
             harness configs are refreshed.",
            names.join(", ")
        ),
        Refresh::Failed(_) => {
            "Restart sessions to pick up the new axl once harness configs are refreshed."
                .to_string()
        }
    };
    if f.styled() {
        f.outro(closing);
    } else {
        writeln!(env.out, "{closing}")?;
    }
    Ok(UpgradeOutcome::Upgraded)
}

/// Runs the upgraded binary's `install --refresh`, echoing what it prints except the restart
/// line, which `upgrade` turns into its own closing message. A failure is a warning: the
/// upgrade itself succeeded.
fn refresh(env: &mut UpgradeEnv<'_>, new_axl: &Path) -> io::Result<Refresh> {
    let f = super::flow::current();
    let argv = vec![
        new_axl.to_string_lossy().into_owned(),
        "install".to_string(),
        "--refresh".to_string(),
    ];
    if !f.styled() {
        writeln!(
            env.out,
            "Refreshing harness configs with the new axl ({} install --refresh):",
            new_axl.display()
        )?;
        env.out.flush()?;
    }
    let spinner = f.spinner(format!(
        "Refreshing harness configs ({} install --refresh)",
        new_axl.display()
    ));
    let (ok, text) = match env.runner.capture(&argv) {
        Ok(r) => r,
        Err(e) => {
            spinner.error("Harness configs: not refreshed");
            f.try_say(
                env.out,
                Level::Warning,
                format!(
                    "warning: could not run {} ({e}); run `axl install --refresh` yourself.",
                    new_axl.display()
                ),
            )?;
            return Ok(Refresh::Failed(Vec::new()));
        }
    };
    if ok {
        spinner.stop("Harness configs: refreshed");
    } else {
        spinner.error("Harness configs: refresh did not finish");
    }
    let mut names = Vec::new();
    let mut echoed = Vec::new();
    for line in text.lines() {
        match line.strip_prefix(RESTART_PREFIX) {
            Some(list) => names.extend(
                list.split(',')
                    .map(|n| n.trim().to_string())
                    .filter(|n| !n.is_empty()),
            ),
            None if f.styled() => echoed.push(line),
            None => writeln!(env.out, "  {line}")?,
        }
    }
    if !echoed.is_empty() {
        f.extra(Level::Info, echoed.join("\n"));
    }
    if !ok {
        f.try_say(
            env.out,
            Level::Warning,
            "warning: `axl install --refresh` did not finish cleanly (see above); the upgrade \
             itself succeeded. Fix what it reports, then run `axl install --refresh`.",
        )?;
        return Ok(Refresh::Failed(names));
    }
    Ok(Refresh::Changed(names))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("axl-upgrade-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p.canonicalize().unwrap())
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn homebrew_paths() {
        let home = Path::new("/Users/me");
        for exe in [
            "/opt/homebrew/Cellar/axle/0.1.3/bin/axl",
            "/usr/local/Cellar/axle/0.1.3/bin/axl",
            "/home/linuxbrew/.linuxbrew/Cellar/axle/0.1.3/bin/axl",
            "/opt/homebrew/bin/axl",
        ] {
            assert_eq!(
                detect(Path::new(exe), home, &no_env),
                InstallMethod::Homebrew,
                "{exe}"
            );
        }
    }

    #[test]
    fn cargo_home_with_a_receipt_is_the_installer() {
        let home = Tmp::new();
        let bin = home.0.join(".cargo").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("axl");
        assert_eq!(detect(&exe, &home.0, &no_env), InstallMethod::Unknown);
        let receipt = home.0.join(".config").join("axle-mcp");
        std::fs::create_dir_all(&receipt).unwrap();
        std::fs::write(receipt.join("axle-mcp-receipt.json"), "{}").unwrap();
        assert_eq!(detect(&exe, &home.0, &no_env), InstallMethod::Installer);
    }

    #[test]
    fn xdg_config_home_moves_the_receipt() {
        let home = Tmp::new();
        let bin = home.0.join(".cargo").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let xdg = home.0.join("xdg");
        std::fs::create_dir_all(xdg.join("axle-mcp")).unwrap();
        std::fs::write(xdg.join("axle-mcp").join("axle-mcp-receipt.json"), "{}").unwrap();
        let x = xdg.to_string_lossy().into_owned();
        let env = move |k: &str| (k == "XDG_CONFIG_HOME").then(|| x.clone());
        assert_eq!(
            detect(&bin.join("axl"), &home.0, &env),
            InstallMethod::Installer
        );
    }

    #[test]
    fn crates_lists_mean_cargo_install() {
        for (file, text) in [
            (
                ".crates.toml",
                "[v1]\n\"axle-mcp 0.1.3 (registry+https://github.com/rust-lang/crates.io-index)\" = [\"axl\"]\n",
            ),
            (
                ".crates2.json",
                "{\"installs\":{\"axle-mcp 0.1.3 (registry+https://github.com/rust-lang/crates.io-index)\":{}}}",
            ),
        ] {
            let home = Tmp::new();
            let cargo = home.0.join("custom-cargo");
            std::fs::create_dir_all(cargo.join("bin")).unwrap();
            std::fs::write(cargo.join(file), text).unwrap();
            let c = cargo.to_string_lossy().into_owned();
            let env = move |k: &str| (k == "CARGO_HOME").then(|| c.clone());
            assert_eq!(
                detect(&cargo.join("bin").join("axl"), &home.0, &env),
                InstallMethod::Cargo,
                "{file}"
            );
            // Without CARGO_HOME pointing there, it is not cargo's bin.
            assert_eq!(
                detect(&cargo.join("bin").join("axl"), &home.0, &no_env),
                InstallMethod::Unknown,
                "{file}"
            );
        }
    }

    #[test]
    fn other_crates_do_not_count() {
        let home = Tmp::new();
        let cargo = home.0.join(".cargo");
        std::fs::create_dir_all(cargo.join("bin")).unwrap();
        std::fs::write(
            cargo.join(".crates.toml"),
            "[v1]\n\"ripgrep 14.0.0 (registry+x)\" = [\"rg\"]\n",
        )
        .unwrap();
        assert_eq!(
            detect(&cargo.join("bin").join("axl"), &home.0, &no_env),
            InstallMethod::Unknown
        );
    }

    #[test]
    fn source_builds_are_unknown() {
        let home = Path::new("/Users/me");
        for exe in ["/Users/me/code/axle/target/release/axl", "/usr/bin/axl"] {
            assert_eq!(
                detect(Path::new(exe), home, &no_env),
                InstallMethod::Unknown,
                "{exe}"
            );
        }
    }

    #[test]
    fn commands_per_method() {
        assert_eq!(
            InstallMethod::Homebrew.display().unwrap(),
            "brew upgrade reyemtech/tap/axle"
        );
        assert_eq!(
            InstallMethod::Cargo.display().unwrap(),
            "cargo install axle-mcp --locked"
        );
        assert_eq!(InstallMethod::Installer.display().unwrap(), INSTALLER);
        assert_eq!(
            InstallMethod::Installer.command().unwrap()[..2],
            ["sh".to_string(), "-c".to_string()]
        );
        assert_eq!(InstallMethod::Unknown.command(), None);
    }

    /// Runs `INSTALLER_SCRIPT` with a fake `curl` first on `PATH` that behaves as `mode`.
    fn installer_with_fake_curl(mode: &str) -> (bool, String) {
        let dir = Tmp::new();
        let bin = dir.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // Writes `$FAKE_BODY` to the `-o` file, or fails.
        let curl = "#!/bin/sh
out=
while [ $# -gt 0 ]; do
  if [ \"$1\" = -o ]; then out=$2; shift; fi
  shift
done
case \"$FAKE_CURL\" in
  fail) echo 'curl: (22) 404' >&2; exit 22 ;;
  *) printf '%s' \"$FAKE_BODY\" > \"$out\" ;;
esac
";
        let path = bin.join("curl");
        std::fs::write(&path, curl).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let body = match mode {
            "empty" => "",
            "installer_fails" => "echo installing; exit 3",
            _ => "echo installed",
        };
        let out = std::process::Command::new("sh")
            .args(["-c", INSTALLER_SCRIPT])
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("TMPDIR", &dir.0)
            .env("FAKE_CURL", mode)
            .env("FAKE_BODY", body)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    #[test]
    fn installer_failures_are_failures() {
        let (ok, err) = installer_with_fake_curl("fail");
        assert!(!ok);
        assert!(err.contains("downloading the installer failed"), "{err}");
        let (ok, err) = installer_with_fake_curl("empty");
        assert!(!ok);
        assert!(err.contains("empty"), "{err}");
        let (ok, _) = installer_with_fake_curl("installer_fails");
        assert!(!ok, "the installer's own exit status is the result");
        let (ok, err) = installer_with_fake_curl("ok");
        assert!(ok, "{err}");
    }

    #[test]
    fn the_system_runner_reports_exit_status() {
        let argv = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert!(
            !SystemCommandRunner
                .run(&argv(&["sh", "-c", "exit 3"]))
                .unwrap()
        );
        assert!(SystemCommandRunner.run(&argv(&["true"])).unwrap());
        assert!(
            SystemCommandRunner
                .run(&argv(&["axl-no-such-program-xyz"]))
                .is_err(),
            "a missing brew or cargo is an error, not a success"
        );
    }
}
