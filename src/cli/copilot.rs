//! `axl copilot [args…]`: starts the GitHub Copilot CLI so Axle can wake it. On Copilot
//! 1.0.100 or newer it runs `copilot --ui-server --port <free> args…` with
//! `AXL_COPILOT_SERVER=127.0.0.1:<port>`: Copilot hands its environment to its hooks and MCP
//! servers, so the hooks record the server and the bridge attaches to it.
//!
//! The server listens on loopback without authentication, like Concord's launcher: any
//! local user could drive the session while it runs. On a shared machine use plain
//! `copilot`, which still gets mail through the hooks.
//!
//! On an older or unreadable Copilot it starts plain `copilot args…` (hooks only) and says
//! why: Axle never guesses at a protocol it has not verified.

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use crate::bridge::adapters::copilot::{self, SERVER_ENV};
use crate::bridge::project::Env;
use crate::bridge::wake::Gate;

/// What the launcher runs, without the `copilot` program itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub args: Vec<String>,
    /// `127.0.0.1:<port>`, exported as `AXL_COPILOT_SERVER`; `None` starts plain.
    pub server: Option<String>,
    /// Printed before Copilot starts.
    pub notice: String,
}

/// The flags `axl copilot` owns.
const MANAGED: [&str; 2] = ["--ui-server", "--port"];

/// Why `args` cannot go with the managed server, if they cannot.
pub fn refusal(args: &[String]) -> Option<String> {
    args.iter()
        .take_while(|a| *a != "--")
        .find(|a| {
            MANAGED
                .iter()
                .any(|m| *a == m || a.starts_with(&format!("{m}=")))
        })
        .map(|a| {
            let flag = a.split('=').next().unwrap_or(a);
            format!("{flag} is managed by axl copilot; run plain `copilot` to choose it yourself")
        })
}

/// What to run for `args` under `gate`, with `port` free on loopback.
pub fn launch_plan(gate: &Gate, args: &[String], port: u16) -> LaunchPlan {
    if let Some(why) = gate.reason() {
        return LaunchPlan {
            args: args.to_vec(),
            server: None,
            notice: format!(
                "axl copilot: Copilot {why}; starting plain copilot (mail arrives through the hooks, \
                 idle sessions are not woken)"
            ),
        };
    }
    let server = format!("127.0.0.1:{port}");
    let mut out = vec![
        "--ui-server".to_string(),
        "--port".to_string(),
        port.to_string(),
    ];
    out.extend(args.iter().cloned());
    LaunchPlan {
        args: out,
        server: Some(server.clone()),
        notice: format!(
            "axl copilot: Copilot's server listens on {server} without authentication while it \
             runs; on a shared machine use plain `copilot`"
        ),
    }
}

/// A free loopback port, picked by binding port 0 and letting it go.
fn free_port() -> std::io::Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(l.local_addr()?.port())
}

/// Runs the launcher with the process's environment.
pub async fn run(args: Vec<String>, path_env: Option<OsString>) -> ExitCode {
    if let Some(why) = refusal(&args) {
        eprintln!("axl copilot: {why}");
        return ExitCode::FAILURE;
    }
    let mut env = Env::from_process();
    if let Some(p) = path_env.as_deref().and_then(|p| p.to_str()) {
        env = Env::from_pairs(
            env.iter()
                .filter(|(k, _)| *k != "PATH")
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .chain([("PATH".to_string(), p.to_string())]),
        );
    }
    let bin = copilot::find_copilot(&env);
    let gate = copilot::gate(&bin).await;
    let port = match free_port() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("axl copilot: cannot pick a free port: {e}");
            return ExitCode::FAILURE;
        }
    };
    let plan = launch_plan(&gate, &args, port);
    eprintln!("{}", plan.notice);
    match launch(&bin, &plan).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("axl copilot: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn launch(bin: &Path, plan: &LaunchPlan) -> Result<ExitCode, String> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(&plan.args);
    match &plan.server {
        Some(server) => {
            cmd.env(SERVER_ENV, server);
        }
        // A plain start must not point the hooks at a server from an outer launcher.
        None => {
            cmd.env_remove(SERVER_ENV);
        }
    }
    let status = cmd
        .status()
        .await
        .map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
    Ok(match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(c) => ExitCode::from(u8::try_from(c).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}
