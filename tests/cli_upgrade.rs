//! The client side of the version handshake: the check interactive commands run first, a
//! 426 from the API, and `axl upgrade`.

use crate::common;

use std::cell::RefCell;
use std::future::IntoFuture;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axle::cli::install::Prompt;
use axle::cli::upgrade::{
    CommandRunner, InstallMethod, UpgradeArgs, UpgradeEnv, UpgradeOutcome, preflight,
    server_versions, upgrade,
};
use axle::client::{Api, ClientError};
use axle::daemon::{DaemonError, NoServiceManager, ServiceControl, ServiceState, UnitSpec};
use axle::version::{ServerVersions, VERSION};
use axum::http::StatusCode;
use serde_json::json;

/// A server whose every reply is `status` with the given version headers (`None`: none).
async fn fake(status: StatusCode, versions: Option<(&'static str, &'static str)>) -> String {
    let app = axum::Router::new().fallback(move || async move {
        let mut res = axum::response::IntoResponse::into_response((
            status,
            axum::Json(json!({"error": "client_too_old", "min_client": "99.0.0"})),
        ));
        if let Some((server, min)) = versions {
            let h = res.headers_mut();
            h.insert("x-axl-server-version", server.parse().unwrap());
            h.insert("x-axl-min-client", min.parse().unwrap());
        }
        res
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

#[tokio::test]
async fn preflight_cases() {
    // Same version: nothing to say.
    let same = fake(StatusCode::OK, Some((VERSION, "0.0.1"))).await;
    assert_eq!(preflight(&same).await.unwrap(), None);
    // The server is newer, still compatible: a notice naming axl upgrade.
    let newer = fake(StatusCode::OK, Some(("999.0.0", "0.0.1"))).await;
    let n = preflight(&newer).await.unwrap().unwrap();
    assert!(n.contains("axl upgrade") && n.contains("999.0.0"), "{n}");
    assert!(!n.contains('\n'), "one line: {n}");
    // The server is older: suggest upgrading it, never block.
    let older = fake(StatusCode::OK, Some(("0.0.1", "0.0.1"))).await;
    let n = preflight(&older).await.unwrap().unwrap();
    assert!(n.contains("upgrading the server"), "{n}");
    // Below min_client: an error naming axl upgrade.
    let strict = fake(StatusCode::OK, Some(("999.0.0", "999.0.0"))).await;
    let e = preflight(&strict).await.unwrap_err();
    assert!(matches!(e, ClientError::TooOld(_)), "{e:?}");
    assert!(e.to_string().contains("axl upgrade"), "{e}");
    // No headers (a server from before the handshake) or no server: silent.
    let old = fake(StatusCode::OK, None).await;
    assert_eq!(preflight(&old).await.unwrap(), None);
    assert_eq!(preflight("http://127.0.0.1:9").await.unwrap(), None);
    assert_eq!(server_versions("http://127.0.0.1:9").await, None);
}

#[tokio::test]
async fn api_turns_426_into_too_old() {
    let url = fake(StatusCode::UPGRADE_REQUIRED, Some(("99.0.0", "99.0.0"))).await;
    let e = Api::new(&url).whoami("tok").await.unwrap_err();
    assert!(matches!(e, ClientError::TooOld(_)), "{e:?}");
    let text = e.to_string();
    assert!(
        text.contains("axl upgrade") && text.contains("99.0.0"),
        "{text}"
    );
}

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-upgrade-cli-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn axl(home: &TempHome, server: &str, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_axl"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home.0)
        .env("AXL_SERVER_URL", server)
        .output()
        .unwrap()
}

/// Like the real server: every reply carries the version headers, and `/v1` and `/mcp`
/// answer 426 when the client's `X-Axl-Client-Version` is below `min`. Everything else is
/// `200 {}`.
async fn server_like(version: &'static str, min: &'static str) -> String {
    use axum::http::{HeaderMap, Uri};
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| async move {
        let client = headers
            .get("x-axl-client-version")
            .and_then(|v| v.to_str().ok())
            .and_then(axle::version::Version::parse);
        let too_old = client.is_some_and(|c| c < axle::version::Version::parse(min).unwrap());
        let api = uri.path().starts_with("/v1") || uri.path().starts_with("/mcp");
        let mut res = if api && too_old {
            axum::response::IntoResponse::into_response((
                StatusCode::UPGRADE_REQUIRED,
                axum::Json(json!({
                    "error": "client_too_old",
                    "detail": "run `axl upgrade`",
                    "min_client": min,
                })),
            ))
        } else {
            axum::response::IntoResponse::into_response(axum::Json(json!({})))
        };
        let h = res.headers_mut();
        h.insert("x-axl-server-version", version.parse().unwrap());
        h.insert("x-axl-min-client", min.parse().unwrap());
        res
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

/// Runs the binary with a temp `HOME` whose `~/.axl/config.toml` names `server` (some
/// commands read only the file), with `~/.axl/token` when `token`, and `AXL_SERVER_URL` =
/// `server`. Nothing ever reaches a real server on this machine.
async fn run_axl(
    server: &str,
    token: bool,
    args: &'static [&'static str],
) -> (bool, String, String) {
    let home = TempHome::new();
    let dir = home.0.join(".axl");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        format!("server_url = \"{server}\"\nhost = \"m\"\n"),
    )
    .unwrap();
    if token {
        std::fs::write(dir.join("token"), "axl_tok\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("token"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    let server = server.to_string();
    let out = tokio::task::spawn_blocking(move || axl(&home, &server, args))
        .await
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commands_that_never_talk_to_the_server_are_never_blocked() {
    // The configured server needs a newer client, but these commands do not use it.
    let strict = server_like("999.0.0", "999.0.0").await;
    for args in [&["logout"][..], &["uninstall"][..]] {
        let args: &'static [&'static str] = args;
        let (ok, _out, err) = run_axl(&strict, true, args).await;
        assert!(ok, "{args:?}: {err}");
        assert!(!err.contains("axl upgrade"), "{args:?}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_local_checks_the_local_endpoint_not_the_configured_server() {
    let strict = server_like("999.0.0", "999.0.0").await;
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port().to_string()
    };
    let port: &'static str = Box::leak(port.into_boxed_str());
    let args: &'static [&'static str] =
        Box::leak(vec!["install", "--local", "--port", port, "--dry-run"].into_boxed_slice());
    let (_ok, _out, err) = run_axl(&strict, false, args).await;
    assert!(!err.contains("axl upgrade"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commands_check_the_server_they_talk_to() {
    // Below the minimum: the server's 426 fails the command, naming axl upgrade.
    let strict = server_like("999.0.0", "999.0.0").await;
    let (ok, _out, err) = run_axl(&strict, true, &["logout", "--revoke"]).await;
    assert!(!ok, "{err}");
    assert!(err.contains("axl upgrade"), "logout --revoke: {err}");
    let login: &'static [&'static str] = Box::leak(
        vec![
            "login",
            Box::leak(strict.clone().into_boxed_str()),
            "--code",
            "AAAAA-BBBBB",
            "--host",
            "m",
            "--yes",
        ]
        .into_boxed_slice(),
    );
    let (ok, _out, err) = run_axl("http://127.0.0.1:9", false, login).await;
    assert!(!ok, "{err}");
    assert!(err.contains("axl upgrade"), "login <url>: {err}");
    let (ok, _out, err) = run_axl(
        &strict,
        true,
        &["host", "rename", "newname", "--no-browser"],
    )
    .await;
    assert!(!ok, "{err}");
    assert!(err.contains("axl upgrade"), "host rename: {err}");

    // Newer but compatible: one notice line on stderr, none on stdout, and the command runs.
    let newer = server_like("999.0.0", "0.0.1").await;
    let (ok, out, err) = run_axl(&newer, true, &["logout", "--revoke"]).await;
    assert!(ok, "{err}");
    assert_eq!(
        err.lines().filter(|l| l.contains("axl upgrade")).count(),
        1,
        "{err}"
    );
    assert!(
        !out.contains("axl upgrade"),
        "the notice is on stderr: {out}"
    );
}

/// Answers every question with `answer`, recording that it was asked.
struct FixedPrompt {
    answer: usize,
    asked: RefCell<u32>,
}

impl Prompt for FixedPrompt {
    fn choose(&self, _q: &str, _o: &[&str]) -> io::Result<usize> {
        *self.asked.borrow_mut() += 1;
        Ok(self.answer)
    }
    fn ask(&self, _q: &str) -> io::Result<String> {
        unreachable!()
    }
}

struct Recorder {
    ran: RefCell<Vec<Vec<String>>>,
    ok: bool,
    /// What the new binary's `install --refresh` returns (`None`: it cannot be run).
    refresh: Option<(bool, String)>,
    captured: RefCell<Vec<Vec<String>>>,
}

impl Recorder {
    fn new(ok: bool) -> Self {
        Self {
            ran: RefCell::new(Vec::new()),
            ok,
            refresh: Some((
                true,
                "Refreshed for axl 9.9.9: no harness config changed.\n".into(),
            )),
            captured: RefCell::new(Vec::new()),
        }
    }
}

impl CommandRunner for Recorder {
    fn run(&self, argv: &[String]) -> io::Result<bool> {
        self.ran.borrow_mut().push(argv.to_vec());
        Ok(self.ok)
    }
    fn capture(&self, argv: &[String]) -> io::Result<(bool, String)> {
        self.captured.borrow_mut().push(argv.to_vec());
        self.refresh
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such file"))
    }
}

const NEW_AXL: &str = "/new/prefix/bin/axl";

struct FakeService {
    state: ServiceState,
    restarts: Arc<AtomicUsize>,
    restart_fails: bool,
}

impl ServiceControl for FakeService {
    fn install(&self, _: &UnitSpec) -> Result<(), DaemonError> {
        unreachable!()
    }
    fn uninstall(&self) -> Result<(), DaemonError> {
        unreachable!()
    }
    fn start(&self) -> Result<(), DaemonError> {
        unreachable!()
    }
    fn stop(&self) -> Result<(), DaemonError> {
        unreachable!()
    }
    fn restart(&self) -> Result<(), DaemonError> {
        self.restarts.fetch_add(1, Ordering::SeqCst);
        if self.restart_fails {
            Err(DaemonError::Command {
                command: "restart".into(),
                detail: "failed".into(),
            })
        } else {
            Ok(())
        }
    }
    fn status(&self) -> Result<ServiceState, DaemonError> {
        Ok(self.state)
    }
}

struct Run {
    outcome: UpgradeOutcome,
    out: String,
    ran: Vec<Vec<String>>,
    asked: u32,
    restarts: usize,
}

fn run(
    method: InstallMethod,
    interactive: bool,
    answer: usize,
    yes: bool,
    service: ServiceState,
    runner_ok: bool,
    restart_fails: bool,
) -> Run {
    let prompt = FixedPrompt {
        answer,
        asked: RefCell::new(0),
    };
    let runner = Recorder::new(runner_ok);
    let restarts = Arc::new(AtomicUsize::new(0));
    let for_service = restarts.clone();
    let factory = move || -> Result<Box<dyn ServiceControl>, NoServiceManager> {
        Ok(Box::new(FakeService {
            state: service,
            restarts: for_service.clone(),
            restart_fails,
        }))
    };
    let mut out = Vec::new();
    let mut env = UpgradeEnv {
        method,
        interactive,
        prompt: &prompt,
        out: &mut out,
        runner: &runner,
        service: &factory,
        server: Some((
            "http://s".to_string(),
            ServerVersions {
                version: "9.9.9".into(),
                min_client: "0.1.0".into(),
            },
        )),
    };
    let outcome = upgrade(
        &mut env,
        UpgradeArgs {
            yes,
            no_install: false,
            new_axl: PathBuf::from(NEW_AXL),
        },
    )
    .unwrap();
    Run {
        outcome,
        out: String::from_utf8(out).unwrap(),
        ran: runner.ran.into_inner(),
        asked: prompt.asked.into_inner(),
        restarts: restarts.load(Ordering::SeqCst),
    }
}

#[test]
fn yes_runs_without_asking_and_restarts_a_running_service() {
    let r = run(
        InstallMethod::Homebrew,
        false,
        1,
        true,
        ServiceState::Running,
        true,
        false,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Upgraded);
    assert_eq!(r.asked, 0);
    assert_eq!(
        r.ran,
        vec![
            vec!["brew", "upgrade", "reyemtech/tap/axle"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        ]
    );
    assert!(
        r.out.contains("9.9.9"),
        "shows the server's version: {}",
        r.out
    );
    assert_eq!(r.restarts, 1);
    assert!(r.out.contains("service restarted"), "{}", r.out);
}

#[test]
fn an_uninstalled_service_is_not_restarted() {
    let r = run(
        InstallMethod::Cargo,
        false,
        0,
        true,
        ServiceState::NotInstalled,
        true,
        false,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Upgraded);
    assert!(!r.out.contains("axl service restart"), "{}", r.out);
    assert_eq!(r.restarts, 0);
}

#[test]
fn an_unsupported_service_manager_is_left_alone_after_upgrade() {
    let prompt = FixedPrompt {
        answer: 0,
        asked: RefCell::new(0),
    };
    let runner = Recorder::new(true);
    let service = || {
        Err(NoServiceManager {
            home: PathBuf::from("/tmp/axl-test-home"),
            port: 7420,
        })
    };
    let mut out = Vec::new();
    let mut env = UpgradeEnv {
        method: InstallMethod::Cargo,
        interactive: false,
        prompt: &prompt,
        out: &mut out,
        runner: &runner,
        service: &service,
        server: None,
    };
    assert_eq!(
        upgrade(
            &mut env,
            UpgradeArgs {
                yes: true,
                no_install: false,
                new_axl: PathBuf::from(NEW_AXL),
            },
        )
        .unwrap(),
        UpgradeOutcome::Upgraded
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Upgraded."), "{text}");
    assert!(!text.contains("axl service restart"), "{text}");
}

#[test]
fn stopped_service_is_left_alone_after_upgrade() {
    let r = run(
        InstallMethod::Cargo,
        false,
        0,
        true,
        ServiceState::Stopped,
        true,
        false,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Upgraded);
    assert_eq!(r.restarts, 0);
    assert!(!r.out.contains("axl service restart"), "{}", r.out);
}

#[test]
fn restart_failure_keeps_package_success_and_gives_recovery_command() {
    let r = run(
        InstallMethod::Cargo,
        false,
        0,
        true,
        ServiceState::Running,
        true,
        true,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Upgraded);
    assert_eq!(r.restarts, 1);
    assert!(r.out.contains("Upgraded."), "{}", r.out);
    assert!(r.out.contains("could not be restarted"), "{}", r.out);
    assert!(r.out.contains("axl service restart"), "{}", r.out);
}

#[test]
fn interactive_asks_and_no_runs_nothing() {
    let r = run(
        InstallMethod::Installer,
        true,
        1,
        false,
        ServiceState::Running,
        true,
        false,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Printed);
    assert_eq!(r.asked, 1);
    assert!(r.ran.is_empty());
    assert!(r.out.contains("axle-mcp-installer.sh"), "{}", r.out);

    let r = run(
        InstallMethod::Installer,
        true,
        0,
        false,
        ServiceState::NotInstalled,
        true,
        false,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Upgraded);
    assert_eq!(r.ran.len(), 1);
    assert_eq!(r.ran[0][0], "sh");
}

#[test]
fn without_a_terminal_or_yes_it_only_prints() {
    let r = run(
        InstallMethod::Cargo,
        false,
        0,
        false,
        ServiceState::Running,
        true,
        false,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Printed);
    assert_eq!(r.asked, 0);
    assert!(r.ran.is_empty());
    assert!(
        r.out.contains("cargo install axle-mcp --locked"),
        "{}",
        r.out
    );
    assert!(r.out.contains("--yes"), "{}", r.out);
}

#[test]
fn unknown_installs_only_print_instructions() {
    let r = run(
        InstallMethod::Unknown,
        true,
        0,
        true,
        ServiceState::Running,
        true,
        false,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Printed);
    assert_eq!(r.asked, 0);
    assert!(r.ran.is_empty());
    for channel in ["brew upgrade", "axle-mcp-installer.sh", "cargo install"] {
        assert!(r.out.contains(channel), "{channel}: {}", r.out);
    }
}

#[test]
fn a_failed_command_is_a_failure() {
    let r = run(
        InstallMethod::Homebrew,
        false,
        0,
        true,
        ServiceState::Running,
        false,
        false,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Failed);
    assert!(!r.out.contains("axl service restart"), "{}", r.out);
}

/// `axl upgrade --yes` for a shell-installer install whose download fails: the real binary,
/// linked into a temp `$CARGO_HOME/bin` next to a dist receipt, with a `curl` that fails
/// first on `PATH`. It must say so and exit non-zero, never "Upgraded."
#[test]
fn a_failed_installer_download_fails_the_upgrade() {
    let home = TempHome::new();
    let bin = home.0.join(".cargo").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let axl = bin.join("axl");
    if std::fs::hard_link(env!("CARGO_BIN_EXE_axl"), &axl).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_axl"), &axl).unwrap();
    }
    let receipt = home.0.join(".config").join("axle-mcp");
    std::fs::create_dir_all(&receipt).unwrap();
    std::fs::write(receipt.join("axle-mcp-receipt.json"), "{}").unwrap();
    let fake = home.0.join("fakebin");
    common::fake_bin::fake_bin(
        &fake,
        "curl",
        "#!/bin/sh\necho 'curl: (6) no network' >&2\nexit 6\n",
    );

    let out = Command::new(&axl)
        .args(["upgrade", "--yes"])
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", fake.display()))
        .env("HOME", &home.0)
        .env("TMPDIR", &home.0)
        // Nothing listens here, so the server line is skipped quickly.
        .env("AXL_SERVER_URL", "http://127.0.0.1:9")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("the shell installer"), "{stdout}");
    assert!(stdout.contains("not upgraded"), "{stdout}");
    assert!(!stdout.contains("Upgraded."), "{stdout}");
    assert!(
        stderr.contains("downloading the installer failed"),
        "{stderr}"
    );
}

/// Runs `axl upgrade --yes` (Homebrew) with `refresh` as the new binary's reply.
fn upgrade_with_refresh(
    refresh: Option<(bool, String)>,
    no_install: bool,
) -> (Recorder, UpgradeOutcome, String) {
    let prompt = FixedPrompt {
        answer: 0,
        asked: RefCell::new(0),
    };
    let runner = Recorder {
        refresh,
        ..Recorder::new(true)
    };
    let service = || {
        Err(NoServiceManager {
            home: PathBuf::from("/tmp/axl-test-home"),
            port: 7420,
        })
    };
    let mut out = Vec::new();
    let outcome = {
        let mut env = UpgradeEnv {
            method: InstallMethod::Homebrew,
            interactive: false,
            prompt: &prompt,
            out: &mut out,
            runner: &runner,
            service: &service,
            server: None,
        };
        upgrade(
            &mut env,
            UpgradeArgs {
                yes: true,
                no_install,
                new_axl: PathBuf::from(NEW_AXL),
            },
        )
        .unwrap()
    };
    (runner, outcome, String::from_utf8(out).unwrap())
}

#[test]
fn upgrade_runs_the_new_binarys_refresh_and_names_changed_harnesses() {
    let reply = format!(
        "Refreshed for axl 9.9.9: updated Claude Code, Codex.\n{}Claude Code, Codex\n",
        axle::cli::install::RESTART_PREFIX
    );
    let (runner, outcome, out) = upgrade_with_refresh(Some((true, reply)), false);
    assert_eq!(outcome, UpgradeOutcome::Upgraded);
    // The upgrade first, then the new binary (not this process) with install --refresh.
    assert_eq!(runner.ran.borrow()[0][0], "brew");
    assert_eq!(
        *runner.captured.borrow(),
        vec![vec![
            NEW_AXL.to_string(),
            "install".into(),
            "--refresh".into()
        ]]
    );
    assert!(out.contains("updated Claude Code, Codex"), "{out}");
    assert!(
        out.contains("Restart these harness sessions to load the new axl: Claude Code, Codex."),
        "{out}"
    );
    let last = out.lines().last().unwrap();
    assert!(
        last.contains("Restart these harness sessions"),
        "ends with it: {out}"
    );
}

#[test]
fn upgrade_without_harness_changes_says_sessions_switch_in_place() {
    let (runner, outcome, out) = upgrade_with_refresh(
        Some((
            true,
            "Refreshed for axl 9.9.9: no harness config changed.\n".into(),
        )),
        false,
    );
    assert_eq!(outcome, UpgradeOutcome::Upgraded);
    assert_eq!(runner.captured.borrow().len(), 1);
    assert!(
        out.contains(
            "No harness changes. Running sessions switch to the new axl in place within about a minute on Unix"
        ),
        "{out}"
    );
    // Nothing installed is the same: no harness changed.
    let (_, _, out) = upgrade_with_refresh(Some((true, "Nothing installed: x\n".into())), false);
    assert!(out.contains("No harness changes"), "{out}");
}

#[test]
fn no_install_skips_the_refresh() {
    let (runner, outcome, out) = upgrade_with_refresh(None, true);
    assert_eq!(outcome, UpgradeOutcome::Upgraded);
    assert!(runner.captured.borrow().is_empty());
    assert!(out.contains("Skipped `axl install --refresh`"), "{out}");
    assert!(out.contains("Restart sessions"), "{out}");
}

#[test]
fn a_failed_refresh_is_a_warning_not_a_failed_upgrade() {
    let (_, outcome, out) =
        upgrade_with_refresh(Some((false, "Codex: manual step needed\n".into())), false);
    assert_eq!(outcome, UpgradeOutcome::Upgraded);
    assert!(out.contains("Upgraded."), "{out}");
    assert!(out.contains("warning:"), "{out}");
    assert!(out.contains("Codex: manual step needed"), "{out}");
    // The new binary is missing altogether.
    let (_, outcome, out) = upgrade_with_refresh(None, false);
    assert_eq!(outcome, UpgradeOutcome::Upgraded);
    assert!(out.contains("warning: could not run"), "{out}");
    assert!(out.contains("axl install --refresh"), "{out}");
}

#[test]
fn axl_no_install_values() {
    use axle::cli::upgrade::no_install_env;
    for (v, want) in [
        (None, false),
        (Some(""), false),
        (Some("0"), false),
        (Some("false"), false),
        (Some("1"), true),
        (Some("yes"), true),
    ] {
        let env = move |k: &str| {
            (k == "AXL_NO_INSTALL")
                .then(|| v.map(String::from))
                .flatten()
        };
        assert_eq!(no_install_env(&env), want, "{v:?}");
    }
}

/// `axl upgrade --yes` end to end for a shell-installer install: the real binary sits in a
/// temp `$CARGO_HOME/bin` next to a dist receipt; a fake `curl` hands back an "installer"
/// that swaps that `axl` for a fake new one recording its arguments. The new one, not the
/// old process, must run `install --refresh`, unless `--no-install` or `AXL_NO_INSTALL=1`.
#[test]
fn upgrade_execs_the_new_binary_for_the_refresh() {
    for mode in ["refresh", "flag", "env"] {
        let home = TempHome::new();
        let bin = home.0.join(".cargo").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let axl = bin.join("axl");
        if std::fs::hard_link(env!("CARGO_BIN_EXE_axl"), &axl).is_err() {
            std::fs::copy(env!("CARGO_BIN_EXE_axl"), &axl).unwrap();
        }
        let receipt = home.0.join(".config").join("axle-mcp");
        std::fs::create_dir_all(&receipt).unwrap();
        std::fs::write(receipt.join("axle-mcp-receipt.json"), "{}").unwrap();
        let fake = home.0.join("fakebin");
        // The new axl: records its arguments next to the link it runs as, and reports a
        // Codex change.
        let newbin = home.0.join("newbin");
        common::fake_bin::fake_bin(
            &newbin,
            "axl",
            "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/new-axl-args\"\necho 'Refreshed for axl 99.0.0: updated Codex.'\necho 'Restart these harness sessions: Codex'\n",
        );
        // The installer: replace ~/.cargo/bin/axl with the new one ($AXL_TEST_NEW names it).
        common::fake_bin::fake_bin(
            &fake,
            "curl",
            "#!/bin/sh\nout=\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = -o ]; then out=$2; shift; fi\n  shift\ndone\nprintf 'rm -f \"$HOME/.cargo/bin/axl\" && ln -s \"$AXL_TEST_NEW\" \"$HOME/.cargo/bin/axl\"\\n' > \"$out\"\n",
        );
        let mut cmd = Command::new(&axl);
        cmd.args(["upgrade", "--yes"])
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", fake.display()))
            .env("HOME", &home.0)
            .env("TMPDIR", &home.0)
            .env("AXL_TEST_NEW", newbin.join("axl"))
            .env("AXL_SERVER_URL", "http://127.0.0.1:9");
        match mode {
            "flag" => {
                cmd.arg("--no-install");
            }
            "env" => {
                cmd.env("AXL_NO_INSTALL", "1");
            }
            _ => {}
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{mode}: {stdout}\n{stderr}");
        assert!(stdout.contains("Upgraded."), "{mode}: {stdout}");
        // `$0` is the swapped-in `~/.cargo/bin/axl` link, so the record lands there.
        let recorded = std::fs::read_to_string(bin.join("new-axl-args")).ok();
        if mode == "refresh" {
            assert_eq!(recorded.as_deref(), Some("install --refresh\n"), "{stdout}");
            assert!(
                stdout.contains("Restart these harness sessions to load the new axl: Codex."),
                "{stdout}"
            );
        } else {
            assert_eq!(recorded, None, "{mode}: refresh ran: {stdout}");
            assert!(
                stdout.contains("Skipped `axl install --refresh`"),
                "{mode}: {stdout}"
            );
        }
    }
}
