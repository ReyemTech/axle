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
use crate::hook::CODEX_APP_SERVER_ENV;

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
pub fn launch_plan(args: &[String], url: &str) -> LaunchPlan {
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
    tui.extend(args.iter().cloned());
    LaunchPlan { server, tui }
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

/// Runs the launcher with the process's environment.
pub async fn run(args: Vec<String>, path_env: Option<OsString>) -> ExitCode {
    if let Some(why) = refusal(embedding::from_process()) {
        eprintln!("axl codex: {why}");
        return ExitCode::FAILURE;
    }
    let bin =
        crate::bridge::adapters::codex::find_codex(path_env.as_deref().and_then(|p| p.to_str()));
    match launch(&bin, &args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("axl codex: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn launch(bin: &Path, args: &[String]) -> Result<ExitCode, String> {
    let port = free_port().map_err(|e| format!("cannot pick a free port: {e}"))?;
    let url = format!("ws://127.0.0.1:{port}");
    let plan = launch_plan(args, &url);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let mut server = tokio::process::Command::new(bin)
        .args(&plan.server)
        .env(CODEX_APP_SERVER_ENV, &url)
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start {} app-server: {e}", bin.display()))?;
    if let Err(e) = wait_ready(port, &mut server).await {
        let _ = server.kill().await;
        return Err(e);
    }
    let status = tokio::process::Command::new(bin)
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
    fn refuses_under_embedding_hosts() {
        assert!(
            refusal(Some(EmbeddingHost::Conductor))
                .unwrap()
                .contains("Conductor")
        );
        assert!(refusal(Some(EmbeddingHost::T3)).unwrap().contains("T3"));
        assert_eq!(refusal(None), None);
    }
}
