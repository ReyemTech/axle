//! `axl status`: one read-only screen answering "is this machine connected, and to what?".
//! Every problem line is paired with the one command that fixes it. Nothing is written,
//! and the token is used only as a bearer credential, never printed.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::install::{InstallEnv, display_name, redact};
use super::ui::{self, Kind};
use crate::bridge::session_file::SessionInfo;
use crate::bridge::{default_hostname, is_generic_host};
use crate::client::{
    Api, AxlDir, ClientConfig, ClientError, load_config, read_token, resolve_host,
    resolve_server_url_with_warning, usage_off,
};
use crate::daemon::ServiceState;
use crate::domain::WakeChannel;
use crate::install::{
    EditError, Harness, Manifest, Plan, antigravity, axl_path, claude_code, codex, copilot,
    cursor as cursor_installer, deepseek, devin, gemini, goose, grok, hermes, kiro, openclaw,
    opencode, openhands, qwen,
};
use crate::usage::cursor;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusLine {
    /// The row's key (`reachable`, `token`, `Claude Code`, …); the screen shows a display
    /// form of it under its section.
    pub label: String,
    pub value: String,
    /// The command that fixes the problem this line reports.
    pub fix: Option<String>,
    /// What the row means: picks the glyph (`✓`, `!`, `✗`, `·`) shown before the value.
    pub kind: Kind,
}

impl StatusLine {
    fn kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }

    fn kind_if(self, cond: bool, kind: Kind) -> Self {
        if cond { self.kind(kind) } else { self }
    }
}

#[derive(Clone, Debug)]
pub struct StatusReport {
    pub lines: Vec<StatusLine>,
    /// False when any line carries a fix.
    pub ok: bool,
}

/// The screen's sections, in the order they print.
const SECTIONS: [&str; 5] = [
    "Connection",
    "This machine",
    "Harnesses",
    "Wake and handoff",
    "Usage",
];

/// The section a row belongs to and the label it shows there.
fn place(label: &str) -> (usize, String) {
    let (section, shown) = match label {
        "config" => (0, "Config"),
        "server" => (0, "Server"),
        "reachable" => (0, "Reachable"),
        "role" => (0, "Role"),
        "worker" => (0, "Worker"),
        "token" => (0, "Token"),
        "version" => (0, "Version"),
        "service" => (0, "Service"),
        "host" => (1, "Host"),
        "session" => (1, "Session"),
        "manifest" => (2, "Manifest"),
        "Codex multi_agent_v2" | "Codex wake" | "OpenCode wake" | "Handoff driver" => (3, label),
        "usage" => (4, "Reporting"),
        "usage billing" => (4, "Billing"),
        "usage report" => (4, "Last report"),
        // Every other row is a harness, named by its display name.
        _ => (2, label),
    };
    (section, shown.to_string())
}

impl StatusReport {
    pub fn exit_code(&self) -> ExitCode {
        if self.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }

    /// The screen as plain text: a title, the rows grouped into sections (a blank line
    /// between them) with aligned `label  ✓ value` columns, values wrapped at
    /// [`ui::PLAIN_WIDTH`] columns under the value column, `fix: <command>` under each
    /// problem, and a summary.
    pub fn render(&self) -> String {
        self.render_styled(false, ui::PLAIN_WIDTH)
    }

    /// [`render`](Self::render), with ANSI styles when `color` (see [`super::ui`]) and
    /// values wrapped to `columns`.
    pub fn render_styled(&self, color: bool, columns: usize) -> String {
        const TITLE: &str = "Axle status";
        let mut out = String::new();
        out.push_str(&ui::heading(TITLE, color));
        out.push('\n');
        let rule = "─".repeat(TITLE.chars().count());
        out.push_str(&ui::paint(&rule, ui::DIM, color));
        out.push('\n');
        let mut first = true;
        for (i, name) in SECTIONS.iter().enumerate() {
            let mut rows: Vec<(String, &StatusLine)> = Vec::new();
            let mut absent: Vec<&str> = Vec::new();
            for l in &self.lines {
                let (section, shown) = place(&l.label);
                if section != i {
                    continue;
                }
                // Harnesses that are not on this machine fold into one row.
                if i == 2 && l.kind == Kind::Info && l.value == "not found" && l.fix.is_none() {
                    absent.push(&l.label);
                    continue;
                }
                rows.push((shown, l));
            }
            if rows.is_empty() && absent.is_empty() {
                continue;
            }
            let absent_row = (!absent.is_empty()).then(|| StatusLine {
                label: "Not found".into(),
                value: absent.join(", "),
                fix: None,
                kind: Kind::Info,
            });
            let width = rows
                .iter()
                .map(|(s, _)| s.chars().count())
                .chain(absent_row.as_ref().map(|r| r.label.chars().count()))
                .max()
                .unwrap_or(0);
            if !first {
                out.push('\n');
            }
            first = false;
            out.push_str(&ui::heading(name, color));
            out.push('\n');
            let all = rows
                .iter()
                .map(|(s, l)| (s.as_str(), *l))
                .chain(absent_row.as_ref().map(|r| (r.label.as_str(), r)));
            for (shown, l) in all {
                let pad = " ".repeat(width - shown.chars().count());
                // The value text starts after `  label  ✓ `; continuation lines line up there.
                let column = 2 + width + 2 + 2;
                let wrapped = ui::wrap(&redact(&l.value), columns.saturating_sub(column).max(20));
                let value = ui::state(&wrapped[0], l.kind, color);
                out.push_str(&format!("  {shown}{pad}  {value}\n"));
                for more in &wrapped[1..] {
                    out.push_str(&format!("{}{more}\n", " ".repeat(column)));
                }
                if let Some(fix) = &l.fix {
                    let indent = " ".repeat(2 + width + 2);
                    out.push_str(&format!("{indent}{}\n", ui::hint(&redact(fix), color)));
                }
            }
        }
        out.push('\n');
        out.push_str(&self.summary(color));
        out.push('\n');
        out
    }

    /// `Summary: ✗ 2 problems. Run the fixes above.`, or `✓ no problems`, with the count
    /// of warnings when there are any.
    fn summary(&self, color: bool) -> String {
        let problems = self.lines.iter().filter(|l| l.fix.is_some()).count();
        let warnings = self.lines.iter().filter(|l| l.kind == Kind::Warn).count();
        let plural =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let notes = if warnings > 0 {
            format!(", {} (marked !)", plural(warnings, "warning", "warnings"))
        } else {
            String::new()
        };
        let head = ui::heading("Summary:", color);
        if problems == 0 {
            let word = format!("no problems{notes}.");
            format!("{head} {}", ui::state(&word, Kind::Ok, color))
        } else {
            let word = format!(
                "{}{notes}. Run the {} above.",
                plural(problems, "problem", "problems"),
                if problems == 1 { "fix" } else { "fixes" }
            );
            format!("{head} {}", ui::state(&word, Kind::Err, color))
        }
    }
}

/// This machine's name and where it comes from, with a rename suggestion (not a failure)
/// when the name is one many machines share.
fn host_line(dir: &AxlDir) -> StatusLine {
    let env_host = std::env::var("AXL_HOST").ok();
    let (host, source) = resolve_host(env_host.as_deref(), Some(dir));
    let mut value = format!("{host} ({})", source.describe());
    let generic = is_generic_host(&host);
    if generic {
        let better = default_hostname();
        let example = if is_generic_host(&better) {
            "office-mac".to_string()
        } else {
            better
        };
        value.push_str(&format!(
            "; a generic name another machine may share (two machines with one name are one \
             agent): rename with `axl host rename {example}`"
        ));
    }
    line("host", value, None).kind(if generic { Kind::Warn } else { Kind::Info })
}

/// A row; one with a fix is a problem (`✗`), any other is information (`·`) until
/// [`StatusLine::kind`] says otherwise.
fn line(label: &str, value: impl Into<String>, fix: Option<String>) -> StatusLine {
    let kind = if fix.is_some() { Kind::Err } else { Kind::Info };
    StatusLine {
        label: label.to_string(),
        value: value.into(),
        fix,
        kind,
    }
}

/// Checks everything and prints the screen to `env.out`, styled when `color` (the caller
/// decides from the real stdout: [`ui::stdout_color`]), wrapped to `columns`
/// ([`ui::stdout_width`]).
pub async fn run(env: &mut InstallEnv<'_>, color: bool, columns: usize) -> StatusReport {
    let env_url = std::env::var("AXL_SERVER_URL").ok();
    let env_token = std::env::var("AXL_TOKEN").ok();
    let env_usage = std::env::var("AXL_USAGE").ok();
    let report = status_with(
        env,
        env_url.as_deref(),
        env_token.as_deref(),
        env_usage.as_deref(),
    )
    .await;
    let _ = write!(env.out, "{}", report.render_styled(color, columns));
    report
}

/// As [`status_with`], reading the server URL and token from `~/.axl` only.
pub async fn status(env: &InstallEnv<'_>) -> StatusReport {
    status_with(env, None, None, None).await
}

/// `env_url` / `env_token` / `env_usage` are the values of `AXL_SERVER_URL` / `AXL_TOKEN` /
/// `AXL_USAGE`, which win over the files.
pub async fn status_with(
    env: &InstallEnv<'_>,
    env_url: Option<&str>,
    env_token: Option<&str>,
    env_usage: Option<&str>,
) -> StatusReport {
    let dir = AxlDir::new(&env.home);
    let (mut lines, url, token) = connection_lines(env, env_url, env_token).await;
    // Section order, not push order, decides where a row prints.
    lines.push(host_line(&dir));
    let reachable = lines
        .iter()
        .any(|l| l.label == "reachable" && l.fix.is_none() && l.value.starts_with("yes"));
    if let (Ok(token), true) = (&token, reachable) {
        session_lines(&mut lines, &env.home, &url, token).await;
    }
    harness_lines(&mut lines, env, &dir);
    if let Some(l) = codex_multi_agent_line(env, &dir) {
        lines.push(l);
    }
    if let Some(l) = codex_wake_line(env) {
        lines.push(l);
    }
    if let Some(l) = opencode_wake_line(env).await {
        lines.push(l);
    }
    lines.push(handoff_driver_line(
        &env.home,
        env.path_env.as_deref(),
        &|k| std::env::var(k).ok(),
    ));
    let cfg = load_config(&dir).map_err(|e| {
        (
            e.to_string(),
            format!("fix or remove {}", dir.config_path().display()),
        )
    });
    usage_lines(&mut lines, &env.home, cfg.as_ref(), env_usage);

    let ok = lines.iter().all(|l| l.fix.is_none());
    StatusReport { lines, ok }
}

/// The Connection rows (`config`, `server`, `reachable`, `role`, `worker`, `token`,
/// `version`, `service`), with the server URL and token they used. `axl doctor` shares them.
pub(crate) async fn connection_lines(
    env: &InstallEnv<'_>,
    env_url: Option<&str>,
    env_token: Option<&str>,
) -> (Vec<StatusLine>, String, Result<String, String>) {
    let dir = AxlDir::new(&env.home);
    let mut lines = Vec::new();
    let (url, warning) = resolve_server_url_with_warning(env_url, &dir);
    if let Some(w) = warning {
        lines.push(line(
            "config",
            w.trim_start_matches("axl: ").to_string(),
            Some(format!("fix or remove {}", dir.config_path().display())),
        ));
    }
    lines.push(line("server", url.clone(), None));
    let service = service_line(env, is_local(&url));
    let stopped = service.as_ref().is_some_and(|l| l.fix.is_some());
    let token = read_token(env_token, &dir);
    let scope = crate::client::target_or_default(&dir, None).0.scope;
    server_lines(
        &mut lines,
        &url,
        scope.as_deref(),
        token.clone(),
        service,
        stopped,
    )
    .await;
    (lines, url, token)
}

fn is_local(url: &str) -> bool {
    crate::client::url::parse_server(url).is_some_and(|u| crate::client::url::is_loopback(&u))
}

/// The HTTP status in a `readyz` error, when the server answered at all.
fn http_status(e: &ClientError) -> Option<u16> {
    let ClientError::Http(m) = e else { return None };
    let rest = m.split("(HTTP ").nth(1)?;
    rest.trim_end_matches(')').parse().ok()
}

async fn server_lines(
    lines: &mut Vec<StatusLine>,
    url: &str,
    scope: Option<&str>,
    token: Result<String, String>,
    service: Option<StatusLine>,
    service_stopped: bool,
) {
    let api = Api::new(url).scoped(scope).quiet();
    let login = format!("axl login {url}");
    let local = is_local(url);
    let reachable = api.readiness().await;
    let mut service = service;
    match &reachable {
        Ok(ready) => {
            lines.push(line("reachable", "yes (/readyz)", None).kind(Kind::Ok));
            lines.extend(role_line(ready));
            lines.extend(worker_line(ready));
        }
        Err(e) => {
            // A stopped local service is the root cause: list it first, with the fix.
            if local && service_stopped {
                lines.extend(service.take());
            }
            let (value, fix) = match http_status(e) {
                Some(code) => (
                    format!("server at {url} returned {code}"),
                    if local {
                        "axl service restart".to_string()
                    } else {
                        "check the server's logs, then re-run axl status".to_string()
                    },
                ),
                None => (
                    format!("cannot reach {url}"),
                    if local {
                        "axl service start".to_string()
                    } else {
                        "check the VPN and the URL, then re-run axl status".to_string()
                    },
                ),
            };
            // Already pointed at the service above; don't repeat the same fix.
            let fix = (!(local && service_stopped)).then_some(fix);
            lines.push(line("reachable", value, fix).kind(Kind::Err));
        }
    }
    let token = match token {
        Ok(t) => t,
        Err(_) => {
            lines.push(line("token", "none for this server", Some(login)));
            lines.extend(service);
            return;
        }
    };
    if reachable.is_err() {
        lines.push(line("token", "not checked (server unreachable)", None).kind(Kind::Warn));
        lines.extend(service);
        return;
    }
    match api.whoami(&token).await {
        Ok(me) => {
            lines.push(line("token", format!("valid ({})", me.label), None).kind(Kind::Ok));
            let min = me
                .min_client
                .as_deref()
                .unwrap_or(crate::version::MIN_CLIENT);
            let compat = crate::version::check(VERSION, &me.version, min);
            if me.version == VERSION {
                lines.push(
                    line("version", format!("{VERSION} (server and axl match)"), None)
                        .kind(Kind::Ok),
                );
            } else if compat == Some(crate::version::Compat::ClientOlder) {
                lines.push(line(
                    "version",
                    format!("server runs {}, this axl is {VERSION}", me.version),
                    Some("axl upgrade".to_string()),
                ));
            } else {
                let fix = if local {
                    "axl service restart".to_string()
                } else {
                    format!(
                        "install axl {} to match the server, or upgrade the server to {VERSION}",
                        me.version
                    )
                };
                lines.push(line(
                    "version",
                    format!("server runs {}, this axl is {VERSION}", me.version),
                    Some(fix),
                ));
            }
        }
        Err(ClientError::TooOld(why)) => {
            lines.push(line("token", "not checked (this axl is too old)", None).kind(Kind::Warn));
            lines.push(line("version", why, Some("axl upgrade".to_string())));
        }
        // Only a 401 means the token itself is bad.
        Err(ClientError::Server(m)) if m == "unauthorized" || m == "HTTP 401" => {
            lines.push(line(
                "token",
                "rejected by the server (unauthorized)",
                Some(login),
            ));
        }
        Err(ClientError::Server(why)) => {
            let fix = if local {
                "axl service restart".to_string()
            } else {
                "retry, or check the server's logs".to_string()
            };
            lines.push(line(
                "token",
                format!("server error checking the token ({why})"),
                Some(fix),
            ));
        }
        // The check never completed (timeout, dropped connection): not a success.
        Err(e) => {
            let fix = if local {
                "retry: axl status (or axl service restart)".to_string()
            } else {
                "retry: axl status, and check the network and the server".to_string()
            };
            lines.push(line("token", format!("could not check ({e})"), Some(fix)));
        }
    }
    lines.extend(service);
}

/// The `role` row: which parts the server process runs, as its `/readyz` says (an older
/// server does not say, and gets no row).
fn role_line(ready: &crate::client::api::Readiness) -> Option<StatusLine> {
    let role = ready.role.as_deref()?;
    let value = match (role, ready.leader) {
        ("web", _) => "web (API, MCP and UI; background work runs elsewhere)".to_string(),
        (role, Some(true)) => format!("{role} (holds the leader lease: background work runs here)"),
        // Not leading says nothing of who is: a takeover may be under way, or the election
        // failing.
        (role, Some(false)) => {
            format!("{role} (this process is not leading: background work does not run here now)")
        }
        (role, None) => role.to_string(),
    };
    Some(line("role", value, None).kind(Kind::Ok))
}

/// The `worker` row of a server that runs as a web and a worker process (`axl serve`, role
/// all): whether the worker answers, and whether it holds the leader lease.
fn worker_line(ready: &crate::client::api::Readiness) -> Option<StatusLine> {
    let worker = ready.worker.as_deref()?;
    let row = match (worker.status.as_deref(), worker.leader) {
        (Some("ok"), Some(true)) => {
            line("worker", "ready (holds the leader lease)", None).kind(Kind::Ok)
        }
        (Some("ok"), _) => line("worker", "ready (not leading)", None).kind(Kind::Ok),
        (Some("unavailable"), _) => {
            line("worker", "not ready (its database check fails)", None).kind(Kind::Warn)
        }
        _ => line(
            "worker",
            "not answering (the supervisor restarts it; see the server log)",
            None,
        )
        .kind(Kind::Warn),
    };
    Some(row)
}

/// One `session` line per live bridge on this machine (a session file whose harness process
/// still runs): `<harness> · <project> · wake: <channel> · turn: <state>`, as its server
/// knows them. Informational only; a session the server cannot describe says so. Only
/// sessions of the configured `server` are asked; another server's are listed unqueried.
async fn session_lines(lines: &mut Vec<StatusLine>, home: &Path, server: &str, token: &str) {
    let dir = home.join(".axl").join("sessions");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut live: Vec<(u32, SessionInfo)> = entries
        .filter_map(|e| {
            let path = e.ok()?.path();
            if path.extension()? != "json" {
                return None;
            }
            let pid: u32 = path.file_stem()?.to_str()?.parse().ok()?;
            let info = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            alive(pid).then_some((pid, info))
        })
        .collect();
    live.sort_by_key(|(pid, _)| *pid);
    for (pid, info) in live {
        let project = info.project_key.as_deref().unwrap_or("no project");
        // The token belongs to the configured server: never send it anywhere else.
        if !same_server(&info.server_url, server) {
            let value = format!(
                "{} · {project} · another server ({})",
                info.harness, info.server_url
            );
            lines.push(line("session", value, None));
            continue;
        }
        let state = Api::new(&info.server_url)
            .scoped(info.scope.as_deref())
            .quiet()
            .session_state(token, info.session_id)
            .await;
        let value = match state {
            Ok(s) => format!(
                "{} · {project} · wake: {}{} · turn: {}",
                info.harness,
                s.wake_channel,
                rewake_note(home, pid, &info, s.wake_channel),
                s.turn_state
            ),
            Err(e) => {
                let value = format!("{} · {project} · could not check ({e})", info.harness);
                lines.push(line("session", value, None).kind(Kind::Warn));
                continue;
            }
        };
        lines.push(line("session", value, None));
    }
}

/// What the Claude Agent SDK rewake hook recorded for this session, after its wake channel:
/// ` (asyncRewake in Conductor)` while it is the channel, ` (asyncRewake off in T3 Code: <why>)`
/// when the session has no channel because the rewake failed closed, and nothing otherwise
/// (a terminal session, or the socket is the channel).
fn rewake_note(home: &Path, pid: u32, info: &SessionInfo, channel: WakeChannel) -> String {
    let Some(r) =
        crate::bridge::session_file::read_json::<crate::bridge::session_file::RewakeFile>(
            &crate::bridge::session_file::rewake_path(home, pid),
        )
        .filter(|r| r.session_id == info.session_id)
    else {
        return String::new();
    };
    match channel {
        WakeChannel::ClaudeMonitor => format!(" (asyncRewake in {})", r.host),
        WakeChannel::None if !r.armed => format!(
            " (asyncRewake off in {}: {})",
            r.host,
            r.reason.as_deref().unwrap_or("unknown")
        ),
        WakeChannel::None
            if !r.live_for(info.session_id, crate::bridge::session_file::now_unix()) =>
        {
            format!(
                " (asyncRewake off in {}: the waiter expired; the next stop arms a new one)",
                r.host
            )
        }
        _ => String::new(),
    }
}

/// Whether two server URLs name the same server: compared without surrounding whitespace
/// or trailing slashes, ignoring ASCII case.
fn same_server(a: &str, b: &str) -> bool {
    let norm = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
    norm(a) == norm(b)
}

/// Whether process `pid` exists (a process of another user counts).
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists; nothing is sent.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The local `axl service` (a server on 127.0.0.1), when one is installed. With a remote
/// configured server (`local` false) it is not used, so a stopped one is no problem to fix.
fn service_line(env: &InstallEnv<'_>, local: bool) -> Option<StatusLine> {
    // No service manager means no local service to report on.
    let service = (env.service)().ok()?;
    match service.status() {
        Ok(ServiceState::Running) if !local => Some(line(
            "service",
            "running, but not used (the server is remote)",
            None,
        )),
        Ok(ServiceState::Stopped) if !local => {
            Some(line("service", "not used (the server is remote)", None))
        }
        Ok(ServiceState::Running) => Some(line("service", "running", None).kind(Kind::Ok)),
        Ok(ServiceState::Stopped) => Some(line(
            "service",
            "installed but not running",
            Some("axl service start".into()),
        )),
        Ok(ServiceState::NotInstalled) => None,
        Err(e) => Some(line("service", format!("could not check ({e})"), None).kind(Kind::Warn)),
    }
}

/// Codex's `features.multi_agent_v2`, which lets a session hand claimed work to a subagent:
/// `on (set by axl)`, `on (yours)`, `off (yours)` or `not set`. Shown when Codex is found or
/// was installed. Information only.
fn codex_multi_agent_line(env: &InstallEnv<'_>, dir: &AxlDir) -> Option<StatusLine> {
    let manifest = Manifest::load(dir).unwrap_or_default();
    let recorded = manifest.entries.iter().any(|e| e.harness == Harness::Codex);
    if !recorded && !Harness::Codex.detect(&env.home, env.path_env.as_deref()) {
        return None;
    }
    Some(line(
        "Codex multi_agent_v2",
        codex::multi_agent_status(&env.home, &manifest),
        None,
    ))
}

/// How Axle can wake an idle Codex session on this machine, when a `codex` is on the
/// PATH: `codex-app-server` with the version, or `none` with the reason (harness adapters
/// design, "Version gating"). Information only: without a wake channel, the hooks still
/// deliver mail at the next turn.
pub fn codex_wake_line(env: &InstallEnv<'_>) -> Option<StatusLine> {
    use crate::bridge::adapters::codex;
    let bin = codex::find_codex_in(env.path_env.as_deref().and_then(|p| p.to_str()))?;
    let codex_home = codex::codex_home(&env.home, std::env::var("CODEX_HOME").ok().as_deref());
    let value = match codex::machine_gate(&bin, &codex_home) {
        crate::bridge::wake::Gate::Supported { version } => format!(
            "codex-app-server (Codex {version}, minimum {}; daemon running, remote control on)",
            codex::MINIMUM
        ),
        gate => format!(
            "none: {}; mail waits for the next turn (or start Codex with `axl codex`)",
            gate.reason().unwrap_or_default()
        ),
    };
    Some(line("Codex wake", value, None))
}

/// The session-handoff driver of the pane `axl status` runs in (session handoff design,
/// "CLI"): herdr (verified), tmux (only with `handoff.driver = tmux`, unverified) or none,
/// in which case you type `/clear`. Warns when herdr runs here without its Claude hook:
/// herdr then never learns a cleared session's new id, the pane check fails and every
/// reset falls back to you. Information only: it never fails status.
pub fn handoff_driver_line(
    home: &Path,
    path_env: Option<&std::ffi::OsStr>,
    env: &dyn Fn(&str) -> Option<String>,
) -> StatusLine {
    use crate::bridge::drivers::{Locator, resolve_bin_in};
    use crate::domain::PaneDriver;
    const LABEL: &str = "Handoff driver";
    let Some(l) = Locator::from_env(env) else {
        return line(LABEL, "none (you type /clear)", None);
    };
    let path = path_env.and_then(|p| p.to_str());
    let mut kind = Kind::Info;
    let value = match l.driver {
        PaneDriver::Herdr => {
            let bin = l.bin.clone().unwrap_or_else(|| PathBuf::from("herdr"));
            if resolve_bin_in(&bin, path).is_none() {
                format!(
                    "herdr pane {}, but herdr cannot run here (you type /clear)",
                    l.pane_id
                )
            } else if herdr_claude_hook(home) {
                format!("herdr pane {}, usable", l.pane_id)
            } else {
                kind = Kind::Warn;
                format!(
                    "herdr pane {}, usable; herdr is running here but its Claude hook \
                     (herdr-agent-state.sh) is not installed: Axle cannot verify the pane and \
                     will ask you to type /clear.",
                    l.pane_id
                )
            }
        }
        PaneDriver::Tmux => format!(
            "tmux pane {}, only with handoff.driver = tmux (unverified); otherwise you type \
             /clear",
            l.pane_id
        ),
    };
    line(LABEL, value, None).kind(kind)
}

/// Whether Claude Code's user settings run herdr's agent-state hook.
fn herdr_claude_hook(home: &Path) -> bool {
    std::fs::read_to_string(home.join(".claude").join("settings.json"))
        .is_ok_and(|s| s.contains("herdr-agent-state"))
}

/// How Axle can wake OpenCode chats on this machine, when OpenCode is installed:
/// `opencode-api` with the version, or `none` with the reason (the bridge applies the same
/// gate). Information only: pull only is a working setup, so it never fails status.
pub async fn opencode_wake_line(env: &InstallEnv<'_>) -> Option<StatusLine> {
    opencode_wake_value(&env.home, env.path_env.as_deref())
        .await
        .map(|value| line("OpenCode wake", value, None))
}

/// Shared install/status compatibility report for OpenCode. Pull-only is a working setup,
/// so version and discovery problems are informational rather than install failures.
pub(crate) async fn opencode_wake_value(home: &Path, path_env: Option<&OsStr>) -> Option<String> {
    use crate::bridge::opencode_api;
    if !Harness::Opencode.detect(home, path_env) {
        return None;
    }
    let bin = std::env::var_os(opencode_api::BIN_ENV)
        .filter(|b| !b.is_empty())
        .map(PathBuf::from)
        .or_else(|| opencode_api::find_on_path(path_env));
    Some(opencode_wake_value_for_bin(bin.as_deref()).await)
}

/// Compatibility line for the selected OpenCode executable, also used by install tests.
pub(crate) async fn opencode_wake_value_for_bin(bin: Option<&Path>) -> String {
    use crate::bridge::adapters::opencode;
    use crate::bridge::opencode_api;
    match bin {
        None => "none: no opencode binary on PATH; chats stay pull only".to_string(),
        Some(bin) => {
            opencode::gate_status(&opencode::gate_for(opencode_api::version_output(bin).await))
        }
    }
}

fn harness_lines(lines: &mut Vec<StatusLine>, env: &InstallEnv<'_>, dir: &AxlDir) {
    let manifest = match Manifest::load(dir) {
        Ok(m) => m,
        Err(e) => {
            lines.push(line(
                "manifest",
                e.to_string(),
                Some(format!(
                    "fix or move {} aside",
                    dir.manifest_path().display()
                )),
            ));
            return;
        }
    };
    let axl = axl_path(&env.current_exe, env.path_env.as_deref());
    for h in Harness::ALL {
        if h == Harness::Hermes {
            continue;
        }
        let label = display_name(h);
        let recorded = manifest.entries.iter().any(|e| e.harness == h);
        if !h.detect(&env.home, env.path_env.as_deref()) && !recorded {
            lines.push(line(label, "not found", None));
            continue;
        }
        let install_one = format!("axl install --harness {}", h.name());
        let plan = match plan_for(h, &env.home, &axl, &manifest, env.path_env.as_deref()) {
            Ok(p) => p,
            Err(EditError::NeedsManual { reason, .. }) => {
                lines.push(line(
                    label,
                    format!("not configured (needs a manual step: {reason})"),
                    Some(install_one),
                ));
                continue;
            }
            Err(EditError::Io(e)) => {
                lines.push(line(label, format!("could not check ({e})"), None).kind(Kind::Warn));
                continue;
            }
        };
        let edits_differ = plan.edits.iter().any(|e| e.before != e.after);
        let links_differ = plan.links.iter().any(|l| l.target != l.before);
        if h == Harness::Gemini && !gemini::model_steering_enabled(&env.home) {
            lines.push(line(
                label,
                "model steering is off (idle wakes cannot start a turn)",
                Some(install_one),
            ));
            continue;
        }
        if !edits_differ && !links_differ {
            let mut value = if h.pull_only() {
                "configured, pull only (read mail with fetch_inbox; never woken)"
            } else if h.never_woken() {
                "configured, mail through its hooks (never woken when idle)"
            } else {
                "configured"
            }
            .to_string();
            if h == Harness::Openhands
                && openhands::http_entry_present_in(&openhands::home_dir(&env.home))
            {
                value.push_str("; an HTTP `axle` entry is also in settings.json");
            }
            lines.push(line(label, value, None).kind(Kind::Ok));
            continue;
        }
        let missing = missing_axl_paths(&plan, &manifest, h);
        if let Some(path) = missing.first() {
            lines.push(line(
                label,
                format!("configured, but {} no longer exists", path.display()),
                Some("axl install".into()),
            ));
        } else if recorded && !edits_differ {
            lines.push(line(
                label,
                "configured, but the Claude Code plugin link is missing or points elsewhere",
                Some(install_one),
            ));
        } else if recorded {
            lines.push(line(
                label,
                "configured, but out of date (points at a different axl or lost an entry)",
                Some("axl install".into()),
            ));
        } else {
            lines.push(line(label, "not configured", Some(install_one)));
        }
    }
}

/// Whether usage reporting is on, the billing kind per harness (the config wins over what the
/// collector last recorded) and the last successful report. Information only, except when
/// config.toml does not parse: the collector then sends nothing, and the line says how to fix it.
fn usage_lines(
    lines: &mut Vec<StatusLine>,
    home: &Path,
    cfg: Result<&ClientConfig, &(String, String)>,
    env_usage: Option<&str>,
) {
    let default = ClientConfig::default();
    let (value, fix) = match (usage_off(env_usage, &default), cfg) {
        (Some(why), _) => (format!("off ({why})"), None),
        (None, Err((e, fix))) => (
            format!("off (config.toml unreadable: {e})"),
            Some(fix.clone()),
        ),
        (None, Ok(cfg)) => match usage_off(env_usage, cfg) {
            Some(why) => (format!("off ({why})"), None),
            None => ("on".to_string(), None),
        },
    };
    let on = value == "on";
    lines.push(line("usage", value, fix).kind_if(on, Kind::Ok));
    let cfg = cfg.unwrap_or(&default);

    let status = cursor::load_status(home);
    let mut billing: BTreeMap<String, String> = status
        .billing
        .iter()
        .map(|(h, b)| (h.clone(), b.to_string()))
        .collect();
    if let Some(u) = &cfg.usage {
        for (h, raw) in &u.billing {
            let shown = match u.billing_for(h) {
                Some(b) => format!("{b} (from config)"),
                None => format!("{raw:?} (not a billing kind; ignored)"),
            };
            billing.insert(h.clone(), shown);
        }
    }
    let value = if billing.is_empty() {
        "not reported yet".to_string()
    } else {
        billing
            .iter()
            .map(|(h, b)| format!("{h} {b}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    lines.push(line("usage billing", value, None));

    let value = match status.last_success_at {
        Some(t) => format!("last sent {t}"),
        None => "none sent yet".to_string(),
    };
    lines.push(line("usage report", value, None));
}

/// `path_env` decides Codex's delegation hooks, as install does (`codex::delegation_hooks`).
fn plan_for(
    h: Harness,
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
    path_env: Option<&std::ffi::OsStr>,
) -> Result<Plan, EditError> {
    match h {
        Harness::ClaudeCode => {
            claude_code::plan_install(home, axl, manifest, claude_code::MODE).map(|r| r.0)
        }
        Harness::Codex => codex::plan_install(
            home,
            axl,
            manifest,
            codex::delegation_hooks(path_env.and_then(|p| p.to_str())),
        )
        .map(|r| r.0),
        Harness::Copilot => copilot::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Opencode => opencode::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Qwen => qwen::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Goose => goose::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Deepseek => deepseek::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Gemini => gemini::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Cursor => cursor_installer::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Grok => grok::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Kiro => kiro::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Devin => devin::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Openclaw => openclaw::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Openhands => openhands::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Antigravity => antigravity::plan_install(home, axl, manifest).map(|r| r.0),
        Harness::Hermes => hermes::plan_install(home, axl, manifest).map(|r| r.0),
    }
}

/// Absolute `.../axl` paths in this harness's config files (and the files the manifest
/// recorded for it) that no longer exist.
fn missing_axl_paths(plan: &Plan, manifest: &Manifest, h: Harness) -> Vec<PathBuf> {
    let mut texts: Vec<String> = plan.edits.iter().filter_map(|e| e.before.clone()).collect();
    for e in manifest.entries.iter().filter(|e| e.harness == h) {
        if let Ok(t) = std::fs::read_to_string(&e.file) {
            texts.push(t);
        }
    }
    let mut missing: Vec<PathBuf> = Vec::new();
    for text in &texts {
        for tok in text.split(|c: char| {
            c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '[' | ']' | '{' | '}' | '=' | '\\')
        }) {
            let p = Path::new(tok);
            let is_axl = p.is_absolute() && p.file_name().is_some_and(|n| n == "axl");
            if is_axl && !p.exists() && !missing.iter().any(|m| m == p) {
                missing.push(p.to_path_buf());
            }
        }
    }
    missing
}

#[cfg(test)]
mod opencode_status_tests {
    use super::*;

    fn fake_opencode(body: &str) -> (PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("axl-opencode-version-{}", uuid::Uuid::now_v7()));
        let bin =
            crate::test_fake_bin::fake_bin(&root, "opencode", &format!("#!/bin/sh\n{body}\n"));
        (root, bin)
    }

    #[tokio::test]
    async fn opencode_status_shares_supported_unsupported_unreadable_and_missing_states() {
        let (root, bin) = fake_opencode("echo OpenCode 2.1.0");
        assert_eq!(
            opencode_wake_value_for_bin(Some(&bin)).await,
            "opencode-api (OpenCode 2.1.0, minimum 2.0.0)"
        );
        std::fs::remove_dir_all(root).unwrap();

        let (root, bin) = fake_opencode("echo OpenCode 1.16.0");
        assert!(
            opencode_wake_value_for_bin(Some(&bin))
                .await
                .contains("below the minimum 2.0.0; chats stay pull only")
        );
        std::fs::remove_dir_all(root).unwrap();

        let (root, bin) = fake_opencode("echo unavailable >&2; exit 1");
        assert!(
            opencode_wake_value_for_bin(Some(&bin))
                .await
                .contains("chats stay pull only")
        );
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(
            opencode_wake_value_for_bin(None).await,
            "none: no opencode binary on PATH; chats stay pull only"
        );
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;

    #[test]
    fn role_row_reads_the_readiness_and_is_absent_for_an_older_server() {
        use crate::client::api::Readiness;
        let ready = |role: Option<&str>, leader| Readiness {
            role: role.map(String::from),
            leader,
            ..Readiness::default()
        };
        assert!(role_line(&ready(None, None)).is_none());
        let shown = |r: Readiness| report(vec![role_line(&r).unwrap()]).render();
        assert!(shown(ready(Some("web"), None)).contains("Role"));
        assert!(shown(ready(Some("web"), None)).contains("web (API, MCP and UI"));
        assert!(shown(ready(Some("all"), Some(true))).contains("all (holds the leader lease"));
        let follower = shown(ready(Some("worker"), Some(false)));
        assert!(
            follower.contains("worker (this process is not leading"),
            "{follower}"
        );
        assert!(!follower.contains("another process"), "{follower}");
    }

    #[test]
    fn worker_row_shows_a_supervised_worker_and_is_absent_otherwise() {
        use crate::client::api::Readiness;
        let web = |worker: Option<Readiness>| Readiness {
            role: Some("web".into()),
            worker: worker.map(Box::new),
            ..Readiness::default()
        };
        assert!(worker_line(&web(None)).is_none());
        let shown = |r: Readiness| report(vec![worker_line(&r).unwrap()]).render();
        let leading = Readiness {
            status: Some("ok".into()),
            leader: Some(true),
            ..Readiness::default()
        };
        assert!(shown(web(Some(leading))).contains("ready (holds the leader lease)"));
        let gone = Readiness {
            status: Some("unreachable".into()),
            ..Readiness::default()
        };
        assert!(shown(web(Some(gone))).contains("not answering"));
    }

    fn report(lines: Vec<StatusLine>) -> StatusReport {
        let ok = lines.iter().all(|l| l.fix.is_none());
        StatusReport { lines, ok }
    }

    #[test]
    fn groups_rows_into_sections_with_states_fixes_and_a_summary() {
        let r = report(vec![
            line("server", "https://axle.example.com", None),
            line("reachable", "yes (/readyz)", None).kind(Kind::Ok),
            line("token", "valid (laptop)", None).kind(Kind::Ok),
            line("host", "laptop (AXL_HOST)", None),
            line("Claude Code", "configured", None).kind(Kind::Ok),
            line(
                "Codex",
                "not configured",
                Some("axl install --harness codex".into()),
            ),
            line("Cursor", "not found", None),
            line("Grok Build", "not found", None),
            line(
                "Handoff driver",
                "herdr pane w1:p2, usable; herdr is running here but its Claude hook \
                 (herdr-agent-state.sh) is not installed: Axle cannot verify the pane and \
                 will ask you to type /clear.",
                None,
            )
            .kind(Kind::Warn),
            line("usage", "on", None).kind(Kind::Ok),
        ]);
        assert_eq!(
            r.render(),
            "\
Axle status
───────────
Connection
  Server     · https://axle.example.com
  Reachable  ✓ yes (/readyz)
  Token      ✓ valid (laptop)

This machine
  Host  · laptop (AXL_HOST)

Harnesses
  Claude Code  ✓ configured
  Codex        ✗ not configured
               fix: axl install --harness codex
  Not found    · Cursor, Grok Build

Wake and handoff
  Handoff driver  ! herdr pane w1:p2, usable; herdr is running here but its Claude hook
                    (herdr-agent-state.sh) is not installed: Axle cannot verify the pane and will
                    ask you to type /clear.

Usage
  Reporting  ✓ on

Summary: ✗ 1 problem, 1 warning (marked !). Run the fix above.
"
        );
        assert!(!r.render().contains('\x1b'));
        let styled = r.render_styled(true, ui::PLAIN_WIDTH);
        assert!(styled.contains('\x1b'));
        assert_eq!(
            anstream::adapter::strip_str(&styled).to_string(),
            r.render()
        );
    }

    #[test]
    fn summary_counts_warnings_without_failing() {
        let r = report(vec![
            line("token", "not checked (server unreachable)", None).kind(Kind::Warn),
        ]);
        assert!(r.ok);
        assert!(
            r.render()
                .ends_with("Summary: ✓ no problems, 1 warning (marked !).\n"),
            "{}",
            r.render()
        );
    }
}
