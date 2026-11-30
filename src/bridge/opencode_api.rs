//! OpenCode's experimental HTTP API, reached through its own CLI: every call is
//! `opencode api [--server <url>] [--data <json>] <METHOD> <path>`. The CLI finds the
//! running OpenCode service and authenticates to it, so Axle pairs nothing and stores no
//! OpenCode credential.
//!
//! The runner is a function value (`OpencodeRequest`) so tests swap in a stub API.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use reqwest::Method;

use super::project::Env;

/// The environment variable that names the `opencode` binary to run.
pub const BIN_ENV: &str = "AXL_OPENCODE_BIN";
/// The longest one `opencode api` call may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest stderr kept in an error, in characters.
const STDERR_MAX: usize = 200;

/// Why an `opencode api` call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// The binary could not be started.
    Spawn(String),
    /// It ran and exited unsuccessfully.
    Exit { code: Option<i32>, stderr: String },
    /// It did not finish within the timeout.
    Timeout,
    /// It answered with something that is not the expected JSON.
    BadReply(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "cannot run opencode: {e}"),
            Self::Exit { code, stderr } => match code {
                Some(c) => write!(f, "opencode api exited with {c}: {stderr}"),
                None => write!(f, "opencode api was killed: {stderr}"),
            },
            Self::Timeout => write!(f, "opencode api did not answer within 10 s"),
            Self::BadReply(e) => write!(f, "opencode api answered unexpectedly: {e}"),
        }
    }
}

/// One API call: method, path, optional JSON body; the reply body on success.
pub type OpencodeRequest = Arc<
    dyn Fn(Method, &str, Option<String>) -> BoxFuture<'static, Result<String, ApiError>>
        + Send
        + Sync,
>;

/// The arguments for one call, after the binary.
pub fn api_args(
    server: Option<&str>,
    method: &Method,
    path: &str,
    body: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["api".to_string()];
    if let Some(server) = server {
        args.extend(["--server".to_string(), server.to_string()]);
    }
    if let Some(body) = body {
        args.extend(["--data".to_string(), body.to_string()]);
    }
    args.extend([method.as_str().to_string(), path.to_string()]);
    args
}

/// A request function that runs `bin api …`, against `server` when one is given.
pub fn opencode_api_runner(bin: PathBuf, server: Option<String>) -> OpencodeRequest {
    Arc::new(move |method, path, body| {
        let bin = bin.clone();
        let args = api_args(server.as_deref(), &method, path, body.as_deref());
        Box::pin(async move { run(&bin, &args).await })
    })
}

async fn run(bin: &Path, args: &[String]) -> Result<String, ApiError> {
    let child = tokio::process::Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(REQUEST_TIMEOUT, child)
        .await
        .map_err(|_| ApiError::Timeout)?
        .map_err(|e| ApiError::Spawn(e.to_string()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ApiError::Exit {
            code: output.status.code(),
            stderr: stderr.trim().chars().take(STDERR_MAX).collect(),
        });
    }
    String::from_utf8(output.stdout).map_err(|e| ApiError::BadReply(e.to_string()))
}

/// `opencode --version`'s output, or why it could not be read.
pub async fn version_output(bin: &Path) -> Result<String, ApiError> {
    run(bin, &["--version".to_string()]).await
}

/// The `opencode` binary: `AXL_OPENCODE_BIN` when set, else the first `opencode` on `path`.
pub fn find_bin(env: &Env, path: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(bin) = env.get(BIN_ENV).filter(|b| !b.trim().is_empty()) {
        return Some(PathBuf::from(bin));
    }
    find_on_path(path)
}

/// The first executable `opencode` on `path`.
pub fn find_on_path(path: Option<&OsStr>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path?)
        .map(|dir| dir.join("opencode"))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_args_put_server_and_data_before_the_request() {
        assert_eq!(
            api_args(
                Some("http://127.0.0.1:4096"),
                &Method::POST,
                "/api/session/ses_a/prompt",
                Some("{}")
            ),
            [
                "api",
                "--server",
                "http://127.0.0.1:4096",
                "--data",
                "{}",
                "POST",
                "/api/session/ses_a/prompt"
            ]
        );
        assert_eq!(
            api_args(None, &Method::GET, "/api/session/active", None),
            ["api", "GET", "/api/session/active"]
        );
    }
}
