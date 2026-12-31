//! `axl doctor`: can this machine do agent work? git, each harness CLI and its sign-in, `gh`,
//! free disk, the tools the current repository needs, the Axle server and token (the same
//! rows `axl status` shows), and harness CLIs too old for the configured model. Each check
//! is a pass, warn or fail line; only a fail makes the exit code non-zero. `axl install`
//! prints the same screen at its end and never fails on it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::install::{InstallEnv, display_name, redact};
use super::ui::{self, Kind};
use crate::bridge::wake::Version;
use crate::client::AxlDir;
use crate::install::{Harness, Manifest};
use crate::node::harness::{probe_cmd, signed_in};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Warn,
    Fail,
}

impl Outcome {
    fn word(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Warn => "warn",
            Outcome::Fail => "fail",
        }
    }

    fn kind(self) -> Kind {
        match self {
            Outcome::Pass => Kind::Ok,
            Outcome::Warn => Kind::Warn,
            Outcome::Fail => Kind::Err,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub outcome: Outcome,
    pub detail: String,
    /// The command that fixes it.
    pub fix: Option<String>,
}

impl Check {
    fn new(name: &str, outcome: Outcome, detail: impl Into<String>, fix: Option<&str>) -> Check {
        Check {
            name: name.to_string(),
            outcome,
            detail: detail.into(),
            fix: fix.map(str::to_string),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DoctorReport {
    pub checks: Vec<Check>,
}

impl DoctorReport {
    /// Failure when any check failed; warnings do not count.
    pub fn exit_code(&self) -> ExitCode {
        if self.checks.iter().any(|c| c.outcome == Outcome::Fail) {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }

    /// `  ✓ pass  name  detail` per check, `fix: <command>` under it, and a summary; ANSI
    /// styles only when `color`. The word carries the meaning, the glyph and colour repeat it.
    pub fn render(&self, color: bool) -> String {
        const TITLE: &str = "Axle doctor";
        let mut out = format!(
            "{}\n{}\n",
            ui::heading(TITLE, color),
            ui::paint(&"─".repeat(TITLE.len()), ui::DIM, color)
        );
        let width = self
            .checks
            .iter()
            .map(|c| c.name.chars().count())
            .max()
            .unwrap_or(0);
        for c in &self.checks {
            let pad = " ".repeat(width - c.name.chars().count());
            let state = ui::state(c.outcome.word(), c.outcome.kind(), color);
            out.push_str(&format!(
                "  {state}  {}{pad}  {}\n",
                c.name,
                redact(&c.detail)
            ));
            if let Some(fix) = &c.fix {
                // Under the detail: `  ✓ pass  ` is 10 columns.
                let indent = " ".repeat(10 + width + 2);
                out.push_str(&format!("{indent}{}\n", ui::hint(&redact(fix), color)));
            }
        }
        let count = |o: Outcome| self.checks.iter().filter(|c| c.outcome == o).count();
        let (fails, warns) = (count(Outcome::Fail), count(Outcome::Warn));
        let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
        let word = format!(
            "{}, {}.",
            plural(fails, "failure"),
            plural(warns, "warning")
        );
        let kind = if fails > 0 { Kind::Err } else { Kind::Ok };
        out.push_str(&format!(
            "\n{} {}\n",
            ui::heading("Summary:", color),
            ui::state(&word, kind, color)
        ));
        out
    }
}

/// `bin` as an executable file in a `path_env` directory.
pub fn which(path_env: Option<&OsStr>, bin: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path_env?)
        .map(|d| d.join(bin))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// `bin` is on the PATH: pass, else `missing` (fail or warn) with `fix`.
fn present(name: &str, bin: &str, path_env: Option<&OsStr>, missing: Outcome, fix: &str) -> Check {
    match which(path_env, bin) {
        Some(p) => Check::new(name, Outcome::Pass, p.display().to_string(), None),
        None => Check::new(
            name,
            missing,
            format!("`{bin}` is not on the PATH"),
            Some(fix),
        ),
    }
}

pub fn git(path_env: Option<&OsStr>) -> Check {
    present("git", "git", path_env, Outcome::Fail, "install git")
}

/// The harness CLI is on the PATH and, for Claude Code and Codex, signed in (their status
/// commands exit 0 when signed in). Other harnesses: presence only.
pub async fn harness(h: Harness, path_env: Option<&OsStr>) -> Check {
    let name = display_name(h);
    let Some(bin) = which(path_env, h.bin()) else {
        let detail = format!("configured; `{}` is not on the PATH", h.bin());
        // Axle launches Claude Code and Codex, and their sign-in check needs the CLI. Any
        // other harness found by its config folder may run as an app or IDE without one.
        if matches!(h, Harness::ClaudeCode | Harness::Codex) {
            let fix = format!("install {name}, or put `{}` on the PATH", h.bin());
            return Check::new(name, Outcome::Fail, detail, Some(&fix));
        }
        return Check::new(name, Outcome::Pass, detail, None);
    };
    let login = match h {
        Harness::ClaudeCode => "claude auth login",
        Harness::Codex => "codex login",
        _ => return Check::new(name, Outcome::Pass, bin.display().to_string(), None),
    };
    if signed_in(h.name(), &bin.to_string_lossy(), &[]).await {
        Check::new(name, Outcome::Pass, "signed in", None)
    } else {
        Check::new(name, Outcome::Fail, "not signed in", Some(login))
    }
}

/// `gh auth status`; a missing `gh` only warns (another forge may be in use).
pub async fn gh(path_env: Option<&OsStr>) -> Check {
    let Some(bin) = which(path_env, "gh") else {
        return Check::new(
            "gh",
            Outcome::Warn,
            "`gh` is not on the PATH (needed for GitHub pull requests)",
            Some("install the GitHub CLI (https://cli.github.com)"),
        );
    };
    match probe_cmd(&bin.to_string_lossy(), &["auth", "status"]).await {
        Some((true, _)) => Check::new("gh", Outcome::Pass, "signed in", None),
        _ => Check::new("gh", Outcome::Fail, "not signed in", Some("gh auth login")),
    }
}

const GIB: u64 = 1024 * 1024 * 1024;

/// Free space on `dir`'s filesystem (its nearest existing ancestor): warn under 10 GiB,
/// fail under 2 GiB.
pub fn disk(dir: &Path) -> Check {
    let name = "disk";
    // A relative `dir` (`CARGO_TARGET_DIR=target`) ends its ancestors at "", not the cwd.
    let absolute = std::env::current_dir().map(|cwd| cwd.join(dir));
    let dir = absolute.as_deref().unwrap_or(dir);
    let Some(dir) = dir.ancestors().find(|d| d.exists()) else {
        return Check::new(name, Outcome::Warn, "no folder to measure", None);
    };
    let Some(free) = free_bytes(dir) else {
        let detail = format!("could not read free space on {}", dir.display());
        return Check::new(name, Outcome::Warn, detail, None);
    };
    let detail = format!(
        "{:.1} GiB free on {}",
        free as f64 / GIB as f64,
        dir.display()
    );
    let fix = "free disk space (old cargo target folders are the usual cause)";
    if free < 2 * GIB {
        Check::new(name, Outcome::Fail, detail, Some(fix))
    } else if free < 10 * GIB {
        Check::new(name, Outcome::Warn, detail, Some(fix))
    } else {
        Check::new(name, Outcome::Pass, detail, None)
    }
}

fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs only fills the struct passed to it.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // the field types differ between macOS and Linux
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

/// The tools the repository at `root` needs, from its files: `Cargo.toml` → cargo, `go.mod`
/// → go, `uv.lock` → uv, `package.json` → node and its package manager (from the lock file,
/// else npm).
pub fn repo_tools(root: &Path, path_env: Option<&OsStr>) -> Vec<Check> {
    let has = |f: &str| root.join(f).exists();
    let mut tools = Vec::new();
    for (file, tool) in [("Cargo.toml", "cargo"), ("go.mod", "go"), ("uv.lock", "uv")] {
        if has(file) {
            tools.push((file, tool));
        }
    }
    if has("package.json") {
        tools.push(("package.json", "node"));
        let manager = [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lockb", "bun"),
            ("bun.lock", "bun"),
        ]
        .into_iter()
        .find(|(f, _)| has(f))
        .unwrap_or(("package.json", "npm"));
        tools.push(manager);
    }
    tools
        .into_iter()
        .map(|(file, tool)| {
            let mut c = present(
                tool,
                tool,
                path_env,
                Outcome::Fail,
                &format!("install {tool}"),
            );
            c.detail = format!("{} (for {file})", c.detail);
            c
        })
        .collect()
}

/// The oldest harness CLI that runs a model: `(harness, model prefix, minimum)`. An empty
/// prefix is every model, the harness's default included. To add one, append a row with
/// the release notes' minimum; the longest matching prefix wins.
pub const MODEL_MIN_VERSIONS: &[(&str, &str, Version)] = &[
    // The asyncRewake and SDK hooks Axle's Claude Code wakes rely on (`hook::rewake`).
    (
        "claude-code",
        "",
        Version(
            crate::hook::rewake::MINIMUM.0 as u64,
            crate::hook::rewake::MINIMUM.1 as u64,
            crate::hook::rewake::MINIMUM.2 as u64,
        ),
    ),
    // `turn/steer`, which Codex wakes use (`bridge::adapters::codex`).
    ("codex", "", crate::bridge::adapters::codex::MINIMUM),
];

/// A warning when `table` says `model` (`None`: the harness's default) needs a newer
/// `harness` CLI than `installed`; `None` when it does not, or nothing is known.
pub fn model_version(
    table: &[(&str, &str, Version)],
    harness: Harness,
    model: Option<&str>,
    installed: Option<Version>,
) -> Option<Check> {
    let m = model.unwrap_or_default();
    let (_, _, min) = table
        .iter()
        .filter(|(h, prefix, _)| *h == harness.name() && m.starts_with(prefix))
        .max_by_key(|(_, prefix, _)| prefix.len())?;
    let name = display_name(harness);
    let model = model.unwrap_or("the default model");
    let Some(installed) = installed else {
        return Some(Check {
            name: format!("{name} version"),
            outcome: Outcome::Warn,
            detail: format!(
                "could not read `{} --version`; {model} needs {min} or newer",
                harness.bin()
            ),
            fix: None,
        });
    };
    if installed >= *min {
        return None;
    }
    Some(Check {
        name: format!("{name} version"),
        outcome: Outcome::Warn,
        detail: format!("{name} {installed} is older than {min}, which {model} needs"),
        fix: Some(format!("upgrade {name} to {min} or newer")),
    })
}

/// The model the harness is configured to use: Claude Code's `model` in
/// `~/.claude/settings.json`, Codex's top-level `model` in `~/.codex/config.toml`.
pub fn configured_model(home: &Path, harness: Harness) -> Option<String> {
    match harness {
        Harness::ClaudeCode => {
            let text = std::fs::read_to_string(home.join(".claude/settings.json")).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            v.get("model")?.as_str().map(str::to_string)
        }
        Harness::Codex => {
            let text = std::fs::read_to_string(home.join(".codex/config.toml")).ok()?;
            let v: toml::Table = toml::from_str(&text).ok()?;
            v.get("model")?.as_str().map(str::to_string)
        }
        _ => None,
    }
}

/// The Connection rows `axl status` shows (reachable, token, version, …) as checks; the
/// information-only rows are left out.
async fn connection(env: &InstallEnv<'_>) -> Vec<Check> {
    let env_url = std::env::var("AXL_SERVER_URL").ok();
    let env_token = std::env::var("AXL_TOKEN").ok();
    let (lines, _, _) =
        super::status::connection_lines(env, env_url.as_deref(), env_token.as_deref()).await;
    lines
        .into_iter()
        .filter_map(|l| {
            let outcome = match l.kind {
                Kind::Ok => Outcome::Pass,
                Kind::Warn => Outcome::Warn,
                Kind::Err => Outcome::Fail,
                Kind::Info if l.fix.is_some() => Outcome::Fail,
                Kind::Info => return None,
            };
            Some(Check {
                name: format!("server {}", l.label),
                outcome,
                detail: l.value,
                fix: l.fix,
            })
        })
        .collect()
}

/// The repository root above `cwd` (the nearest folder with `.git`), else `cwd`.
fn repo_root(cwd: &Path) -> &Path {
    cwd.ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(cwd)
}

/// Every check, for the machine `env` describes, the repository at `cwd` and the cargo
/// target folder `cargo_target` (`CARGO_TARGET_DIR`; else `cwd` is measured).
pub async fn checks(env: &InstallEnv<'_>, cwd: &Path, cargo_target: Option<&Path>) -> DoctorReport {
    let path = env.path_env.as_deref();
    let mut checks = vec![git(path)];
    let recorded: Vec<Harness> = Manifest::load(&AxlDir::new(&env.home))
        .map(|m| m.entries.iter().map(|e| e.harness).collect())
        .unwrap_or_default();
    let mut versions = Vec::new();
    for h in Harness::ALL {
        if h == Harness::Hermes || !(recorded.contains(&h) || h.detect(&env.home, path)) {
            continue;
        }
        checks.push(harness(h, path).await);
        if let Some(bin) = which(path, h.bin())
            && MODEL_MIN_VERSIONS.iter().any(|(n, _, _)| *n == h.name())
        {
            let out = probe_cmd(&bin.to_string_lossy(), &["--version"]).await;
            let installed = out.and_then(|(_, o)| Version::find(&o));
            let model = configured_model(&env.home, h);
            versions.extend(model_version(
                MODEL_MIN_VERSIONS,
                h,
                model.as_deref(),
                installed,
            ));
        }
    }
    checks.extend(versions);
    checks.push(gh(path).await);
    checks.push(disk(cargo_target.unwrap_or(cwd)));
    checks.extend(repo_tools(repo_root(cwd), path));
    checks.extend(connection(env).await);
    DoctorReport { checks }
}

/// Runs every check and prints the screen to `env.out`.
pub async fn run(env: &mut InstallEnv<'_>, cwd: &Path, color: bool) -> DoctorReport {
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let report = checks(env, cwd, target.as_deref()).await;
    let _ = write!(env.out, "{}", report.render(color));
    report
}
