//! `axl host rename <name>`: rename this machine (`docs/superpowers/specs/
//! 2026-11-29-machine-names-design.md`). The owner approves it in the browser (an owner
//! grant for `host-rename`, as `axl move` uses), or `AXL_ADMIN_SECRET` stands in for that.
//! The server folds this machine's agents into agents with the new host name, keeping their
//! history; then the name is saved in `~/.axl/config.toml` for the bridge, the hook and the
//! CLI. Running bridges keep the old name until their harness restarts. `--reclaim` first
//! releases the reservation another machine's rename left on the name (never a name in use).

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::client::{
    AxlDir, ClientError, load_config, read_token, resolve_host, resolve_server_url, save_config,
};

use crate::shared::labels::machine_name;

/// How long the CLI waits for the owner to approve.
const GRANT_WAIT: Duration = Duration::from_secs(10 * 60);

pub struct RenameArgs {
    pub name: String,
    pub no_browser: bool,
    /// `--reclaim`: release the reservation a rename of another machine left on the name.
    pub reclaim: bool,
}

/// What `rename` takes from the process, so tests can stand in for each part.
pub trait HostHooks {
    /// The server's admin secret, which replaces the browser approval (`AXL_ADMIN_SECRET`).
    fn admin_secret(&self) -> Option<String>;
    /// Shows the approval page (where the owner types `user_code`) to the user.
    fn approve(&self, verify_url: &str, user_code: &str, no_browser: bool);
    /// The grant poll interval to use instead of the server's.
    fn poll_interval(&self) -> Option<Duration> {
        None
    }
}

/// The real process: `AXL_ADMIN_SECRET`, and the browser.
pub struct SystemHostHooks;

impl HostHooks for SystemHostHooks {
    fn admin_secret(&self) -> Option<String> {
        std::env::var("AXL_ADMIN_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn approve(&self, verify_url: &str, _user_code: &str, no_browser: bool) {
        let web = verify_url.to_ascii_lowercase();
        if !no_browser && (web.starts_with("http://") || web.starts_with("https://")) {
            super::login::open_browser(verify_url);
        }
    }
}

pub struct HostEnv<'a> {
    pub home: PathBuf,
    pub out: &'a mut dyn Write,
    /// Where prompts for the person go (the owner approval): stderr, so stdout stays the
    /// command's output.
    pub err: &'a mut dyn Write,
    pub hooks: &'a dyn HostHooks,
}

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

pub(crate) enum Credential {
    Grant(String),
    Secret(String),
}

pub(crate) fn http() -> Result<reqwest::Client, ClientError> {
    reqwest::Client::builder()
        .default_headers(crate::version::client_headers())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| ClientError::Http(e.to_string()))
}

async fn post(
    client: &reqwest::Client,
    url: &str,
    body: Value,
    cred: Option<&Credential>,
) -> Result<(reqwest::StatusCode, Value), ClientError> {
    let mut req = client.post(url).json(&body);
    match cred {
        Some(Credential::Grant(g)) => req = req.bearer_auth(g),
        Some(Credential::Secret(s)) => req = req.header(crate::shared::protocol::SECRET_HEADER, s),
        None => {}
    }
    let res = req
        .send()
        .await
        .map_err(|e| ClientError::Http(format!("cannot reach {url}: {e}")))?;
    let base = url.split("/v1/").next().unwrap_or(url);
    crate::version::notice_once(base, res.headers());
    let status = res.status();
    let body = res.json().await.unwrap_or(Value::Null);
    Ok((status, body))
}

pub(crate) fn text(body: &Value, key: &str) -> String {
    body.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn server_error(status: reqwest::StatusCode, body: &Value) -> ClientError {
    let detail = text(body, "detail");
    let error = text(body, "error");
    let msg = match (detail.is_empty(), error.is_empty()) {
        (false, _) => detail,
        (true, false) => error,
        _ => format!("HTTP {}", status.as_u16()),
    };
    ClientError::Server(msg)
}

/// What an owner grant is for, as the CLI asks for and describes it.
pub(crate) struct GrantAsk {
    /// The grant purpose the server knows (`host-rename`, `backup`).
    pub purpose: &'static str,
    /// What to approve, e.g. `this rename`.
    pub what: &'static str,
    /// The command to run again, e.g. `axl host rename`.
    pub rerun: &'static str,
    /// The noun for a denial, e.g. `rename` ("the rename was denied").
    pub noun: &'static str,
}

const RENAME_ASK: GrantAsk = GrantAsk {
    purpose: "host-rename",
    what: "this rename",
    rerun: "axl host rename",
    noun: "rename",
};

async fn owner_credential(
    env: &mut HostEnv<'_>,
    client: &reqwest::Client,
    base: &str,
    host: &str,
    no_browser: bool,
) -> Result<Credential, ClientError> {
    owner_credential_for(env, client, base, host, no_browser, &RENAME_ASK).await
}

/// The owner credential for `ask`: `AXL_ADMIN_SECRET` when set, else an owner grant the user
/// approves in the browser.
pub(crate) async fn owner_credential_for(
    env: &mut HostEnv<'_>,
    client: &reqwest::Client,
    base: &str,
    host: &str,
    no_browser: bool,
    ask: &GrantAsk,
) -> Result<Credential, ClientError> {
    owner_credential_with(env.err, env.hooks, client, base, host, no_browser, ask).await
}

/// [`owner_credential_for`] with its writer and hooks passed apart, for commands whose
/// environment is not a [`HostEnv`] (`axl github`). The approval instructions go to
/// `prompt` (stderr in the real process), never to the command's stdout, so `--json` and
/// `--print` output stays machine-readable.
pub(crate) async fn owner_credential_with(
    prompt: &mut dyn Write,
    hooks: &dyn HostHooks,
    client: &reqwest::Client,
    base: &str,
    host: &str,
    no_browser: bool,
    ask: &GrantAsk,
) -> Result<Credential, ClientError> {
    if let Some(secret) = hooks.admin_secret() {
        return Ok(Credential::Secret(secret));
    }
    let (status, body) = post(
        client,
        &format!("{base}/v1/admin/grant/start"),
        json!({ "host": host, "purpose": ask.purpose }),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(server_error(status, &body));
    }
    let device_code = text(&body, "device_code");
    let verify_url = text(&body, "verify_url");
    let user_code = text(&body, "user_code");
    let interval = hooks.poll_interval().unwrap_or_else(|| {
        Duration::from_secs(
            body.get("interval")
                .and_then(Value::as_u64)
                .unwrap_or(7)
                .clamp(1, 60),
        )
    });
    let _ = writeln!(
        prompt,
        "Approve {} as the owner of {base}: open {verify_url} and enter the code \
         {user_code}",
        ask.what
    );
    let _ = prompt.flush();
    hooks.approve(&verify_url, &user_code, no_browser);
    let deadline = Instant::now() + GRANT_WAIT;
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now() >= deadline {
            return Err(usage(format!(
                "the approval timed out; run {} again",
                ask.rerun
            )));
        }
        let (status, body) = post(
            client,
            &format!("{base}/v1/admin/grant/poll"),
            json!({ "device_code": device_code }),
            None,
        )
        .await?;
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            continue;
        }
        if status.is_success() {
            return Ok(Credential::Grant(text(&body, "grant")));
        }
        match text(&body, "error").as_str() {
            "authorization_pending" => continue,
            "denied" => return Err(usage(format!("the {} was denied", ask.noun))),
            "expired" => {
                return Err(usage(format!(
                    "the approval expired; run {} again",
                    ask.rerun
                )));
            }
            _ => return Err(server_error(status, &body)),
        }
    }
}

/// What a rename did, for tests and the summary line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameOutcome {
    pub from: String,
    pub to: String,
    /// Agents folded into the new name; `None` when this machine has no token (only the
    /// local name changed).
    pub agents: Option<u64>,
}

pub async fn rename(env: &mut HostEnv<'_>, args: RenameArgs) -> Result<RenameOutcome, ClientError> {
    let dir = AxlDir::new(&env.home);
    // Read the config first: a malformed one must stop the run before the server changes.
    let mut cfg = load_config(&dir).map_err(|e| {
        usage(format!(
            "cannot read {}: {e}; fix or remove it, then run again",
            dir.config_path().display()
        ))
    })?;
    let to = machine_name(&args.name).map_err(|e| usage(e.to_string()))?;
    // The name agents use today (without AXL_HOST: the rename is of the saved name).
    let (from, _) = resolve_host(None, Some(&dir));
    if let Ok(env_host) = std::env::var("AXL_HOST")
        && !env_host.trim().is_empty()
    {
        let _ = writeln!(
            env.out,
            "Note: AXL_HOST={} overrides the saved name in this shell.",
            env_host.trim()
        );
    }
    let agents = match read_token(None, &dir) {
        Err(_) => {
            let _ = writeln!(
                env.out,
                "This machine has no token, so only its saved name changes."
            );
            None
        }
        Ok(token) => {
            let base = resolve_server_url(None, &dir);
            let client = http()?;
            let cred = owner_credential(env, &client, &base, &from, args.no_browser).await?;
            let (status, body) = post(
                &client,
                &format!("{base}/v1/admin/host/rename"),
                json!({ "token": token, "host": to, "reclaim": args.reclaim }),
                Some(&cred),
            )
            .await?;
            if status == reqwest::StatusCode::CONFLICT && text(&body, "error") == "host_taken" {
                return Err(ClientError::HostTaken(format!(
                    "{}; nothing was renamed",
                    text(&body, "detail")
                )));
            }
            if !status.is_success() {
                return Err(server_error(status, &body));
            }
            let n = |k: &str| body.get(k).and_then(Value::as_u64).unwrap_or(0);
            if n("released") > 0 {
                let _ = writeln!(
                    env.out,
                    "Released {to} from the machine renamed to {}: its {} old agent(s) no \
                     longer answer to {to}; their history stays.",
                    text(&body, "released_to"),
                    n("released")
                );
            } else if args.reclaim {
                let _ = writeln!(env.out, "Nothing held {to}, so nothing was released.");
            }
            let shared = n("shared");
            let _ = writeln!(
                env.out,
                "Renamed {} agent(s) from {from} to {to}; their history and claims moved with \
                 them, and the old labels still resolve.",
                n("agents") + shared
            );
            if shared > 0 {
                let _ = writeln!(
                    env.out,
                    "{shared} of them were also used by another machine's token: only this \
                     machine's sessions and claims moved, and the old agent stays with it."
                );
            }
            if n("local_projects") > 0 {
                let _ = writeln!(
                    env.out,
                    "{} local project(s) moved to the new name.",
                    n("local_projects")
                );
            }
            Some(n("agents") + shared)
        }
    };
    cfg.host = Some(to.clone());
    save_config(&dir, &cfg)?;
    let _ = writeln!(
        env.out,
        "Saved host = \"{to}\" in {}. Restart Claude Code, Codex and OpenCode: running \
         sessions keep the old name until their harness restarts.",
        dir.config_path().display()
    );
    Ok(RenameOutcome { from, to, agents })
}
