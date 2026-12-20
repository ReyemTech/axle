//! `axl github`: connect the server to GitHub (`docs/cli.md`, DE 6/8).
//!
//! - `axl github app create`: register a GitHub App from a manifest ([`app`]), or hand off
//!   to `sync` when the server already has one;
//! - `axl github app sync`: bring the App's settings in line with the manifest ([`sync`]);
//! - `axl github token [--merge]`: store a checked fine-grained token ([`token`]);
//! - `axl github status`: which credential serves each repo ([`status`]);
//! - `axl github revoke <id>`: revoke a stored credential.
//!
//! Every command acts as the owner on the current server's `/v1/admin/github*` routes:
//! with `AXL_ADMIN_SECRET`, else a `github` owner grant approved in the browser. The server
//! makes every GitHub call that needs a credential; the CLI talks to GitHub only to exchange
//! the App manifest code, and opens GitHub pages in the browser.

pub mod app;
pub mod repos;
pub mod status;
pub mod sync;
pub mod token;

use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use super::host::{Credential, GrantAsk, HostHooks, owner_credential_with, server_error};
use crate::client::{AxlDir, ClientError, resolve_host, resolve_server_url};

pub use app::{AppCreateArgs, AppCreateOutcome, app_create};
pub use repos::{ReposSyncArgs, ReposSyncReport, repos_sync};
pub use status::{StatusArgs, render_status, revoke, status};
pub use sync::{AppSyncArgs, AppSyncOutcome, DRIFT_EXIT, app_sync};
pub use token::{TokenArgs, TokenOutcome, token, token_template_url};

const GITHUB_ASK: GrantAsk = GrantAsk {
    purpose: "github",
    what: "these GitHub credential changes",
    rerun: "the axl github command",
    noun: "request",
};

/// What the `axl github` commands take from the process, so tests can stand in for each.
pub trait GithubHooks: HostHooks {
    /// Opens `url` in the browser (nothing with `no_browser`; the command prints it).
    fn open_url(&self, url: &str, no_browser: bool);
    /// Whether a person can answer a prompt (stdin and stderr are terminals).
    fn terminal(&self) -> bool;
    /// Reads a secret without echoing it.
    fn read_secret(&self, question: &str) -> io::Result<String>;
    /// Reads all of stdin (`--token-stdin`).
    fn read_stdin(&self) -> io::Result<String>;
    /// Waits until the person presses Enter (`axl github app sync`, only when
    /// [`terminal`](Self::terminal)).
    fn wait_enter(&self, _prompt: &str) {}
    /// How long `axl github app create` waits for GitHub's redirect.
    fn callback_wait(&self) -> Duration {
        Duration::from_secs(10 * 60)
    }
}

/// The real process: `AXL_ADMIN_SECRET`, the browser, the terminal and stdin.
pub struct SystemGithubHooks;

impl HostHooks for SystemGithubHooks {
    fn admin_secret(&self) -> Option<String> {
        super::host::SystemHostHooks.admin_secret()
    }

    fn approve(&self, verify_url: &str, user_code: &str, no_browser: bool) {
        super::host::SystemHostHooks.approve(verify_url, user_code, no_browser)
    }
}

impl GithubHooks for SystemGithubHooks {
    fn open_url(&self, url: &str, no_browser: bool) {
        let web = url.to_ascii_lowercase();
        if !no_browser && (web.starts_with("http://") || web.starts_with("https://")) {
            super::login::open_browser(url);
        }
    }

    fn terminal(&self) -> bool {
        io::stdin().is_terminal() && io::stderr().is_terminal()
    }

    fn read_secret(&self, question: &str) -> io::Result<String> {
        let _ = super::prompt::interactive_prompt();
        cliclack::password(question).mask('•').interact()
    }

    fn wait_enter(&self, prompt: &str) {
        let _ = write!(io::stderr(), "{prompt}… ");
        let _ = io::stderr().flush();
        let mut line = String::new();
        let _ = io::stdin().read_line(&mut line);
    }

    fn read_stdin(&self) -> io::Result<String> {
        let mut buf = String::new();
        io::stdin().take(64 * 1024).read_to_string(&mut buf)?;
        Ok(buf)
    }
}

/// Where the `axl github` commands write and whom they ask.
pub struct GithubEnv<'a> {
    pub home: PathBuf,
    /// The server to use instead of the configured one (`AXL_SERVER_URL`, tests).
    pub server_url: Option<String>,
    pub out: &'a mut dyn Write,
    /// Where prompts and notes for the person go when stdout is machine-readable (the owner
    /// approval always; every note with `--print`): stderr in the real process.
    pub err: &'a mut dyn Write,
    pub hooks: &'a dyn GithubHooks,
}

/// Where a note for the person goes: `err` when stdout carries machine-readable output
/// (`--json`, `--print`), so a pipe or a redirect gets only that output; `out` otherwise.
pub(crate) fn notes<'a>(
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
    machine: bool,
) -> &'a mut dyn Write {
    if machine { err } else { out }
}

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

/// The current server, as the owner.
pub struct OwnerClient {
    http: reqwest::Client,
    base: String,
    cred: Credential,
}

impl OwnerClient {
    /// Resolves the server and gets the owner credential (the admin secret, or a `github`
    /// grant the user approves in the browser).
    pub async fn connect(env: &mut GithubEnv<'_>, no_browser: bool) -> Result<Self, ClientError> {
        let dir = AxlDir::new(&env.home);
        let base = resolve_server_url(env.server_url.as_deref(), &dir)
            .trim_end_matches('/')
            .to_string();
        let (host, _) = resolve_host(None, Some(&dir));
        let http = super::host::http()?;
        let hooks: &dyn HostHooks = env.hooks;
        let cred =
            owner_credential_with(env.err, hooks, &http, &base, &host, no_browser, &GITHUB_ASK)
                .await?;
        Ok(Self { http, base, cred })
    }

    /// The server's base URL, e.g. `http://127.0.0.1:7420`.
    pub fn base(&self) -> &str {
        &self.base
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ClientError> {
        self.send_with(method, path, body, None).await
    }

    async fn send_with(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        timeout: Option<std::time::Duration>,
    ) -> Result<Value, ClientError> {
        let url = format!("{}{path}", self.base);
        let mut req = self.http.request(method, &url);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        req = match &self.cred {
            Credential::Grant(g) => req.bearer_auth(g),
            Credential::Secret(s) => req.header(crate::shared::protocol::SECRET_HEADER, s),
        };
        if let Some(b) = body {
            req = req.json(b);
        }
        let res = req
            .send()
            .await
            .map_err(|e| ClientError::Http(format!("cannot reach {}: {e}", self.base)))?;
        crate::version::notice_once(&self.base, res.headers());
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(body)
        } else {
            Err(server_error(status, &body))
        }
    }

    /// `post`, waiting up to `timeout` instead of the client's default.
    pub async fn post_waiting(
        &self,
        path: &str,
        body: &Value,
        timeout: std::time::Duration,
    ) -> Result<Value, ClientError> {
        self.send_with(reqwest::Method::POST, path, Some(body), Some(timeout))
            .await
    }

    pub async fn get(&self, path: &str) -> Result<Value, ClientError> {
        self.send(reqwest::Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, ClientError> {
        self.send(reqwest::Method::POST, path, Some(body)).await
    }

    pub async fn delete(&self, path: &str) -> Result<Value, ClientError> {
        self.send(reqwest::Method::DELETE, path, None).await
    }
}

/// Decodes a route's answer into `T`, naming the route when it does not fit.
fn decode<T: serde::de::DeserializeOwned>(what: &str, v: Value) -> Result<T, ClientError> {
    serde_json::from_value(v)
        .map_err(|e| ClientError::Server(format!("unexpected answer from {what}: {e}")))
}
