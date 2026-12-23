//! `axl move`: moves every record from one Axle server to another (this machine's local
//! service to a server, a server to the local service, or server to server). See
//! `docs/superpowers/specs/2026-11-29-move-design.md`.
//!
//! 1. Preflight: both servers answer, run the same Axle version and migrations, accept the
//!    caller as owner, and the target is empty, or `--merge` merges into it
//!    (`docs/superpowers/specs/2026-11-29-move-merge-design.md`), previewed first unless
//!    `--yes`, and only previewed with `--dry-run`.
//! 2. The source's `GET /v1/admin/export` is piped, chunk by chunk, into the target's
//!    `POST /v1/admin/import` (nothing is held in memory or written to disk).
//! 3. The target's verified counts (imported, plus matched for a merge) are checked against
//!    the source's manifest.
//! 4. Optionally this machine is pointed at the target (its token moved with the data) and a
//!    local source service is stopped.
//!
//! The source is never changed: it stays as the rollback.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::flow::Level;
use super::install::Prompt;
use super::login::normalise_url;
use crate::client::{AxlDir, ClientError, load_config, save_config};
use crate::daemon::DEFAULT_PORT;

const QUICK: Duration = Duration::from_secs(15);
const CONNECT: Duration = Duration::from_secs(15);
const STALE_RESTART_WAIT: Duration = Duration::from_secs(15);
const GRANT_WAIT: Duration = Duration::from_secs(10 * 60);

const FROM_QUESTION: &str = "From:";
const FROM_OPTIONS: [&str; 2] = ["This machine's local server", "A server URL"];
const TO_QUESTION: &str = "To:";
const TO_OPTIONS: [&str; 2] = ["A server URL", "This machine's local service"];

/// One end of a move as the user named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Side {
    /// This machine's local service (`http://127.0.0.1:<port>`).
    Local,
    Url(String),
}

impl Side {
    /// `local`, or an http(s) URL.
    pub fn parse(raw: &str) -> Result<Self, ClientError> {
        if raw.trim().eq_ignore_ascii_case("local") {
            Ok(Side::Local)
        } else {
            normalise_url(raw).map(Side::Url)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Source,
    Target,
}

impl Role {
    fn word(self) -> &'static str {
        match self {
            Role::Source => "source",
            Role::Target => "target",
        }
    }
}

pub struct MoveArgs {
    pub from: Option<String>,
    pub to: Option<String>,
    /// Ask nothing: move, then point this machine at the target.
    pub yes: bool,
    /// With a local source: stop its service after the move without asking.
    pub stop_source: bool,
    /// Print the approval URL instead of opening a browser.
    pub no_browser: bool,
    /// Merge into a target that already holds data (matching on natural keys).
    pub merge: bool,
    /// With `merge`: run the merge, report it, and roll it back.
    pub dry_run: bool,
}

/// What `axl move` needs from the process; tests substitute each part.
#[async_trait::async_trait]
pub trait MoveHooks: Send + Sync {
    /// The admin secret for this end, if the user supplied one (`AXL_MOVE_FROM_SECRET`,
    /// `AXL_MOVE_TO_SECRET`); otherwise the browser grant is used.
    fn secret(&self, role: Role) -> Option<String>;
    /// Shows the owner-grant approval page (and its code) to the user.
    fn approve(&self, verify_url: &str, user_code: &str, no_browser: bool);
    /// The grant poll interval to use instead of the server's.
    fn poll_interval(&self) -> Option<Duration> {
        None
    }
    /// The version advertised by `/readyz`, regardless of its HTTP status.
    async fn readyz_server_version(&self, url: &str) -> Result<Option<String>, ClientError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ClientError::Http(format!("cannot inspect {url}/readyz: {e}")))?;
        let response = client
            .get(format!("{}/readyz", url.trim_end_matches('/')))
            .send()
            .await
            .map_err(|e| ClientError::Http(format!("cannot inspect {url}/readyz: {e}")))?;
        Ok(response
            .headers()
            .get(crate::version::SERVER_VERSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned))
    }
    /// The local managed service state. A foreground server is never restarted.
    fn local_service_state(&self) -> Result<crate::daemon::ServiceState, ClientError>;
    /// Restart the managed local service.
    fn restart_local_service(&self) -> Result<(), ClientError>;
    /// Makes sure this machine's local service runs on `url` (installing it if needed).
    fn ensure_local_service(&self, url: &str) -> Result<(), ClientError>;
    /// Stops this machine's local service.
    fn stop_local_service(&self) -> Result<(), ClientError>;
}

pub struct MoveEnv<'a> {
    pub home: PathBuf,
    pub interactive: bool,
    pub prompt: &'a dyn Prompt,
    pub out: &'a mut dyn Write,
    pub hooks: &'a dyn MoveHooks,
}

#[derive(Debug)]
pub struct MoveReport {
    pub source: String,
    pub target: String,
    /// Rows the target imported as new rows, per table.
    pub imported: BTreeMap<String, u64>,
    /// With a merge: rows that matched one already on the target, per table.
    pub matched: BTreeMap<String, u64>,
    /// The data was merged into a target that held some (or would be, for a dry run).
    pub merged: bool,
    /// Nothing was written: the merge was only previewed.
    pub dry_run: bool,
    /// The URL this machine should now be pointed at (its config already is); the caller
    /// finishes with `axl install --server <url> --force`.
    pub repoint: Option<String>,
    pub stopped_source: bool,
}

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

/// How a request proves the caller is the owner.
#[derive(Clone)]
enum Credential {
    Secret(String),
    Grant(String),
}

/// `/v1/admin/info`.
#[derive(Debug, Deserialize)]
struct Info {
    axle_version: String,
    format_version: u32,
    backend: String,
    migrations: Vec<i64>,
    counts: BTreeMap<String, u64>,
    empty: bool,
    #[serde(default)]
    blocking: BTreeMap<String, u64>,
    /// `fresh`, `merge`: what its import accepts (an older server lists none).
    #[serde(default)]
    import_modes: Vec<String>,
}

struct Admin {
    base: String,
    quick: reqwest::Client,
    stream: reqwest::Client,
    cred: Option<Credential>,
}

impl Admin {
    fn new(base: &str) -> Self {
        let quick = reqwest::Client::builder()
            .default_headers(crate::version::client_headers())
            .timeout(QUICK)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        // No overall timeout: an export of a large server takes as long as it takes.
        let stream = reqwest::Client::builder()
            .default_headers(crate::version::client_headers())
            .connect_timeout(CONNECT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            base: base.trim_end_matches('/').to_string(),
            quick,
            stream,
            cred: None,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.cred {
            Some(Credential::Secret(s)) => req.header(crate::shared::protocol::SECRET_HEADER, s),
            Some(Credential::Grant(g)) => req.bearer_auth(g),
            None => req,
        }
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, ClientError> {
        let res = req.send().await.map_err(|e| {
            let why = if e.is_timeout() {
                "timed out"
            } else if e.is_connect() {
                "connection failed"
            } else {
                "request failed"
            };
            ClientError::Http(format!("{why} talking to {}", self.base))
        })?;
        if res.status() == reqwest::StatusCode::UPGRADE_REQUIRED {
            let min = crate::version::ServerVersions::from_headers(res.headers())
                .map_or_else(|| "a newer version".to_string(), |v| v.min_client);
            return Err(ClientError::TooOld(crate::version::too_old_text(
                crate::version::VERSION,
                &self.base,
                &min,
            )));
        }
        Ok(res)
    }

    async fn readyz(&self) -> Result<(), ClientError> {
        let res = self.send(self.quick.get(self.url("/readyz"))).await?;
        if res.status().is_success() {
            Ok(())
        } else {
            Err(ClientError::Http(format!(
                "{} is not ready (HTTP {})",
                self.base,
                res.status().as_u16()
            )))
        }
    }

    async fn info(&self) -> Result<Info, ClientError> {
        let res = self
            .send(self.authed(self.quick.get(self.url("/v1/admin/info"))))
            .await?;
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(server_error(&self.base, status, &body));
        }
        serde_json::from_value(body).map_err(|_| {
            ClientError::Server(format!(
                "{} answered /v1/admin/info oddly; is it running Axle with axl move support?",
                self.base
            ))
        })
    }
}

fn server_error(base: &str, status: reqwest::StatusCode, body: &Value) -> ClientError {
    let error = body.get("error").and_then(Value::as_str).unwrap_or("");
    let detail = body.get("detail").and_then(Value::as_str);
    let text = match (error, detail) {
        (_, Some(d)) => d.to_string(),
        ("", None) => format!("HTTP {}", status.as_u16()),
        (e, None) => e.to_string(),
    };
    if status == reqwest::StatusCode::NOT_FOUND {
        return ClientError::Server(format!(
            "{base} has no /v1/admin routes; upgrade it to an Axle with axl move"
        ));
    }
    ClientError::Server(format!("{base}: {text}"))
}

fn local_url(dir: &AxlDir) -> Result<String, ClientError> {
    let cfg = load_config(dir)?;
    Ok(format!(
        "http://127.0.0.1:{}",
        cfg.port.unwrap_or(DEFAULT_PORT)
    ))
}

fn current_or_newer(version: Option<&str>) -> bool {
    let Some(server) = version.and_then(crate::version::Version::parse) else {
        return false;
    };
    let Some(current) = crate::version::Version::parse(crate::version::VERSION) else {
        return false;
    };
    server >= current
}

fn stale_source_recovery(version: Option<&str>) -> ClientError {
    let observed = version.unwrap_or("no version header");
    usage(format!(
        "the local source server is stale ({observed}); run `axl service restart`, then run `axl move` again"
    ))
}

fn stale_source_recovery_text(version: Option<&str>) -> String {
    stale_source_recovery(version).to_string()
}

async fn restart_stale_local_source(
    env: &mut MoveEnv<'_>,
    args: &MoveArgs,
    url: &str,
) -> Result<(), ClientError> {
    let version = match env.hooks.readyz_server_version(url).await {
        Ok(version) => version,
        // The ordinary readiness check below reports transport failures as reachability
        // errors. Only an HTTP response without a version header identifies a stale server.
        Err(_) => return Ok(()),
    };
    if current_or_newer(version.as_deref()) {
        return Ok(());
    }

    let recovery = || stale_source_recovery(version.as_deref());
    if !env.interactive || args.yes || args.dry_run {
        return Err(recovery());
    }

    super::flow::current().say(
        env.out,
        Level::Warning,
        format!(
            "The local source server is stale ({}). Restarting its managed service can load the current axl.",
            version.as_deref().unwrap_or("no version header")
        ),
    );
    let restart = env
        .prompt
        .confirm(
            "Restart this machine's managed local service now? [y/N]",
            false,
        )
        .map_err(ClientError::Io)?;
    if !restart {
        return Err(recovery());
    }
    let state = env.hooks.local_service_state().map_err(|e| {
        usage(format!(
            "cannot inspect the managed local service ({e}); {}",
            stale_source_recovery_text(version.as_deref())
        ))
    })?;
    if state != crate::daemon::ServiceState::Running {
        return Err(recovery());
    }
    env.hooks.restart_local_service().map_err(|e| {
        usage(format!(
            "cannot restart the managed local service ({e}); {}",
            stale_source_recovery_text(version.as_deref())
        ))
    })?;

    let deadline = Instant::now() + STALE_RESTART_WAIT;
    let mut latest = version;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        latest = env.hooks.readyz_server_version(url).await.ok().flatten();
        if current_or_newer(latest.as_deref()) {
            let admin = Admin::new(url);
            if admin.readyz().await.is_ok() {
                return Ok(());
            }
        }
    }
    Err(stale_source_recovery(latest.as_deref()))
}

fn pick_side(
    env: &mut MoveEnv<'_>,
    given: Option<&str>,
    question: &str,
    options: &[&str; 2],
    local_index: usize,
    yes_flag: bool,
    flag: &str,
) -> Result<Side, ClientError> {
    if let Some(raw) = given {
        return Side::parse(raw);
    }
    if !env.interactive || yes_flag {
        return Err(usage(format!(
            "say where to move {}: pass --{flag} local or --{flag} URL",
            if flag == "from" { "from" } else { "to" }
        )));
    }
    let choice = env
        .prompt
        .choose(question, options)
        .map_err(ClientError::Io)?;
    if choice == local_index {
        return Ok(Side::Local);
    }
    let raw = env
        .prompt
        .ask("Server URL (for example https://axle.example.com):")
        .map_err(ClientError::Io)?;
    Side::parse(&raw)
}

async fn obtain_credential(
    env: &mut MoveEnv<'_>,
    admin: &Admin,
    role: Role,
    no_browser: bool,
) -> Result<Credential, ClientError> {
    if let Some(secret) = env.hooks.secret(role) {
        return Ok(Credential::Secret(secret));
    }
    let res = admin
        .send(
            admin
                .quick
                .post(admin.url("/v1/admin/grant/start"))
                .json(&json!({ "host": crate::client::host_from_process() })),
        )
        .await?;
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(server_error(&admin.base, status, &body));
    }
    let field = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let (device_code, user_code, verify_url) = (
        field("device_code"),
        field("user_code"),
        field("verify_url"),
    );
    let interval = env.hooks.poll_interval().unwrap_or_else(|| {
        Duration::from_secs(
            body.get("interval")
                .and_then(Value::as_u64)
                .unwrap_or(7)
                .clamp(1, 60),
        )
    });
    let f = super::flow::current();
    f.note(
        env.out,
        &format!("Approve as the owner of the {}", role.word()),
        &format!(
            "Server  {}\nOpen    {verify_url}\nCode    {user_code}",
            admin.base
        ),
        &format!(
            "Approve this move as the owner of the {} ({}): open {verify_url} and enter the \
             code {user_code}\n",
            role.word(),
            admin.base
        ),
    );
    let _ = env.out.flush();
    env.hooks.approve(&verify_url, &user_code, no_browser);
    let spinner = f.spinner(format!(
        "Waiting for the {}'s owner to approve",
        role.word()
    ));
    let deadline = Instant::now() + GRANT_WAIT;
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now() >= deadline {
            return Err(usage("the approval timed out; run axl move again"));
        }
        let res = admin
            .send(
                admin
                    .quick
                    .post(admin.url("/v1/admin/grant/poll"))
                    .json(&json!({ "device_code": device_code })),
            )
            .await?;
        let status = res.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            continue;
        }
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            let grant = body.get("grant").and_then(Value::as_str).unwrap_or("");
            spinner.stop(format!("The {}'s owner approved", role.word()));
            return Ok(Credential::Grant(grant.to_string()));
        }
        match body.get("error").and_then(Value::as_str).unwrap_or("") {
            "authorization_pending" => {}
            "denied" => return Err(usage(format!("the {} denied the move", role.word()))),
            "expired" => return Err(usage("the approval code expired; run axl move again")),
            _ => return Err(server_error(&admin.base, status, &body)),
        }
    }
}

fn counts_line(counts: &BTreeMap<String, u64>) -> String {
    let pick = [
        "projects",
        "agents",
        "tasks",
        "messages",
        "task_events",
        "tokens",
    ];
    pick.iter()
        .map(|t| format!("{} {t}", counts.get(*t).copied().unwrap_or(0)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `3 projects, 97 usage_records`: the tables with rows, or `nothing`.
fn nonzero_line(counts: &BTreeMap<String, u64>) -> String {
    let parts: Vec<String> = counts
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(t, n)| format!("{n} {t}"))
        .collect();
    if parts.is_empty() {
        "nothing".to_string()
    } else {
        parts.join(", ")
    }
}

/// How the target loads the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Into an empty server.
    Fresh,
    /// Into a server that holds data; `dry_run` rolls it back.
    Merge { dry_run: bool },
}

/// What one copy did, as the target verified it.
struct Copied {
    imported: BTreeMap<String, u64>,
    matched: BTreeMap<String, u64>,
    reply: Value,
}

fn counts_of(reply: &Value, field: &str) -> BTreeMap<String, u64> {
    reply
        .get(field)
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Streams the source's export into the target's import, then checks the target's verified
/// counts against the source's manifest: for every table, the rows imported plus the rows
/// matched (a merge) equal the rows the source sent.
async fn copy(source: &Admin, target: &Admin, mode: Mode) -> Result<Copied, ClientError> {
    let export = source
        .send(source.authed(source.stream.get(source.url("/v1/admin/export"))))
        .await?;
    if !export.status().is_success() {
        let status = export.status();
        let body: Value = export.json().await.unwrap_or(Value::Null);
        return Err(server_error(&source.base, status, &body));
    }
    // Pipe the export through untouched, keeping a copy of its first line (the manifest), so
    // the counts the target reports can be checked against what the source said it sent.
    let first_line = std::sync::Arc::new(std::sync::Mutex::new((Vec::<u8>::new(), false)));
    let capture = first_line.clone();
    let stream = futures_util::StreamExt::map(export.bytes_stream(), move |chunk| {
        if let Ok(bytes) = &chunk {
            let mut held = capture.lock().unwrap_or_else(|p| p.into_inner());
            if !held.1 {
                match bytes.iter().position(|b| *b == b'\n') {
                    Some(i) => {
                        held.0.extend_from_slice(&bytes[..i]);
                        held.1 = true;
                    }
                    None if held.0.len() < crate::shared::archive_format::MAX_LINE => {
                        held.0.extend_from_slice(bytes)
                    }
                    None => held.1 = true,
                }
            }
        }
        chunk
    });
    let body = reqwest::Body::wrap_stream(stream);
    let path = match mode {
        Mode::Fresh => "/v1/admin/import",
        Mode::Merge { dry_run: false } => "/v1/admin/import?merge=true",
        Mode::Merge { dry_run: true } => "/v1/admin/import?merge=true&dry_run=true",
    };
    let import = target
        .send(
            target.authed(
                target
                    .stream
                    .post(target.url(path))
                    .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson")
                    .body(body),
            ),
        )
        .await?;
    let status = import.status();
    let reply: Value = import.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(usage(format!(
            "the target refused the import, and nothing was written to it: {}",
            match server_error(&target.base, status, &reply) {
                ClientError::Server(m) => m,
                other => other.to_string(),
            }
        )));
    }
    if let Mode::Merge { dry_run } = mode
        && (reply.get("mode").and_then(Value::as_str) != Some("merge")
            || reply.get("dry_run").and_then(Value::as_bool) != Some(dry_run))
    {
        // Only a server that ignored the merge request answers like this; the preflight's
        // `import_modes` check keeps the CLI from asking one.
        return Err(ClientError::Server(format!(
            "{} did not run the merge it was asked for; check its data by hand and upgrade it",
            target.base
        )));
    }
    let imported = reply
        .get("imported")
        .cloned()
        .and_then(|v| serde_json::from_value::<BTreeMap<String, u64>>(v).ok())
        .ok_or_else(|| ClientError::Server("the import reply carried no counts".into()))?;
    let matched = counts_of(&reply, "matched");

    // The target checked its counts before COMMIT (or the dry run's rollback) and returned
    // them; they must account for the source's manifest. The live target is not re-counted:
    // its background work (the wake ticker) may already have written rows of its own.
    let manifest = {
        let held = first_line.lock().unwrap_or_else(|p| p.into_inner());
        match serde_json::from_slice::<crate::shared::archive_format::Line>(&held.0) {
            Ok(crate::shared::archive_format::Line::Manifest(m)) => m,
            _ => {
                return Err(ClientError::Server(
                    "the import ran, but the source's archive manifest could not be read to \
                     check it; compare the servers' counts by hand"
                        .into(),
                ));
            }
        }
    };
    let mut mismatches = Vec::new();
    for table in manifest.counts.keys().chain(imported.keys()) {
        let sent = manifest.counts.get(table).copied().unwrap_or(0);
        let got =
            imported.get(table).copied().unwrap_or(0) + matched.get(table).copied().unwrap_or(0);
        if sent != got
            && !mismatches
                .iter()
                .any(|m: &String| m.starts_with(&format!("{table}:")))
        {
            mismatches.push(format!(
                "{table}: the source sent {sent}, the target accounted for {got}"
            ));
        }
    }
    if !mismatches.is_empty() {
        return Err(ClientError::Server(format!(
            "the target's verified counts do not match the source's manifest ({}); the source \
             is untouched",
            mismatches.join("; ")
        )));
    }
    Ok(Copied {
        imported,
        matched,
        reply,
    })
}

/// The merge's report as lines: each matched project, agent, token, setting and the like,
/// the seq offsets, and the row counts.
fn merge_summary(reply: &Value, dry_run: bool) -> String {
    let mut out = vec![if dry_run {
        "Merge preview, nothing was written:".to_string()
    } else {
        "Merged:".to_string()
    }];
    let empty = Vec::new();
    let notes = reply
        .get("notes")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    for n in notes {
        let field = |k: &str| n.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let (table, key, detail) = (field("table"), field("key"), field("detail"));
        out.push(match table.as_str() {
            "projects" => format!("  project {key} {detail}"),
            "agents" => format!("  agent {key} {detail}"),
            "tokens" => format!("  token \"{key}\" {detail}"),
            "host_aliases" => format!("  host alias {key}: {detail}"),
            "settings" => format!("  setting {key}: {detail}"),
            "project_wake_settings" => format!("  wake settings of {key}: {detail}"),
            "project_delivery" => format!("  delivery settings of {key}: {detail}"),
            "server_settings" => format!("  server switches: {detail}"),
            "task_prs" => format!("  PR {key}: {detail}"),
            "delivery_versions" => format!("  release {key}: {detail}"),
            _ => format!("  {table} {key}: {detail}"),
        });
    }
    let truncated = reply
        .get("notes_truncated")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if truncated > 0 {
        out.push(format!("  … and {truncated} more"));
    }
    let offset = |k: &str| reply.get(k).and_then(Value::as_i64).unwrap_or(0);
    let (messages, settings) = (offset("message_seq_offset"), offset("setting_seq_offset"));
    if messages > 0 || settings > 0 {
        out.push(format!(
            "  the source's messages are numbered after the target's (seq + {messages}), its \
             setting history too (seq + {settings})"
        ));
    }
    out.push(format!(
        "  new: {}",
        nonzero_line(&counts_of(reply, "imported"))
    ));
    out.push(format!(
        "  already on the target: {}",
        nonzero_line(&counts_of(reply, "matched"))
    ));
    let decisions = counts_of(reply, "added")
        .get("setting_events")
        .copied()
        .unwrap_or(0);
    if decisions > 0 {
        out.push(format!(
            "  {decisions} setting decisions are recorded in the settings history"
        ));
    }
    out.join("\n")
}

pub async fn run_move(env: &mut MoveEnv<'_>, args: MoveArgs) -> Result<MoveReport, ClientError> {
    let dir = AxlDir::new(&env.home);
    if args.dry_run && !args.merge {
        return Err(usage("--dry-run previews a merge; pass --merge --dry-run"));
    }
    let from = pick_side(
        env,
        args.from.as_deref(),
        FROM_QUESTION,
        &FROM_OPTIONS,
        0,
        args.yes,
        "from",
    )?;
    let to = pick_side(
        env,
        args.to.as_deref(),
        TO_QUESTION,
        &TO_OPTIONS,
        1,
        args.yes,
        "to",
    )?;
    if from == Side::Local && to == Side::Local {
        return Err(usage(
            "the source and the target are both this machine's local server",
        ));
    }
    let resolve = |s: &Side| match s {
        Side::Local => local_url(&dir),
        Side::Url(u) => Ok(u.clone()),
    };
    let (source_url, target_url) = (resolve(&from)?, resolve(&to)?);
    if source_url == target_url {
        return Err(usage(format!(
            "the source and the target are both {source_url}"
        )));
    }
    // A dry run writes nothing, so it needs no --yes.
    if !env.interactive && !args.yes && !args.dry_run {
        return Err(usage(
            "axl move asks before it moves anything; pass --yes to run it without asking",
        ));
    }

    // ---- 1. preflight
    let f = super::flow::current();
    f.say_as(
        env.out,
        Level::Step,
        &format!("Moving all Axle data from {source_url} to {target_url}"),
        &format!("Preflight: moving all Axle data from {source_url} to {target_url}"),
    );
    let mut source = Admin::new(&source_url);
    let mut target = Admin::new(&target_url);
    if from == Side::Local {
        restart_stale_local_source(env, &args, &source_url).await?;
    }
    source.readyz().await.map_err(|e| {
        usage(format!(
            "cannot reach the source: {e}{}",
            if from == Side::Local {
                "; is the local service running? (axl service start)"
            } else {
                ""
            }
        ))
    })?;
    if to == Side::Local && target.readyz().await.is_err() {
        f.say(
            env.out,
            Level::Step,
            format!("Starting this machine's local service on {target_url}"),
        );
        env.hooks.ensure_local_service(&target_url)?;
    }
    target
        .readyz()
        .await
        .map_err(|e| usage(format!("cannot reach the target: {e}")))?;
    // The version check, against the two servers this move uses (not the configured one):
    // a server that needs a newer client stops the move before any owner approval.
    for url in [&source_url, &target_url] {
        if let Some(notice) = crate::cli::upgrade::preflight(url).await? {
            eprintln!("{notice}");
        }
    }

    source.cred = Some(obtain_credential(env, &source, Role::Source, args.no_browser).await?);
    let source_info = source.info().await?;
    target.cred = Some(obtain_credential(env, &target, Role::Target, args.no_browser).await?);
    let target_info = target.info().await?;

    if source_info.axle_version != target_info.axle_version
        || source_info.migrations != target_info.migrations
        || source_info.format_version != target_info.format_version
    {
        return Err(usage(format!(
            "the servers run different versions: the source runs Axle {} ({} migrations), the \
             target Axle {} ({} migrations). Upgrade one so both run the same version, then \
             run axl move again.",
            source_info.axle_version,
            source_info.migrations.len(),
            target_info.axle_version,
            target_info.migrations.len()
        )));
    }
    // An older server ignores `?merge=true` and would run a plain import (or commit a "dry
    // run"), so a merge is only ever asked of a server that lists it.
    let can_merge = target_info.import_modes.iter().any(|m| m == "merge");
    if args.merge && !can_merge {
        return Err(usage(format!(
            "the target {target_url} cannot merge (its import offers no merge mode); upgrade it \
             to an Axle with axl move --merge"
        )));
    }
    let mut merge = args.merge;
    if !target_info.empty && !merge {
        if env.interactive && !args.yes && can_merge {
            f.say(
                env.out,
                Level::Warning,
                format!(
                    "The target {target_url} already holds {}. axl move can merge the source \
                     into it: rows that are the same on both (a project's key, a token, an \
                     agent) are matched, everything else is added.",
                    nonzero_line(&target_info.blocking)
                ),
            );
            merge = true;
        } else {
            return Err(usage(
                crate::shared::protocol::not_empty_text(&target_info.blocking).replacen(
                    "this server",
                    &format!("the target {target_url}"),
                    1,
                ),
            ));
        }
    }
    let total: u64 = source_info.counts.values().sum();
    f.say(
        env.out,
        Level::Success,
        format!(
            "Both servers run Axle {} with the same {} migrations; the target ({}) {}.",
            source_info.axle_version,
            source_info.migrations.len(),
            target_info.backend,
            if target_info.empty {
                "is empty".to_string()
            } else {
                format!(
                    "holds {} records, which stay",
                    target_info.counts.values().sum::<u64>()
                )
            }
        ),
    );
    f.say(
        env.out,
        Level::Info,
        format!(
            "The source ({}) holds {total} records: {}.",
            source_info.backend,
            counts_line(&source_info.counts)
        ),
    );
    f.say(
        env.out,
        Level::Info,
        "Token hashes move too, so every machine keeps working once it points at the target. \
         The source is not changed.",
    );
    // A merge is previewed (the same import, rolled back) before it is confirmed.
    let mut previewed = false;
    if merge && (args.dry_run || !args.yes) {
        let spinner = f.spinner("Previewing the merge (rolled back)");
        let preview = copy(&source, &target, Mode::Merge { dry_run: true }).await?;
        spinner.stop("Merge previewed");
        let summary = merge_summary(&preview.reply, true);
        f.note(env.out, "Merge preview", &summary, &format!("{summary}\n"));
        if args.dry_run {
            f.say(
                env.out,
                Level::Info,
                "This was a dry run: neither server changed. Run it again without --dry-run to \
                 merge.",
            );
            return Ok(MoveReport {
                source: source_url,
                target: target_url,
                imported: preview.imported,
                matched: preview.matched,
                merged: true,
                dry_run: true,
                repoint: None,
                stopped_source: false,
            });
        }
        previewed = true;
    }
    if !args.yes {
        let question = if merge {
            format!("Merge all of it into {target_url}? [y/N]")
        } else {
            format!("Move all of it to {target_url}? [y/N]")
        };
        let go = env
            .prompt
            .confirm(&question, false)
            .map_err(ClientError::Io)?;
        if !go {
            return Err(usage("nothing was moved"));
        }
    }

    // ---- 2. stream the export into the import, 3. verify
    if !f.styled() {
        let _ = writeln!(env.out, "Copying...");
    }
    let mode = if merge {
        Mode::Merge { dry_run: false }
    } else {
        Mode::Fresh
    };
    let spinner = f.spinner("Copying");
    let copied = copy(&source, &target, mode).await?;
    spinner.stop("Copy: done");
    let (imported, matched) = (copied.imported, copied.matched);
    if merge {
        if !previewed {
            let summary = merge_summary(&copied.reply, false);
            f.note(env.out, "Merged", &summary, &format!("{summary}\n"));
        }
        f.say(
            env.out,
            Level::Success,
            format!(
                "Merged {} new records and matched {} already on the target; the target \
                 verified its counts before committing, and they account for the source's, \
                 table by table ({}).",
                imported.values().sum::<u64>(),
                matched.values().sum::<u64>(),
                counts_line(&imported)
            ),
        );
    } else {
        f.say(
            env.out,
            Level::Success,
            format!(
                "Copied {} records; the target verified its counts before committing, and they \
                 match the source's, table by table ({}).",
                imported.values().sum::<u64>(),
                counts_line(&imported)
            ),
        );
    }
    if let Ok(now) = source.info().await {
        let grown: u64 = now
            .counts
            .iter()
            .map(|(t, n)| {
                n.saturating_sub(
                    imported.get(t).copied().unwrap_or(0) + matched.get(t).copied().unwrap_or(0),
                )
            })
            .sum();
        if grown > 0 {
            f.say(
                env.out,
                Level::Warning,
                format!(
                    "Note: the source gained {grown} records while copying; they stay on the \
                     source."
                ),
            );
        }
    }

    // ---- 4. repoint and stop
    let repoint = if args.yes {
        true
    } else {
        env.prompt
            .confirm(
                &format!("Point this machine at the new server {target_url}? [y/N]"),
                false,
            )
            .map_err(ClientError::Io)?
    };
    if repoint {
        let mut cfg = load_config(&dir)?;
        cfg.set_url(
            &crate::client::target_or_default(&dir, None).0.server,
            &target_url,
        )?;
        save_config(&dir, &cfg)?;
    }
    let mut stopped_source = false;
    if from == Side::Local {
        let stop = if args.stop_source {
            true
        } else if args.yes {
            false
        } else {
            env.prompt
                .confirm(
                    "Stop this machine's local service (the old server)? Its data is kept. [y/N]",
                    false,
                )
                .map_err(ClientError::Io)?
        };
        if stop {
            env.hooks.stop_local_service()?;
            stopped_source = true;
            f.say(
                env.out,
                Level::Success,
                "Stopped the local service; its database is kept.",
            );
        }
    }
    f.say(
        env.out,
        Level::Info,
        format!(
            "The source {source_url} is untouched and kept as a rollback: nothing was deleted. \
             Point machines back at it to undo the move."
        ),
    );
    if !repoint {
        f.say(
            env.out,
            Level::Warning,
            format!(
                "This machine still points at its old server; run axl install --server \
                 {target_url} --force to switch it."
            ),
        );
    }
    Ok(MoveReport {
        source: source_url,
        target: target_url.clone(),
        imported,
        matched,
        merged: merge,
        dry_run: false,
        repoint: repoint.then_some(target_url),
        stopped_source,
    })
}

/// The real process: secrets from `AXL_MOVE_FROM_SECRET` / `AXL_MOVE_TO_SECRET`, the
/// browser for approval, launchd or systemd for the local service.
pub struct SystemMoveHooks {
    pub home: PathBuf,
    /// The `axl` the local service unit runs.
    pub axl: PathBuf,
}

impl SystemMoveHooks {
    fn service(&self) -> Result<Box<dyn crate::daemon::ServiceControl>, ClientError> {
        crate::daemon::platform(&self.home, Box::new(crate::daemon::SystemRunner))
            .map_err(|e| usage(e.to_string()))
    }
}

#[async_trait::async_trait]
impl MoveHooks for SystemMoveHooks {
    fn secret(&self, role: Role) -> Option<String> {
        let var = match role {
            Role::Source => "AXL_MOVE_FROM_SECRET",
            Role::Target => "AXL_MOVE_TO_SECRET",
        };
        std::env::var(var).ok().filter(|s| !s.trim().is_empty())
    }

    fn approve(&self, verify_url: &str, _user_code: &str, no_browser: bool) {
        let web = verify_url.to_ascii_lowercase();
        if !no_browser && (web.starts_with("http://") || web.starts_with("https://")) {
            super::login::open_browser(verify_url);
        }
    }

    fn ensure_local_service(&self, url: &str) -> Result<(), ClientError> {
        let dir = AxlDir::new(&self.home);
        let port = load_config(&dir)?.port.unwrap_or(DEFAULT_PORT);
        let ctl = self.service()?;
        let spec = crate::daemon::UnitSpec {
            axl: self.axl.clone(),
            home: self.home.clone(),
            port,
            ..crate::daemon::UnitSpec::default()
        };
        crate::daemon::install_unit(ctl.as_ref(), &dir, &spec)
            .map_err(|e| usage(format!("cannot start the local service on {url}: {e}")))?;
        // The caller probes /readyz next; give the service a moment to bind its port.
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(usage(format!(
            "the local service did not answer on {url} within 15 s; see axl service logs"
        )))
    }

    fn local_service_state(&self) -> Result<crate::daemon::ServiceState, ClientError> {
        self.service()?
            .status()
            .map_err(|e| usage(format!("cannot inspect the local service: {e}")))
    }

    fn restart_local_service(&self) -> Result<(), ClientError> {
        self.service()?
            .restart()
            .map_err(|e| usage(format!("cannot restart the local service: {e}")))
    }

    fn stop_local_service(&self) -> Result<(), ClientError> {
        self.service()?
            .stop()
            .map_err(|e| usage(format!("cannot stop the local service: {e}")))
    }
}
