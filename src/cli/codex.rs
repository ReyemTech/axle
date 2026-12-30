//! `axl codex [args…]`: the fallback launcher for a Codex session Axle can wake when the
//! managed app-server daemon (or its remote control) is not available. It starts its own
//! `codex app-server --listen ws://127.0.0.1:<free port>`, then the TUI as
//! `codex --remote <url> args…`. Both get `AXL_CODEX_APP_SERVER=<url>`; the app-server owns
//! the session's hooks, so its SessionStart hook records the URL and the bridge connects
//! there.
//!
//! Only `-c/--config` flags go to the app-server; everything else (`--profile` included)
//! stays on the TUI. The listener is loopback WebSocket without authentication, like
//! Concord's launcher: any local user could drive it while it runs.
//!
//! It refuses under an embedding host (Conductor, T3), whose own app-server is the
//! thread's only writer.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crate::bridge::embedding::{self, EmbeddingHost};
use crate::client::{Api, AxlDir, read_token_for, target_for};
use crate::hook::{CODEX_APP_SERVER_ENV, CODEX_OPENING_PROMPT};

/// How long the launcher waits for the app-server to answer `GET /readyz`.
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_POLL: Duration = Duration::from_millis(100);

/// The two command lines the launcher runs, without the `codex` program itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub server: Vec<String>,
    pub tui: Vec<String>,
}

/// The app-server and TUI arguments for `args` and the listen `url`: every `-c`/`--config`
/// value is forwarded to the app-server (and kept on the TUI, which reads the same config);
/// the rest go to the TUI only.
pub fn launch_plan(args: &[String], url: &str, opening_prompt: &str) -> LaunchPlan {
    let mut server = vec![
        "app-server".to_string(),
        "--listen".to_string(),
        url.to_string(),
    ];
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        if a == "-c" || a == "--config" {
            if let Some(v) = it.peek() {
                server.push("-c".to_string());
                server.push((*v).clone());
                it.next();
            }
        } else if let Some(v) = a.strip_prefix("--config=") {
            server.push("-c".to_string());
            server.push(v.to_string());
        } else if let Some(v) = a.strip_prefix("-c").filter(|v| !v.is_empty()) {
            server.push("-c".to_string());
            server.push(v.trim_start_matches('=').to_string());
        }
    }
    let mut tui = vec!["--remote".to_string(), url.to_string()];
    if should_open_with_prompt(args) {
        tui.push(opening_prompt.to_string());
    }
    tui.extend(args.iter().cloned());
    LaunchPlan { server, tui }
}

/// Codex's top-level options that take a separate value (`--profile work`), so the value is
/// not mistaken for the prompt or a subcommand.
const VALUE_OPTIONS: &[&str] = &[
    "-c",
    "--config",
    "--enable",
    "--disable",
    "--remote",
    "--remote-auth-token-env",
    "--env",
    "-i",
    "--image",
    "-m",
    "--model",
    "--local-provider",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-C",
    "--cd",
    "--add-dir",
    "-a",
    "--ask-for-approval",
];

/// The first positional argument: the user's prompt or a subcommand (`resume`, `exec`, …).
/// Everything after `--` is positional. An unknown option's value counts as positional too,
/// so a misread leaves the invocation alone rather than adding a second prompt.
fn first_positional(args: &[String]) -> Option<&str> {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            return it.next().map(String::as_str);
        }
        if VALUE_OPTIONS.contains(&arg.as_str()) {
            it.next();
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            continue;
        }
        return Some(arg);
    }
    None
}

/// Whether Codex is explicitly resuming an existing conversation.
pub fn is_resume(args: &[String]) -> bool {
    first_positional(args) == Some("resume")
}

/// Whether Codex should be started with its Axle opening prompt (by `axl codex` and the
/// `cx` shell function): only for a plain interactive start. A prompt of the user's own or
/// any subcommand (`resume`, `fork`, `exec`, …) is left as given, since Codex takes a
/// single positional prompt.
pub fn should_open_with_prompt(args: &[String]) -> bool {
    first_positional(args).is_none()
}

/// Read the configured prompt, falling back to the shared built-in text when Axle settings
/// are unavailable (the launcher must remain usable before login and during outages).
async fn opening_prompt() -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let Some(home) = home else {
        return CODEX_OPENING_PROMPT.to_string();
    };
    let dir = AxlDir::new(&home);
    let Ok(mut target) = target_for(&dir, std::env::current_dir().ok().as_deref()) else {
        return CODEX_OPENING_PROMPT.to_string();
    };
    if let Some(url) = std::env::var("AXL_SERVER_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        target.url = url.trim_end_matches('/').to_string();
    }
    let Ok(token) = read_token_for(
        std::env::var("AXL_TOKEN").ok().as_deref(),
        &dir,
        &target.server,
    ) else {
        return CODEX_OPENING_PROMPT.to_string();
    };
    let api = Api::new(&target.url).scoped(target.scope.as_deref());
    let settings =
        match tokio::time::timeout(Duration::from_secs(2), api.settings(&token, None)).await {
            Ok(Ok(value)) => value,
            _ => return CODEX_OPENING_PROMPT.to_string(),
        };
    settings
        .get("settings")
        .and_then(|v| v.get("harness.codex.opening_prompt"))
        .and_then(|v| v.get("value"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(CODEX_OPENING_PROMPT)
        .to_string()
}

/// Why the launcher will not start under this environment, if it will not.
pub fn refusal(host: Option<EmbeddingHost>) -> Option<String> {
    host.map(|h| {
        format!(
            "{}; run plain `codex` there (Axle delivers mail through its hooks)",
            h.refusal()
        )
    })
}

/// A free loopback port, picked by binding port 0 and letting it go.
fn free_port() -> std::io::Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(l.local_addr()?.port())
}

/// Where the app-server's stderr goes: `<logs_dir>/codex-app-server.log`, appended, so its
/// tracing lines never draw over the TUI. Falls back to null (and no path) if it cannot open.
fn app_server_stderr(logs_dir: &Path) -> (std::process::Stdio, Option<PathBuf>) {
    let path = logs_dir.join("codex-app-server.log");
    let file = std::fs::create_dir_all(logs_dir).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
    });
    match file {
        Ok(f) => (f.into(), Some(path)),
        Err(_) => (std::process::Stdio::null(), None),
    }
}

/// Runs the launcher with the process's environment.
pub async fn run(args: Vec<String>, path_env: Option<OsString>) -> ExitCode {
    if let Some(why) = refusal(embedding::from_process()) {
        eprintln!("axl codex: {why}");
        return ExitCode::FAILURE;
    }
    let (args, env) = match account_env(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("axl codex: {e}");
            return ExitCode::FAILURE;
        }
    };
    let bin =
        crate::bridge::adapters::codex::find_codex(path_env.as_deref().and_then(|p| p.to_str()));
    let prompt = if should_open_with_prompt(&args) {
        opening_prompt().await
    } else {
        String::new()
    };
    match launch(&bin, &args, &prompt, &env).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("axl codex: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The arguments without `--account`, and the environment for the account it (or the
/// default) chooses: `CODEX_HOME` and `AXL_ACCOUNT` for a named one.
type AccountEnv = Vec<(String, Option<OsString>)>;
fn account_env(args: &[String]) -> Result<(Vec<String>, AccountEnv), String> {
    let (flag, rest) = crate::accounts::take_account_flag(args)?;
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Ok((rest, Vec::new()));
    };
    let h = crate::accounts::Harness::Codex;
    let (account, note) = crate::accounts::choose_launch(
        &home,
        h,
        flag.as_deref(),
        is_resume(&rest) || first_positional(&rest) == Some("fork"),
        time::OffsetDateTime::now_utc(),
    )?;
    if let Some(note) = note {
        eprintln!("{note}");
    }
    if let Some(name) = &account {
        crate::accounts::create(&home, h, name)?;
    }
    Ok((
        rest,
        crate::accounts::launch_env(&home, h, account.as_deref()),
    ))
}

async fn launch(
    bin: &Path,
    args: &[String],
    opening_prompt: &str,
    env: &[(String, Option<OsString>)],
) -> Result<ExitCode, String> {
    let port = free_port().map_err(|e| format!("cannot pick a free port: {e}"))?;
    let url = format!("ws://127.0.0.1:{port}");
    let plan = launch_plan(args, &url, opening_prompt);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let (stderr, log) = match std::env::var_os("HOME") {
        Some(home) => app_server_stderr(&AxlDir::new(Path::new(&home)).logs_dir()),
        None => (std::process::Stdio::null(), None),
    };
    let mut server = tokio::process::Command::new(bin);
    crate::accounts::apply(&mut server, env);
    let mut server = server
        .args(&plan.server)
        .env(CODEX_APP_SERVER_ENV, &url)
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start {} app-server: {e}", bin.display()))?;
    if let Err(e) = wait_ready(port, &mut server).await {
        let _ = server.kill().await;
        return Err(match log {
            Some(path) => format!("{e}; see {}", path.display()),
            None => e,
        });
    }
    let mut tui = tokio::process::Command::new(bin);
    crate::accounts::apply(&mut tui, env);
    let status = tui
        .args(&plan.tui)
        .env(CODEX_APP_SERVER_ENV, &url)
        .current_dir(&cwd)
        .status()
        .await;
    let _ = server.kill().await;
    let status = status.map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
    Ok(match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(c) => ExitCode::from(u8::try_from(c).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

/// Polls `GET /readyz` on the app-server until it answers 200, it exits, or time runs out.
async fn wait_ready(port: u16, server: &mut tokio::process::Child) -> Result<(), String> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| e.to_string())?;
    let url = format!("http://127.0.0.1:{port}/readyz");
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(Some(status)) = server.try_wait() {
            return Err(format!("the Codex app-server exited early ({status})"));
        }
        if let Ok(r) = http.get(&url).send().await
            && r.status().is_success()
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the Codex app-server did not answer on {url} within {} s",
                READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(READY_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_plan_adds_prompt_before_passthrough_args_except_resume() {
        let args = vec![
            "--profile".into(),
            "work".into(),
            "-c".into(),
            "model=codex".into(),
        ];
        let plan = launch_plan(&args, "ws://localhost:1234", "open axle");
        assert_eq!(
            plan.tui,
            [
                "--remote",
                "ws://localhost:1234",
                "open axle",
                "--profile",
                "work",
                "-c",
                "model=codex"
            ]
        );
        assert_eq!(
            plan.server,
            [
                "app-server",
                "--listen",
                "ws://localhost:1234",
                "-c",
                "model=codex"
            ]
        );
        let resumed = vec![
            "resume".into(),
            "--last".into(),
            "--profile".into(),
            "work".into(),
        ];
        let plan = launch_plan(&resumed, "ws://localhost:1234", "open axle");
        assert_eq!(
            plan.tui,
            [
                "--remote",
                "ws://localhost:1234",
                "resume",
                "--last",
                "--profile",
                "work"
            ]
        );
        assert!(!should_open_with_prompt(&resumed));
    }

    #[test]
    fn launch_plan_leaves_user_prompts_and_subcommands_alone() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for args in [
            a(&["fix the failing tests"]),
            a(&["--model", "o3", "fix this"]),
            a(&["fork", "--last"]),
            a(&["exec", "do it"]),
            a(&["--enable", "hooks", "resume", "--last"]),
            a(&["-p", "work", "resume"]),
            a(&["--", "-starts with a dash"]),
        ] {
            assert!(!should_open_with_prompt(&args), "{args:?}");
            let plan = launch_plan(&args, "ws://localhost:1234", "open axle");
            assert!(!plan.tui.iter().any(|t| t == "open axle"), "{args:?}");
        }
        assert!(is_resume(&a(&["--enable", "hooks", "resume", "--last"])));
        assert!(is_resume(&a(&["-p", "work", "resume"])));
        for args in [
            a(&[]),
            a(&["--full-auto"]),
            a(&["--enable", "hooks", "-m", "o3"]),
        ] {
            assert!(should_open_with_prompt(&args), "{args:?}");
        }
    }

    #[test]
    fn refuses_under_embedding_hosts() {
        assert!(
            refusal(Some(EmbeddingHost::Conductor))
                .unwrap()
                .contains("Conductor")
        );
        assert!(refusal(Some(EmbeddingHost::T3)).unwrap().contains("T3"));
        assert_eq!(refusal(None), None);
    }

    #[test]
    fn app_server_stderr_lands_in_the_log_file() {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("logs");
        for line in ["first", "second"] {
            let (stderr, path) = app_server_stderr(&logs);
            assert_eq!(
                path.as_deref(),
                Some(logs.join("codex-app-server.log").as_path())
            );
            let status = std::process::Command::new("sh")
                .args(["-c", &format!("echo {line} >&2")])
                .stderr(stderr)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let log = std::fs::read_to_string(logs.join("codex-app-server.log")).unwrap();
        assert_eq!(log, "first\nsecond\n", "appended, not truncated");
    }

    #[test]
    fn app_server_stderr_falls_back_to_null() {
        let root = tempfile::tempdir().unwrap();
        let blocker = root.path().join("file");
        std::fs::write(&blocker, "").unwrap();
        let (_, path) = app_server_stderr(&blocker.join("logs"));
        assert_eq!(path, None);
    }
}
