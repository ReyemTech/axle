//! The client side of the version handshake: the check interactive commands run first, a
//! 426 from the API, and `axl upgrade`.

use std::cell::RefCell;
use std::future::IntoFuture;
use std::io;
use std::path::PathBuf;
use std::process::Command;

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

#[tokio::test]
async fn interactive_commands_check_the_version_first() {
    let home = TempHome::new();
    let strict = fake(StatusCode::OK, Some(("999.0.0", "999.0.0"))).await;
    let s = strict.clone();
    let h = home.0.clone();
    let out = tokio::task::spawn_blocking(move || axl(&TempHome(h), &s, &["logout"]))
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("axl upgrade"), "{stderr}");

    let newer = fake(StatusCode::OK, Some(("999.0.0", "0.0.1"))).await;
    let home = TempHome::new();
    let h = home.0.clone();
    let out = tokio::task::spawn_blocking(move || axl(&TempHome(h), &newer, &["logout"]))
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stderr.lines().filter(|l| l.contains("axl upgrade")).count(),
        1,
        "{stderr}"
    );
    assert!(
        !stdout.contains("axl upgrade"),
        "the notice is on stderr: {stdout}"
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
}

impl CommandRunner for Recorder {
    fn run(&self, argv: &[String]) -> io::Result<bool> {
        self.ran.borrow_mut().push(argv.to_vec());
        Ok(self.ok)
    }
}

struct FakeService(ServiceState);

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
        unreachable!()
    }
    fn status(&self) -> Result<ServiceState, DaemonError> {
        Ok(self.0)
    }
}

struct Run {
    outcome: UpgradeOutcome,
    out: String,
    ran: Vec<Vec<String>>,
    asked: u32,
}

fn run(
    method: InstallMethod,
    interactive: bool,
    answer: usize,
    yes: bool,
    service: ServiceState,
    runner_ok: bool,
) -> Run {
    let prompt = FixedPrompt {
        answer,
        asked: RefCell::new(0),
    };
    let runner = Recorder {
        ran: RefCell::new(Vec::new()),
        ok: runner_ok,
    };
    let factory = move || -> Result<Box<dyn ServiceControl>, NoServiceManager> {
        Ok(Box::new(FakeService(service)))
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
    let outcome = upgrade(&mut env, UpgradeArgs { yes }).unwrap();
    Run {
        outcome,
        out: String::from_utf8(out).unwrap(),
        ran: runner.ran.into_inner(),
        asked: prompt.asked.into_inner(),
    }
}

#[test]
fn yes_runs_without_asking_and_reminds_about_the_service() {
    let r = run(
        InstallMethod::Homebrew,
        false,
        1,
        true,
        ServiceState::Running,
        true,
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
    assert!(r.out.contains("axl service restart"), "{}", r.out);
    assert!(r.out.contains("restart"), "{}", r.out);
}

#[test]
fn the_service_reminder_only_when_installed() {
    let r = run(
        InstallMethod::Cargo,
        false,
        0,
        true,
        ServiceState::NotInstalled,
        true,
    );
    assert_eq!(r.outcome, UpgradeOutcome::Upgraded);
    assert!(!r.out.contains("axl service restart"), "{}", r.out);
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
    );
    assert_eq!(r.outcome, UpgradeOutcome::Failed);
    assert!(!r.out.contains("axl service restart"), "{}", r.out);
}
