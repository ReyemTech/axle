//! `axl install`: make sure there is a server (logging in or setting up local mode when
//! needed), then configure every detected harness, and print a summary table.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use time::OffsetDateTime;

use super::flow::{Flow, Level};
use super::login::{
    LoginArgs, LoginHooks, ask_host, login_with_prompt, normalise_url, suggested_host,
};
use crate::bridge::sanitize_label;
use crate::client::{
    Api, AxlDir, ClientError, load_config, read_token, resolve_host,
    resolve_server_url_with_warning, save_config, write_token,
};

use crate::daemon::{DEFAULT_PORT, NoServiceManager, ServiceControl, UnitSpec, install_unit};
use crate::install::{
    EditError, Harness, Manifest, ManifestEntry, Plan, antigravity, apply, axl_path, claude_code,
    codex, copilot, cursor, deepseek, devin, gemini, goose, grok, hermes, kiro, openclaw, opencode,
    openhands, qwen, render_diff,
};

/// How long local mode waits for the freshly installed service to answer `/readyz`.
const LOCAL_READY_TIMEOUT: Duration = Duration::from_secs(15);
const LOCAL_READY_POLL: Duration = Duration::from_millis(200);

const WHERE_QUESTION: &str = "Run Axle on this machine, or connect to a server?";
const WHERE_OPTIONS: [&str; 2] = ["This machine", "A server"];

/// Questions install asks on an interactive terminal. Tests script the answers.
pub trait Prompt {
    /// The index of the chosen option.
    fn choose(&self, question: &str, options: &[&str]) -> io::Result<usize>;
    /// A line of free text, trimmed.
    fn ask(&self, question: &str) -> io::Result<String>;

    /// A yes/no question. `question` keeps the plain `[y/N]` hint the typed prompt shows;
    /// only `y`/`yes` mean yes, and an empty answer takes `default`.
    fn confirm(&self, question: &str, default: bool) -> io::Result<bool> {
        Ok(super::prompt::is_yes(&self.ask(question)?, default))
    }

    /// Free text with an optional `default` (taken on an empty answer), asked again until
    /// `validate` accepts it; returns the value `validate` produced. The plain question is
    /// `"{question} [{default}]:"`.
    fn input(
        &self,
        question: &str,
        default: Option<&str>,
        validate: fn(&str) -> Result<String, String>,
    ) -> io::Result<String> {
        let shown = super::prompt::plain_input_question(question, default);
        loop {
            let answer = self.ask(&shown)?;
            if answer.trim().is_empty()
                && let Some(d) = default
            {
                return Ok(d.to_string());
            }
            if let Ok(v) = validate(&answer) {
                return Ok(v);
            }
        }
    }
}

/// Asks on stdout and reads answers from stdin.
pub struct TerminalPrompt;

impl TerminalPrompt {
    fn read_line() -> io::Result<String> {
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "no answer (stdin closed); re-run with --yes, --local or --server URL",
            ));
        }
        Ok(line.trim().to_string())
    }
}

impl Prompt for TerminalPrompt {
    fn choose(&self, question: &str, options: &[&str]) -> io::Result<usize> {
        let mut stdout = io::stdout();
        writeln!(stdout, "{question}")?;
        for (i, o) in options.iter().enumerate() {
            writeln!(stdout, "  {}) {o}", i + 1)?;
        }
        loop {
            write!(stdout, "Choose 1-{} [1]: ", options.len())?;
            stdout.flush()?;
            let answer = Self::read_line()?;
            if answer.is_empty() {
                return Ok(0);
            }
            match answer.parse::<usize>() {
                Ok(n) if (1..=options.len()).contains(&n) => return Ok(n - 1),
                _ => writeln!(stdout, "Type a number from 1 to {}.", options.len())?,
            }
        }
    }

    fn ask(&self, question: &str) -> io::Result<String> {
        let mut stdout = io::stdout();
        write!(stdout, "{question} ")?;
        stdout.flush()?;
        Self::read_line()
    }
}

pub struct InstallArgs {
    pub server: Option<String>,
    pub code: Option<String>,
    /// Empty means every harness.
    pub harness: Vec<Harness>,
    pub local: bool,
    pub dry_run: bool,
    pub yes: bool,
    /// Switch to `server` without asking when this machine is connected elsewhere.
    pub force: bool,
    /// Port for the local service (implies local mode).
    pub port: Option<u16>,
    /// This machine's name (`--host`); otherwise the suggested one, which a person may edit.
    pub host: Option<String>,
    /// Turn on Codex's daemon remote control without asking (`--codex-remote-control`).
    pub codex_remote_control: bool,
    /// Add a shell function that starts Codex with Axle's opening prompt.
    pub codex_launcher: bool,
}

/// Builds the service manager on demand, so runs that never need local mode never probe
/// launchd or systemd.
pub type ServiceFactory<'a> = &'a dyn Fn() -> Result<Box<dyn ServiceControl>, NoServiceManager>;

/// Everything install takes from the process, so tests can substitute each part.
pub struct InstallEnv<'a> {
    pub home: PathBuf,
    pub path_env: Option<OsString>,
    pub current_exe: PathBuf,
    /// Whether stdin is a terminal a person can answer on.
    pub interactive: bool,
    pub prompt: &'a dyn Prompt,
    pub out: &'a mut dyn Write,
    pub service: ServiceFactory<'a>,
    /// Factory for the local reviewer unit, used by full service uninstall.
    pub reviewer_service: Option<ServiceFactory<'a>>,
    pub login_hooks: LoginHooks,
    /// Names this run's backups.
    pub now: OffsetDateTime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Configured,
    AlreadyConfigured,
    /// What to do by hand (the editor's message, with the snippet).
    NeedsManual(String),
    NotFound,
}

#[derive(Clone, Debug)]
pub struct HarnessRow {
    pub harness: Harness,
    pub outcome: Outcome,
    pub next_step: Option<String>,
}

#[derive(Debug)]
pub struct InstallReport {
    pub rows: Vec<HarnessRow>,
    pub server_warning: Option<String>,
}

impl InstallReport {
    /// 0 when at least one harness was configured or already was, else 1.
    pub fn exit_code(&self) -> ExitCode {
        let ok = self
            .rows
            .iter()
            .any(|r| matches!(r.outcome, Outcome::Configured | Outcome::AlreadyConfigured));
        if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

pub(super) fn display_name(h: Harness) -> &'static str {
    match h {
        Harness::ClaudeCode => "Claude Code",
        Harness::Codex => "Codex",
        Harness::Copilot => "Copilot CLI",
        Harness::Opencode => "OpenCode",
        Harness::Qwen => "Qwen Code",
        Harness::Goose => "Goose",
        Harness::Deepseek => "DeepSeek",
        Harness::Gemini => "Gemini CLI",
        Harness::Cursor => "Cursor",
        Harness::Grok => "Grok Build",
        Harness::Kiro => "Kiro CLI",
        Harness::Devin => "Devin CLI",
        Harness::Openclaw => "OpenClaw",
        Harness::Openhands => "OpenHands",
        Harness::Antigravity => "Antigravity",
        Harness::Hermes => "Hermes Agent",
    }
}

fn next_step(h: Harness) -> &'static str {
    match h {
        Harness::ClaudeCode => "restart Claude Code",
        Harness::Codex => "restart Codex and trust the new hooks",
        Harness::Copilot => "restart Copilot (start it with `axl copilot` to make it wakeable)",
        Harness::Opencode => "restart OpenCode",
        Harness::Qwen => "restart Qwen Code",
        Harness::Goose => "restart Goose",
        Harness::Deepseek => "restart dsh",
        Harness::Gemini => "restart Gemini CLI",
        Harness::Cursor => "restart Cursor",
        Harness::Grok => "restart Grok",
        Harness::Kiro => "restart kiro-cli",
        Harness::Devin => "restart devin",
        Harness::Openclaw => "start a new OpenClaw session (the gateway reloads openclaw.json)",
        Harness::Openhands => {
            "start a new OpenHands conversation (the plugin loads per conversation)"
        }
        Harness::Antigravity => "restart Antigravity (agy or the App)",
        Harness::Hermes => "restart Hermes Agent and approve Axle's hook",
    }
}

fn unreachable_warning(url: &str) -> String {
    format!("Could not reach {url}. Check the VPN or URL, run axl status, or run axl login again.")
}

pub async fn install(
    env: &mut InstallEnv<'_>,
    args: InstallArgs,
) -> Result<InstallReport, ClientError> {
    let dir = AxlDir::new(&env.home);
    // Read everything install depends on before changing anything: a corrupt manifest
    // or config must stop the run before a code is redeemed or a service installed.
    let mut manifest = Manifest::load(&dir).map_err(|e| usage(e.to_string()))?;
    load_config(&dir).map_err(|e| {
        usage(format!(
            "cannot read {}: {e}; fix or remove it, then re-run",
            dir.config_path().display()
        ))
    })?;

    let f = super::flow::current();
    f.intro(format!("axl install {}", crate::version::VERSION));
    let server_warning = ensure_server(env, &dir, &args).await?;
    if let Some(wanted) = args.host.as_deref().map(sanitize_label) {
        let (named, _) = resolve_host(std::env::var("AXL_HOST").ok().as_deref(), Some(&dir));
        if named != wanted && !args.dry_run {
            f.say(
                env.out,
                Level::Warning,
                format!(
                    "This machine is already connected as {named}; run `axl host rename \
                     {wanted}` to rename it."
                ),
            );
        }
    }

    let axl = axl_path(&env.current_exe, env.path_env.as_deref());
    f.extra(Level::Step, "Configuring harnesses");
    let rows = configure_harnesses(env, &dir, &axl, &args, &mut manifest, false, None)?;
    if rows
        .iter()
        .any(|row| row.harness == Harness::Opencode && row.outcome != Outcome::NotFound)
        && let Some(value) =
            super::status::opencode_wake_value(&env.home, env.path_env.as_deref()).await
    {
        f.say(
            env.out,
            Level::Info,
            redact(&format!("OpenCode wake: {value}")),
        );
    }
    if f.styled() {
        flow_summary(f, &rows, args.dry_run, server_warning.as_deref());
    } else {
        print_summary(env.out, &rows, args.dry_run, server_warning.as_deref());
    }
    Ok(InstallReport {
        rows,
        server_warning,
    })
}

/// The line `axl install --refresh` prints when harness configs changed, followed by their
/// display names joined with ", ". `axl upgrade` reads it back from the new binary's output.
pub const RESTART_PREFIX: &str = "Restart these harness sessions: ";

/// What `axl install --refresh` found: `None` when nothing is installed (no manifest or no
/// harness entries), else one row per recorded harness.
#[derive(Debug)]
pub struct RefreshReport {
    pub rows: Option<Vec<HarnessRow>>,
}

impl RefreshReport {
    /// The harnesses whose configs this run changed (or, on a dry run, would change).
    pub fn changed(&self) -> Vec<Harness> {
        self.rows
            .iter()
            .flatten()
            .filter(|r| r.outcome == Outcome::Configured)
            .map(|r| r.harness)
            .collect()
    }

    /// 1 when a recorded harness needs a manual step, else 0 (including "nothing installed").
    pub fn exit_code(&self) -> ExitCode {
        let manual = self
            .rows
            .iter()
            .flatten()
            .any(|r| matches!(r.outcome, Outcome::NeedsManual(_)));
        if manual {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }
}

/// `axl install --refresh`: re-applies this axl's config to the harnesses the manifest
/// already records, and nothing else. It never logs in, never sets up local mode, never asks
/// (whatever `env.interactive` says), and does nothing when nothing is installed. Run by
/// `axl upgrade` through the upgraded binary, so harness configs match the new axl.
pub fn refresh(env: &mut InstallEnv<'_>, dry_run: bool) -> Result<RefreshReport, ClientError> {
    refresh_with(env, dry_run, true, None)
}

/// `refresh`. Without `probe_codex` it starts no process: Codex keeps the delegation hooks
/// its config already has instead of asking `codex --version` (which may take seconds), so
/// a SessionStart hook can run it inside its budget. `axl` is the path the configs name, as
/// is; `None` resolves it from `current_exe` and PATH, as `axl install` does.
pub fn refresh_with(
    env: &mut InstallEnv<'_>,
    dry_run: bool,
    probe_codex: bool,
    axl: Option<PathBuf>,
) -> Result<RefreshReport, ClientError> {
    let dir = AxlDir::new(&env.home);
    let mut manifest = Manifest::load(&dir).map_err(|e| usage(e.to_string()))?;
    let recorded = manifest.harnesses();
    if recorded.is_empty() {
        let _ = writeln!(
            env.out,
            "Nothing installed: {} records no harness, so there is nothing to refresh. \
             Run `axl install` to set this machine up.",
            dir.manifest_path().display()
        );
        return Ok(RefreshReport { rows: None });
    }
    env.interactive = false;
    let args = InstallArgs {
        server: None,
        code: None,
        harness: recorded,
        local: false,
        dry_run,
        yes: true,
        force: false,
        port: None,
        host: None,
        codex_remote_control: false,
        codex_launcher: false,
    };
    let axl = axl.unwrap_or_else(|| axl_path(&env.current_exe, env.path_env.as_deref()));
    let delegations = (!probe_codex).then(|| codex::installed_delegations(&env.home));
    let rows = configure_harnesses(env, &dir, &axl, &args, &mut manifest, true, delegations)?;
    let report = RefreshReport { rows: Some(rows) };
    let names = |hs: &[Harness]| {
        hs.iter()
            .map(|h| display_name(*h))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let rows = report.rows.as_deref().unwrap_or_default();
    for r in rows {
        if r.outcome == Outcome::NotFound {
            let _ = writeln!(
                env.out,
                "{}: recorded in the manifest but not found on this machine; skipped.",
                display_name(r.harness)
            );
        }
    }
    let version = crate::version::VERSION;
    let changed = report.changed();
    if dry_run {
        if changed.is_empty() {
            let _ = writeln!(env.out, "Dry run: no harness config would change.");
        } else {
            let _ = writeln!(
                env.out,
                "Dry run: nothing was written. Would update: {}",
                names(&changed)
            );
        }
    } else if changed.is_empty() {
        let _ = writeln!(
            env.out,
            "Refreshed for axl {version}: no harness config changed."
        );
    } else {
        let _ = writeln!(
            env.out,
            "Refreshed for axl {version}: updated {}.",
            names(&changed)
        );
        let _ = writeln!(env.out, "{RESTART_PREFIX}{}", names(&changed));
    }
    Ok(report)
}

/// Step 1. Returns a warning for the summary when the configured server is unreachable.
async fn ensure_server(
    env: &mut InstallEnv<'_>,
    dir: &AxlDir,
    args: &InstallArgs,
) -> Result<Option<String>, ClientError> {
    if args.local || args.port.is_some() {
        return local_mode(env, dir, args, args.port).await.map(|()| None);
    }
    let has_token = read_token(None, dir).is_ok();
    let cfg = load_config(dir)?;
    let configured =
        cfg.server_url.is_some() || cfg.current_name() != crate::client::DEFAULT_SERVER;
    let (current, _) = resolve_server_url_with_warning(None, dir);

    if let Some(server) = &args.server {
        let url = normalise_url(server)?;
        if has_token && current == url {
            // A token file is not proof of access: ask the server before skipping.
            let saved = read_token(None, dir).map_err(usage)?;
            match Api::for_target(dir, &url).whoami(&saved).await {
                Ok(_) => {
                    if args.code.is_some() {
                        super::flow::current().say(
                            env.out,
                            Level::Info,
                            format!("Already connected to {url}; the code was not used."),
                        );
                    }
                    return Ok(server_step(&url, check_server(&url).await));
                }
                // Revoked, or the server's database was replaced: enroll again.
                Err(ClientError::Server(m)) if m == "unauthorized" || m == "HTTP 401" => {
                    super::flow::current().say(
                        env.out,
                        Level::Warning,
                        format!("The saved token for {url} was rejected; connecting again."),
                    );
                }
                // Cannot tell. An explicit code is intent to enroll; otherwise say so.
                Err(e) if args.code.is_none() => {
                    return Err(usage(format!(
                        "cannot check this machine's token with {url}: {e}; retry, or run \
                         `axl install --server {url} --code CODE` with a new code"
                    )));
                }
                Err(_) => {}
            }
            return log_in(env, url, args.code.clone(), args, false)
                .await
                .map(|()| None);
        }
        let mut force = args.force;
        if has_token && !args.dry_run {
            // An explicit code or --force is consent; otherwise ask, or say how to consent.
            if args.code.is_some() || args.force {
                super::flow::current().say(
                    env.out,
                    Level::Step,
                    format!("Switching from {current} to {url}"),
                );
                force = true;
            } else if env.interactive && !args.yes {
                let switch = env
                    .prompt
                    .confirm(
                        &format!("This machine is connected to {current}. Switch to {url}? [y/N]"),
                        false,
                    )
                    .map_err(ClientError::Io)?;
                if !switch {
                    return Err(usage(format!(
                        "staying connected to {current}; run `axl install --server {url} --force` \
                         to switch"
                    )));
                }
                super::flow::current().say(
                    env.out,
                    Level::Step,
                    format!("Switching from {current} to {url}"),
                );
                force = true;
            } else {
                return Err(usage(format!(
                    "already connected to {current}; run `axl install --server {url} --force` \
                     to switch this machine"
                )));
            }
        }
        return log_in(env, url, args.code.clone(), args, force)
            .await
            .map(|()| None);
    }

    if has_token || configured {
        let mut warning = check_server(&current).await;
        if !has_token {
            let no_token =
                format!("This machine has no token for {current}; run axl login {current}.");
            warning = Some(match warning {
                Some(w) => format!("{w} {no_token}"),
                None => no_token,
            });
        }
        return Ok(server_step(&current, warning));
    }

    if env.interactive && !args.yes {
        let choice = env
            .prompt
            .choose(WHERE_QUESTION, &WHERE_OPTIONS)
            .map_err(ClientError::Io)?;
        if choice == 1 {
            let raw = env
                .prompt
                .ask("Server URL (for example https://axle.example.com):")
                .map_err(ClientError::Io)?;
            let url = normalise_url(&raw)?;
            return log_in(env, url, None, args, false).await.map(|()| None);
        }
    }
    local_mode(env, dir, args, None).await.map(|()| None)
}

/// The styled flow's line for a server this machine is already connected to (the plain
/// output has none: the summary carries the warning).
fn server_step(url: &str, warning: Option<String>) -> Option<String> {
    let f = super::flow::current();
    match &warning {
        Some(_) => f.extra(
            Level::Warning,
            format!("Server: {url}, not ready (see the warning below)"),
        ),
        None => f.extra(Level::Success, format!("Server: connected to {url}")),
    }
    warning
}

async fn check_server(url: &str) -> Option<String> {
    match Api::new(url).readyz().await {
        Ok(()) => None,
        Err(_) => Some(unreachable_warning(url)),
    }
}

/// The `axl login` flow (code exchange, or the device flow without a code). `force`
/// switches servers; the caller has already got consent for that.
async fn log_in(
    env: &mut InstallEnv<'_>,
    url: String,
    code: Option<String>,
    args: &InstallArgs,
    force: bool,
) -> Result<(), ClientError> {
    if args.dry_run {
        super::flow::current().say_as(
            env.out,
            Level::Info,
            &format!("would log in to {url}"),
            &format!("Server: would log in to {url}"),
        );
        return Ok(());
    }
    let hooks = std::mem::take(&mut env.login_hooks);
    let prompt = env.interactive.then_some(env.prompt);
    login_with_prompt(
        &env.home,
        LoginArgs {
            url: Some(url),
            code,
            no_browser: false,
            force,
            host: args.host.clone(),
            yes: args.yes,
        },
        env.out,
        hooks,
        prompt,
    )
    .await
    .map(|_| ())
}

/// The name local mode gives this machine: `--host`, else the suggestion, asked about on an
/// interactive terminal unless `--yes`.
fn local_host(
    env: &InstallEnv<'_>,
    dir: &AxlDir,
    args: &InstallArgs,
) -> Result<String, ClientError> {
    if let Some(h) = &args.host {
        return Ok(sanitize_label(h));
    }
    let suggested = suggested_host(dir, std::env::var("AXL_HOST").ok().as_deref());
    if env.interactive && !args.yes {
        return ask_host(env.prompt, "Name this machine", &suggested);
    }
    Ok(suggested)
}

/// Installs the background service, waits for it, and connects this machine to it with a
/// token minted straight from the local database.
async fn local_mode(
    env: &mut InstallEnv<'_>,
    dir: &AxlDir,
    args: &InstallArgs,
    port: Option<u16>,
) -> Result<(), ClientError> {
    let dry_run = args.dry_run;
    let cfg = load_config(dir)?;
    let port = port.or(cfg.port).unwrap_or(DEFAULT_PORT);
    let url = format!("http://127.0.0.1:{port}");
    let token = read_token(None, dir).ok();
    let (current, _) = resolve_server_url_with_warning(None, dir);
    if token.is_some() && current != url {
        return Err(usage(format!(
            "already connected to {current}; run `axl logout` first to switch this machine \
             to a local server"
        )));
    }
    if dry_run {
        super::flow::current().say_as(
            env.out,
            Level::Info,
            &format!("would install the local service on {url}"),
            &format!("Local service: would install on {url}"),
        );
        return Ok(());
    }

    let service = (env.service)().map_err(|e| usage(e.to_string()))?;
    let spec = UnitSpec {
        axl: axl_path(&env.current_exe, env.path_env.as_deref()),
        home: env.home.clone(),
        port,
        ..UnitSpec::default()
    };
    install_unit(service.as_ref(), dir, &spec).map_err(|e| usage(e.to_string()))?;
    let f = super::flow::current();
    f.say(
        env.out,
        Level::Success,
        format!("Local service installed on {url}"),
    );
    let spinner = f.spinner(format!("Waiting for the local service on {url}"));
    match wait_ready(&url).await {
        Ok(()) => spinner.stop(format!("Local service ready on {url}")),
        Err(e) => {
            spinner.error("Local service did not answer");
            return Err(e);
        }
    }

    if let Some(t) = &token {
        match Api::for_target(dir, &url).whoami(t).await {
            Ok(_) => {
                f.say(
                    env.out,
                    Level::Success,
                    format!("Already connected to {url}"),
                );
                return Ok(());
            }
            // The local server does not know this token (say, after `--purge`): mint anew.
            Err(ClientError::Server(m)) if m == "unauthorized" || m == "HTTP 401" => {}
            // Anything else would mint a token on every re-run; say what went wrong.
            Err(e) => {
                return Err(usage(format!(
                    "cannot check this machine's token with {url}: {e}; see `axl service logs`"
                )));
            }
        }
    }
    let host = local_host(env, dir, args)?;
    let token = mint_local_token(env, dir, &format!("{host} (local)")).await?;
    write_token(dir, &token)?;
    // Load, modify, save: the port install_unit recorded stays.
    let mut cfg = load_config(dir)?;
    cfg.set_url(&crate::client::target_or_default(dir, None).0.server, &url)?;
    cfg.host = Some(host.clone());
    save_config(dir, &cfg)?;
    f.say(
        env.out,
        Level::Success,
        format!("Connected to {url} as {host}"),
    );
    Ok(())
}

/// A new token labelled `label`, minted straight from the local service's database.
#[cfg(feature = "server")]
async fn mint_local_token(
    _env: &InstallEnv<'_>,
    dir: &AxlDir,
    label: &str,
) -> Result<String, ClientError> {
    use std::sync::Arc;

    use crate::clock::{Clock, SystemClock};
    use crate::service::auth::AuthService;
    use crate::store::Store;
    use crate::store::sqlite::SqliteStore;

    let db = format!("sqlite://{}", dir.db_path().display());
    let store: Arc<dyn Store> = Arc::new(SqliteStore::connect(&db).await.map_err(|e| {
        usage(format!(
            "cannot open the local database {}: {e}",
            dir.db_path().display()
        ))
    })?);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let (_, token) = AuthService::new(store, clock)
        .create(label)
        .await
        .map_err(|e| usage(format!("cannot create a token: {e}")))?;
    Ok(token)
}

/// A new token labelled `label`, minted by `axl-server token create` on the local service's
/// database (a thin `axl` has no database code of its own).
#[cfg(not(feature = "server"))]
async fn mint_local_token(
    env: &InstallEnv<'_>,
    dir: &AxlDir,
    label: &str,
) -> Result<String, ClientError> {
    let server = super::forward::target(
        "token create",
        &env.current_exe,
        env.path_env.as_deref(),
        false,
        || {
            let exe = env
                .current_exe
                .canonicalize()
                .unwrap_or_else(|_| env.current_exe.clone());
            super::upgrade::detect(&exe, &env.home, &|k| std::env::var(k).ok())
        },
    )
    .map_err(usage)?;
    let out = tokio::process::Command::new(&server)
        .args(["token", "create", "--label", label])
        .env(
            "DATABASE_URL",
            format!("sqlite://{}", dir.db_path().display()),
        )
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| usage(format!("running {} failed: {e}", server.display())))?;
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || token.is_empty() {
        return Err(usage(format!(
            "cannot create a token: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(token)
}

async fn wait_ready(url: &str) -> Result<(), ClientError> {
    let api = Api::new(url);
    let deadline = Instant::now() + LOCAL_READY_TIMEOUT;
    loop {
        if api.readyz().await.is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(usage(format!(
                "the local service did not answer on {url} within {} s; see `axl service logs`",
                LOCAL_READY_TIMEOUT.as_secs()
            )));
        }
        tokio::time::sleep(LOCAL_READY_POLL).await;
    }
}

/// One harness's planned part of the run.
struct Planned {
    harness: Harness,
    plan: Plan,
    entries: Vec<ManifestEntry>,
    adopted: Vec<String>,
}

/// `path_env` is the PATH install was given; Codex's delegation hooks depend on the
/// `codex` found there (`codex::delegation_hooks`).
fn plan_for(
    h: Harness,
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
    path_env: Option<&std::ffi::OsStr>,
    codex_delegations: Option<bool>,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    match h {
        Harness::ClaudeCode => claude_code::plan_install(home, axl, manifest, claude_code::MODE),
        Harness::Codex => codex::plan_install(
            home,
            axl,
            manifest,
            codex_delegations
                .unwrap_or_else(|| codex::delegation_hooks(path_env.and_then(|p| p.to_str()))),
        ),
        Harness::Copilot => copilot::plan_install(home, axl, manifest),
        Harness::Opencode => opencode::plan_install(home, axl, manifest),
        Harness::Qwen => qwen::plan_install(home, axl, manifest),
        Harness::Goose => goose::plan_install(home, axl, manifest),
        Harness::Deepseek => deepseek::plan_install(home, axl, manifest),
        Harness::Gemini => gemini::plan_install(home, axl, manifest),
        Harness::Cursor => cursor::plan_install(home, axl, manifest),
        Harness::Grok => grok::plan_install(home, axl, manifest),
        Harness::Kiro => kiro::plan_install(home, axl, manifest),
        Harness::Devin => devin::plan_install(home, axl, manifest),
        Harness::Openclaw => openclaw::plan_install(home, axl, manifest),
        Harness::Openhands => openhands::plan_install(home, axl, manifest),
        Harness::Antigravity => antigravity::plan_install(home, axl, manifest),
        Harness::Hermes => hermes::plan_install(home, axl, manifest),
    }
}

/// The config directories earlier installs of `h` wrote to, for the harnesses whose
/// directory the environment decides (`$COPILOT_HOME`, `$DSH_HOME`, `$OPENCLAW_*`,
/// `$HERMES_HOME`), so possibly several; empty for the rest, whose paths depend only on the home directory.
fn recorded_dirs(h: Harness, manifest: &Manifest) -> Vec<PathBuf> {
    match h {
        Harness::Copilot => copilot::recorded_dirs(manifest),
        Harness::Deepseek => deepseek::recorded_dirs(manifest),
        Harness::Openclaw => openclaw::recorded_dirs(manifest),
        Harness::Openhands => openhands::recorded_dirs(manifest),
        Harness::Hermes => hermes::recorded_dirs(manifest),
        _ => Vec::new(),
    }
}

/// `plan_in` for each of `dirs` that still exists, merged into one plan: `None` when none
/// does (the harness is gone from this machine).
#[allow(clippy::type_complexity)]
fn plan_dirs(
    h: Harness,
    dirs: &[PathBuf],
    axl: &Path,
    manifest: &Manifest,
) -> Option<Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError>> {
    let mut merged: Option<(Plan, Vec<ManifestEntry>, Vec<String>)> = None;
    for dir in dirs.iter().filter(|d| d.is_dir()) {
        match plan_in(h, dir, axl, manifest) {
            Ok(p) => merge_plan(merged.get_or_insert_with(Default::default), p),
            Err(e) => return Some(Err(e)),
        }
    }
    merged.map(Ok)
}

/// Adds `p` to `m`, skipping the files and links `m` already plans.
fn merge_plan(
    m: &mut (Plan, Vec<ManifestEntry>, Vec<String>),
    (plan, entries, adopted): (Plan, Vec<ManifestEntry>, Vec<String>),
) {
    let known: HashSet<PathBuf> = m.0.edits.iter().map(|e| e.path.clone()).collect();
    let known_links: HashSet<PathBuf> = m.0.links.iter().map(|l| l.path.clone()).collect();
    m.0.edits
        .extend(plan.edits.into_iter().filter(|e| !known.contains(&e.path)));
    m.0.links.extend(
        plan.links
            .into_iter()
            .filter(|l| !known_links.contains(&l.path)),
    );
    for n in plan.notes {
        if !m.0.notes.contains(&n) {
            m.0.notes.push(n);
        }
    }
    // `Manifest::record` drops the entries both plans name.
    m.1.extend(entries);
    m.2.extend(adopted);
}

/// `plan_for` in an explicit config directory (`recorded_dirs`).
fn plan_in(
    h: Harness,
    dir: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    match h {
        Harness::Copilot => copilot::plan_install_in(dir, axl, manifest),
        Harness::Deepseek => deepseek::plan_install_in(dir, axl, manifest),
        Harness::Openclaw => openclaw::plan_install_in(dir, axl, manifest),
        Harness::Openhands => openhands::plan_install_in(dir, axl, manifest),
        Harness::Hermes => hermes::plan_install_in(dir, axl, manifest),
        other => unreachable!("{other:?} has no recorded directory"),
    }
}

fn changes_something(plan: &Plan) -> bool {
    plan.edits.iter().any(|e| e.before != e.after)
        || plan.links.iter().any(|l| l.target != l.before)
}

/// Steps 2 and 3: detect, plan each harness, merge, then print (dry run) or apply.
/// `refresh` (`axl install --refresh`) skips the Codex remote-control step, which can ask.
/// `codex_delegations` decides Codex's delegation hooks without probing `codex` (`None`:
/// probe).
fn configure_harnesses(
    env: &mut InstallEnv<'_>,
    dir: &AxlDir,
    axl: &Path,
    args: &InstallArgs,
    manifest: &mut Manifest,
    refresh: bool,
    codex_delegations: Option<bool>,
) -> Result<Vec<HarnessRow>, ClientError> {
    let mut rows = Vec::new();
    let mut planned: Vec<Planned> = Vec::new();
    let mut manual: Vec<String> = Vec::new();
    // A recorded harness a repoint or refresh could not plan: `manifest.axl` stays, so a re-run
    // retries it.
    let mut repoint_failed = false;
    // `manifest.axl` is machine-wide, so an install from another axl also repoints every
    // recorded harness it was not asked for; otherwise those keep naming the old binary.
    let repath = !refresh && manifest.axl.as_deref() != Some(axl);
    let recorded_harnesses = manifest.harnesses();
    let mut extra: Vec<Harness> = Vec::new();
    for h in Harness::ALL {
        let asked = args.harness.is_empty() || args.harness.contains(&h);
        let also = !asked && repath && recorded_harnesses.contains(&h);
        if !asked && !also {
            continue;
        }
        // A refresh goes to the directory the manifest recorded for a harness whose
        // directory comes from the environment (`$COPILOT_HOME`, `$DSH_HOME`, `$OPENCLAW_*`,
        // `$HERMES_HOME`), never to wherever the current environment points.
        let recorded = if refresh || repath {
            recorded_dirs(h, manifest)
        } else {
            Vec::new()
        };
        let plan_here = || {
            h.detect(&env.home, env.path_env.as_deref()).then(|| {
                // A repointed Codex keeps the delegation hooks it has, without probing `codex`.
                let delegations = if also && h == Harness::Codex {
                    Some(codex::installed_delegations(&env.home))
                } else {
                    codex_delegations
                };
                plan_for(
                    h,
                    &env.home,
                    axl,
                    manifest,
                    env.path_env.as_deref(),
                    delegations,
                )
            })
        };
        let plan = if recorded.is_empty() {
            plan_here()
        } else if refresh || also {
            plan_dirs(h, &recorded, axl, manifest)
        } else {
            // Asked for, from another axl: the current directory and the ones installed before.
            match (plan_here(), plan_dirs(h, &recorded, axl, manifest)) {
                (Some(Err(e)), _) | (_, Some(Err(e))) => Some(Err(e)),
                (Some(Ok(mut a)), Some(Ok(b))) => {
                    merge_plan(&mut a, b);
                    Some(Ok(a))
                }
                (a, b) => a.or(b),
            }
        };
        // A harness whose directory is gone counts as uninstalled, so `manifest.axl` moves on
        // without it; holding it back would pin every other harness to the old axl for good.
        let Some(plan) = plan else {
            if !also {
                rows.push(HarnessRow {
                    harness: h,
                    outcome: Outcome::NotFound,
                    next_step: None,
                });
            }
            continue;
        };
        if also {
            extra.push(h);
        }
        match plan {
            Ok((plan, entries, adopted)) => planned.push(Planned {
                harness: h,
                plan,
                entries,
                adopted,
            }),
            Err(e) => {
                manual.push(format!("{}: {e}", display_name(h)));
                repoint_failed |= (repath || refresh) && recorded_harnesses.contains(&h);
                rows.push(HarnessRow {
                    harness: h,
                    outcome: Outcome::NeedsManual(redact(&e.to_string())),
                    next_step: Some(if repath {
                        "make the change shown above, then re-run this command, or \
                         `axl install --refresh`"
                            .into()
                    } else {
                        "make the change shown above, then re-run".into()
                    }),
                });
            }
        }
    }

    if args.codex_launcher {
        match codex::plan_launcher(&env.home, axl, manifest) {
            Ok((plan, entries)) => planned.push(Planned {
                harness: Harness::Codex,
                plan,
                entries,
                adopted: Vec::new(),
            }),
            Err(e) => {
                manual.push(format!("Codex launcher: {e}"));
                rows.push(HarnessRow {
                    harness: Harness::Codex,
                    outcome: Outcome::NeedsManual(redact(&e.to_string())),
                    next_step: Some("make the change shown above, then re-run".into()),
                });
            }
        }
    }

    // Merge in the order of `Harness::ALL`. When two editors change the same
    // file (the adopted AXL_SERVER_URL moving into ~/.axl/config.toml), the first wins and
    // the later edit, with its manifest entries for that file, is dropped.
    let mut merged = Plan::default();
    let mut changed_paths: HashSet<PathBuf> = HashSet::new();
    for p in &mut planned {
        let mut dropped: Vec<PathBuf> = Vec::new();
        for e in std::mem::take(&mut p.plan.edits) {
            if e.before != e.after && !changed_paths.insert(e.path.clone()) {
                dropped.push(e.path);
                continue;
            }
            p.plan.edits.push(e);
        }
        p.entries.retain(|en| !dropped.contains(&en.file));
        merged.edits.extend(p.plan.edits.iter().cloned());
        merged.links.extend(p.plan.links.iter().cloned());
        merged.notes.extend(p.plan.notes.iter().cloned());
    }

    // Everything below can quote the user's files (a hand-made entry may carry a token),
    // so it all goes through `redact`.
    // `install --refresh` stays plain whatever the process selected.
    let f = if refresh {
        Flow::Plain
    } else {
        super::flow::current()
    };
    for m in &manual {
        let plain = format!("{}\n", redact(&format!("needs manual step: {m}")));
        f.note(env.out, "Needs a manual step", &redact(m), &plain);
    }
    for p in &planned {
        for a in &p.adopted {
            f.say(
                env.out,
                Level::Info,
                redact(&format!("adopted hand-made {a}")),
            );
        }
    }

    if args.dry_run {
        let diff = redact(&render_diff(&merged));
        if f.styled() {
            dry_run_files(f, &merged, &env.home);
        } else if !diff.is_empty() {
            let _ = write!(env.out, "{diff}");
        }
    } else {
        for n in &merged.notes {
            f.say_as(
                env.out,
                Level::Info,
                &redact(&format!("note: {n}")),
                &redact(&format!("Note: {n}")),
            );
        }
        // Also tightens an existing ~/.axl to 0700, and must precede apply, which would
        // otherwise create it with the default mode.
        dir.ensure()?;
        apply_and_record(&planned, dir, axl, manifest, env.now, repoint_failed)?;
    }
    // A Codex only repointed never asks about remote control.
    if !refresh
        && planned.iter().any(|p| p.harness == Harness::Codex)
        && (args.codex_launcher || !extra.contains(&Harness::Codex))
    {
        codex_remote_control(env, dir, args, manifest)?;
    }

    for p in &planned {
        let changed = changes_something(&p.plan);
        if changed && !args.dry_run && extra.contains(&p.harness) {
            f.say(
                env.out,
                Level::Info,
                format!(
                    "{}: also updated, its config named another axl",
                    display_name(p.harness)
                ),
            );
        }
        rows.push(HarnessRow {
            harness: p.harness,
            outcome: if changed {
                Outcome::Configured
            } else {
                Outcome::AlreadyConfigured
            },
            next_step: changed.then(|| next_step(p.harness).to_string()),
        });
    }
    rows.sort_by_key(|r| Harness::ALL.iter().position(|h| *h == r.harness));
    Ok(rows)
}

/// The Codex remote-control step (harness adapters design, step 1): Axle wakes an idle
/// Codex session through the managed app-server daemon, which needs remote control on.
/// Turning it on changes Codex's own behaviour, so it happens only with
/// `--codex-remote-control` or a yes on a terminal, never silently and never on `--yes`
/// alone. What it changed goes in the manifest, so uninstall turns it off again.
fn codex_remote_control(
    env: &mut InstallEnv<'_>,
    dir: &AxlDir,
    args: &InstallArgs,
    manifest: &mut Manifest,
) -> Result<(), ClientError> {
    // Only a `codex` on the PATH install was given: never a guess.
    let Some(bin) = crate::bridge::adapters::codex::find_codex_in(
        env.path_env.as_deref().and_then(|p| p.to_str()),
    ) else {
        return Ok(());
    };
    let codex_home = crate::bridge::adapters::codex::codex_home(
        &env.home,
        std::env::var("CODEX_HOME").ok().as_deref(),
    );
    let f = super::flow::current();
    let prompt = env.prompt;
    // The consent step reads a typed answer; a styled yes/no comes back as one.
    let ask = |q: &str| {
        prompt
            .confirm(q, false)
            .map(|yes| if yes { "y" } else { "n" }.to_string())
    };
    let consent = codex::Consent {
        flag: args.codex_remote_control,
        interactive: env.interactive,
        ask: &ask,
    };
    match codex::remote_control_step(&bin, &codex_home, &consent, args.dry_run) {
        codex::RemoteControl::Enabled(entry) => {
            manifest.record(entry);
            manifest.save(dir)?;
            f.say(
                env.out,
                Level::Success,
                "Codex: turned on remote control for the app-server daemon (axl uninstall turns it off)",
            );
        }
        codex::RemoteControl::AlreadyOn => {}
        codex::RemoteControl::WouldEnable => {
            f.say(
                env.out,
                Level::Info,
                "would run: codex app-server daemon enable-remote-control",
            );
        }
        codex::RemoteControl::Off(note) => {
            f.say_as(
                env.out,
                Level::Info,
                &format!("note: {note}"),
                &format!("Codex: {note}"),
            );
        }
    }
    Ok(())
}

/// A dry run's changes in the styled flow: the files it would write, not the whole diff
/// (piping `axl install --dry-run` prints the diff).
fn dry_run_files(f: Flow, merged: &Plan, home: &Path) {
    let shown = |p: &Path| match p.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    };
    let files: Vec<String> = merged
        .edits
        .iter()
        .filter(|e| e.before != e.after)
        .map(|e| shown(&e.path))
        .chain(
            merged
                .links
                .iter()
                .filter(|l| l.target != l.before)
                .map(|l| format!("{} (link)", shown(&l.path))),
        )
        .collect();
    if files.is_empty() {
        f.extra(Level::Info, "Dry run: no harness config would change");
    } else {
        f.extra(
            Level::Info,
            format!(
                "Dry run: would write {} files\n{}\nThe full diff: axl install --dry-run | less",
                files.len(),
                files.join("\n")
            ),
        );
    }
    for n in &merged.notes {
        f.extra(Level::Info, redact(&format!("Note: {n}")));
    }
}

/// Applies each harness's plan one edit at a time, then records the manifest entries for
/// every file that is now in its planned state. When an edit fails, the entries for what
/// already landed are still saved, so uninstall can find them, and the error names the
/// harness.
fn apply_and_record(
    planned: &[Planned],
    dir: &AxlDir,
    axl: &Path,
    manifest: &mut Manifest,
    now: OffsetDateTime,
    keep_axl: bool,
) -> Result<(), ClientError> {
    let mut done: HashSet<PathBuf> = HashSet::new();
    let mut failure: Option<(Harness, io::Error)> = None;
    'harnesses: for p in planned {
        for e in &p.plan.edits {
            let one = Plan {
                edits: vec![e.clone()],
                ..Plan::default()
            };
            if let Err(err) = apply(&one, now) {
                failure = Some((p.harness, err));
                break 'harnesses;
            }
            done.insert(e.path.clone());
        }
        for l in &p.plan.links {
            let one = Plan {
                links: vec![l.clone()],
                ..Plan::default()
            };
            if let Err(err) = apply(&one, now) {
                failure = Some((p.harness, err));
                break 'harnesses;
            }
            done.insert(l.path.clone());
        }
    }
    let before = manifest.entries.len();
    for p in planned {
        for e in p.entries.iter().filter(|e| done.contains(&e.file)) {
            manifest.record(e.clone());
        }
    }
    // Also when only the stamp is stale, so `installed_by` and `axl` name the axl that last
    // ran. After a failure `axl` stays, so the re-run still sees another axl and repoints
    // the harnesses this one did not reach; so too after a repoint that could not plan one
    // (`keep_axl`).
    if manifest.entries.len() != before
        || (!manifest.entries.is_empty() && manifest.stale_stamp(axl))
    {
        if failure.is_none() && !keep_axl {
            manifest.axl = Some(axl.to_path_buf());
        }
        manifest.save(dir)?;
        manifest.installed_by = Some(crate::version::VERSION.to_string());
    }
    match failure {
        None => Ok(()),
        Some((h, err)) => Err(usage(redact(&format!(
            "configuring {} failed: {err}. What was already changed is recorded in {}; \
             fix the problem and re-run",
            display_name(h),
            dir.manifest_path().display()
        )))),
    }
}

/// Key names whose values are never printed.
const SENSITIVE_KEYS: [&str; 4] = ["TOKEN", "SECRET", "AUTHORIZATION", "PASSWORD"];

/// Hides secrets in text that may quote the user's files: Axle tokens and device codes
/// (`axl_…`, `axld_…`) anywhere, and the value after any key whose name contains TOKEN,
/// SECRET, AUTHORIZATION or PASSWORD (`KEY = "v"`, `"KEY": "v"`, inline tables alike).
pub fn redact(text: &str) -> String {
    let text = redact_prefixed(text);
    text.split_inclusive('\n').map(redact_keys).collect()
}

fn redact_prefixed(text: &str) -> String {
    const MIN_SECRET_CHARS: usize = 8;
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        let prefix = ["axld_", "axl_"]
            .into_iter()
            .find(|p| b[i..].starts_with(p.as_bytes()));
        if let Some(p) = prefix {
            let start = i + p.len();
            let end = start
                + b[start..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric() || **c == b'-')
                    .count();
            if end - start >= MIN_SECRET_CHARS {
                out.push_str(&text[copied..i]);
                out.push_str("<redacted>");
                copied = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    out
}

fn redact_keys(line: &str) -> String {
    let b = line.as_bytes();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'-';
    let is_blank = |c: u8| c == b' ' || c == b'\t';
    let mut out = String::with_capacity(line.len());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        if !is_ident(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && is_ident(b[i]) {
            i += 1;
        }
        let word = line[start..i].to_ascii_uppercase();
        if !SENSITIVE_KEYS.iter().any(|k| word.contains(k)) {
            continue;
        }
        let mut j = i;
        if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
            j += 1;
        }
        while j < b.len() && is_blank(b[j]) {
            j += 1;
        }
        if j >= b.len() || (b[j] != b'=' && b[j] != b':') {
            continue;
        }
        j += 1;
        while j < b.len() && is_blank(b[j]) {
            j += 1;
        }
        let value_start = j;
        let value_end = match b.get(j) {
            Some(&q) if q == b'"' || q == b'\'' => {
                let mut k = j + 1;
                while k < b.len() && b[k] != q {
                    k += if b[k] == b'\\' { 2 } else { 1 };
                }
                (k + 1).min(b.len())
            }
            // An object or array: the keys inside get their own turn.
            Some(b'{') | Some(b'[') | None => continue,
            Some(_) => {
                let word_end = |mut k: usize| {
                    // A `${VAR}` reference is one word, braces included.
                    if line[k..].starts_with("${")
                        && let Some(close) = line[k..].find('}')
                    {
                        return k + close + 1;
                    }
                    while k < b.len()
                        && !matches!(b[k], b',' | b'}' | b']' | b'\n' | b'\r')
                        && !is_blank(b[k])
                    {
                        k += 1;
                    }
                    k
                };
                let mut k = word_end(j);
                // An auth scheme (`Bearer x`): the credential is the next word.
                if is_auth_scheme(&line[j..k]) {
                    let mut n = k;
                    while n < b.len() && is_blank(b[n]) {
                        n += 1;
                    }
                    if n < b.len() && n > k {
                        k = word_end(n);
                    }
                }
                k
            }
        };
        // A value that only names a variable (`${AXL_TOKEN}`, `Bearer ${AXL_TOKEN}`) holds
        // no secret, and the reader needs to see it.
        if value_end > value_start && !is_var_reference(&line[value_start..value_end]) {
            out.push_str(&line[copied..value_start]);
            out.push_str("\"<redacted>\"");
            copied = value_end.min(b.len());
            i = copied;
        }
    }
    out.push_str(&line[copied..]);
    out
}

fn is_auth_scheme(word: &str) -> bool {
    ["bearer", "basic", "token"]
        .iter()
        .any(|s| word.eq_ignore_ascii_case(s))
}

/// `${NAME}`, optionally after an auth scheme and optionally quoted: nothing secret in it.
fn is_var_reference(value: &str) -> bool {
    let v = value.trim();
    let v = v
        .strip_prefix(['"', '\''])
        .and_then(|v| v.strip_suffix(['"', '\'']))
        .unwrap_or(v);
    let v = match v.split_once(char::is_whitespace) {
        Some((scheme, rest)) if is_auth_scheme(scheme) => rest.trim_start(),
        _ => v,
    };
    v.strip_prefix("${")
        .and_then(|v| v.strip_suffix('}'))
        .is_some_and(|name| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// The summary as the end of the styled flow: a line per harness found, the rest on one
/// line, the server warning, and an outro with what to do next.
fn flow_summary(f: Flow, rows: &[HarnessRow], dry_run: bool, warning: Option<&str>) {
    let mut missing = Vec::new();
    let mut next = Vec::new();
    for r in rows {
        let name = display_name(r.harness);
        match (&r.outcome, dry_run) {
            (Outcome::NotFound, _) => missing.push(name),
            (Outcome::Configured, true) => f.extra(Level::Info, format!("{name}: would configure")),
            (Outcome::Configured, false) => {
                let step = r.next_step.as_deref().unwrap_or("-");
                f.extra(Level::Success, format!("{name}: configured. Next: {step}"));
                if let Some(s) = &r.next_step {
                    next.push(s.clone());
                }
            }
            (Outcome::AlreadyConfigured, _) => {
                f.extra(Level::Success, format!("{name}: already configured"))
            }
            (Outcome::NeedsManual(_), _) => f.extra(
                Level::Warning,
                format!("{name}: needs manual step (shown above), then re-run"),
            ),
        }
    }
    if !missing.is_empty() {
        f.extra(Level::Info, format!("Not found: {}", missing.join(", ")));
    }
    if let Some(w) = warning {
        f.extra(Level::Warning, redact(&format!("Warning: {w}")));
    }
    let ok = rows
        .iter()
        .any(|r| matches!(r.outcome, Outcome::Configured | Outcome::AlreadyConfigured));
    if dry_run {
        f.outro("Dry run: nothing was written");
    } else if !ok {
        f.outro_cancel("No harness configured; install one, then re-run `axl install`");
    } else if next.is_empty() {
        f.outro("Done: everything was already configured");
    } else {
        let mut seen = HashSet::new();
        next.retain(|s| seen.insert(s.clone()));
        f.outro(format!("Done. Next: {}", next.join("; ")));
    }
}

fn print_summary(out: &mut dyn Write, rows: &[HarnessRow], dry_run: bool, warning: Option<&str>) {
    let result = |o: &Outcome| -> &'static str {
        match (o, dry_run) {
            (Outcome::Configured, false) => "configured",
            (Outcome::Configured, true) => "would configure",
            (Outcome::AlreadyConfigured, _) => "already configured",
            (Outcome::NeedsManual(_), _) => "needs manual step",
            (Outcome::NotFound, _) => "not found",
        }
    };
    let table: Vec<[String; 3]> = rows
        .iter()
        .map(|r| {
            [
                display_name(r.harness).to_string(),
                result(&r.outcome).to_string(),
                r.next_step.clone().unwrap_or_else(|| "-".into()),
            ]
        })
        .collect();
    let header = ["Harness", "Result", "Next step"].map(String::from);
    let width = |i: usize| {
        table
            .iter()
            .chain(std::iter::once(&header))
            .map(|r| r[i].len())
            .max()
            .unwrap_or(0)
    };
    let (w0, w1) = (width(0), width(1));
    let _ = writeln!(out);
    if dry_run {
        let _ = writeln!(out, "Dry run: nothing was written.");
    }
    for r in std::iter::once(&header).chain(table.iter()) {
        let _ = writeln!(out, "{:<w0$} | {:<w1$} | {}", r[0], r[1], r[2]);
    }
    if let Some(w) = warning {
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", redact(&format!("WARNING: {w}")));
    }
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redact_hides_tokens_and_sensitive_values() {
        let hex = "0123456789abcdef0123456789abcdef";
        let cases = [
            (
                format!("+    \"AXL_TOKEN\": \"axl_{hex}\",\n"),
                "+    \"AXL_TOKEN\": \"<redacted>\",\n",
            ),
            (
                format!("-env = {{ AXL_SERVER_URL = \"http://h\", AXL_TOKEN = \"axl_{hex}\" }}\n"),
                "-env = { AXL_SERVER_URL = \"http://h\", AXL_TOKEN = \"<redacted>\" }\n",
            ),
            (
                "api_secret = hunter2\n".to_string(),
                "api_secret = \"<redacted>\"\n",
            ),
            (
                format!("Authorization: Bearer axl_{hex}"),
                "Authorization: \"<redacted>\"",
            ),
            (
                "Authorization=Bearer s3cret-not-axl\n".to_string(),
                "Authorization=\"<redacted>\"\n",
            ),
            // A variable reference is not a secret, and the reader must see it.
            (
                "      \"Authorization\": \"Bearer ${AXL_TOKEN}\",\n".to_string(),
                "      \"Authorization\": \"Bearer ${AXL_TOKEN}\",\n",
            ),
            (
                "  Authorization=Bearer ${AXL_TOKEN}\n".to_string(),
                "  Authorization=Bearer ${AXL_TOKEN}\n",
            ),
            (
                "AXL_TOKEN=${AXL_TOKEN}\n".to_string(),
                "AXL_TOKEN=${AXL_TOKEN}\n",
            ),
            (
                "AXL_TOKEN=\"${AXL_TOKEN:-axlsecret}\"\n".to_string(),
                "AXL_TOKEN=\"<redacted>\"\n",
            ),
            (format!("see axld_{hex} here"), "see <redacted> here"),
            ("\"tokens\": {\n".to_string(), "\"tokens\": {\n"),
            (
                "command = \"/bin/axl\"\n".to_string(),
                "command = \"/bin/axl\"\n",
            ),
            ("is axl_hook short\n".to_string(), "is axl_hook short\n"),
            (
                "héllo TOKEN='é\\'x' ok\n".to_string(),
                "héllo TOKEN=\"<redacted>\" ok\n",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(redact(&input), want, "{input}");
        }
    }
}
