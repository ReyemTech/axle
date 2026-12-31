//! SessionStart's upgrade notices (fail-open, inside the hook's budget):
//!
//! - **Refreshed**: the install manifest was last written by an older axl (Homebrew or the
//!   installer replaced the binary underneath), so the hook runs `axl install --refresh` in
//!   process: this binary is the new one. When a harness config changed, the agent is told
//!   to ask the user to restart the session. A manifest written by a newer axl is left alone,
//!   so a stale binary never rewrites configs backwards. Only the installed axl refreshes
//!   (`installed_here`); any other axl (a dev build, a copy) leaves the configs alone and
//!   says so on stderr. A fleet run never refreshes.
//! - **Outdated**: this axl is older than the session's server (`X-Axl-Server-Version`) or
//!   than the latest release (`latest_release`, cached a day). The agent is told to ask the
//!   user, and to run only `axl upgrade --yes`, only after a yes.
//!
//! Each notice is shown at most once per session (`<pid>.<session>.notices` next to the
//! session file). Without a session file, only a fresh start shows them.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::bridge::session_file::{self, SessionInfo};
use crate::version::VERSION;

/// The refresh notice, naming the version this axl is.
pub fn refreshed_text(version: &str) -> String {
    format!(
        "Axle updated its hooks after an upgrade to v{version}; ask the user to restart this \
         session."
    )
}

/// The outdated notice: this axl `version` is older than `target`. With `in_place` (the
/// bridge switches to a newly installed axl by itself, `bridge::reexec`), the restart is
/// only a fallback.
pub fn outdated_text(version: &str, target: &str, in_place: bool) -> String {
    let after = if in_place {
        "Axle's MCP bridge then switches to the new version in place within a minute; ask \
         them to restart this session only if Axle's tools still look stale after that."
    } else {
        "Then ask them to restart this session."
    };
    format!(
        "axl {version} is older than {target}. Ask the user whether to upgrade; only if they \
         say yes, run `{}` in your shell. {after}",
        crate::latest_release::UPGRADE_COMMAND
    )
}

/// Whether the bridge switches to a newly installed axl in place, given
/// `AXL_BRIDGE_AUTO_REEXEC` (Unix only).
pub fn upgrades_in_place(auto_reexec: Option<&str>) -> bool {
    cfg!(unix) && crate::bridge::reexec::enabled(auto_reexec)
}

/// Where the notices this session was shown are recorded.
pub fn notices_path(session_file: &Path, session: crate::domain::SessionId) -> PathBuf {
    session_file.with_extension(format!("{session}.notices"))
}

/// The newest of `server` and `latest` when it is newer than `current`.
pub fn outdated_target(
    current: &str,
    server: Option<&str>,
    latest: Option<&str>,
) -> Option<String> {
    use crate::version::Version;
    [server, latest]
        .into_iter()
        .flatten()
        .filter_map(|v| Version::parse(v).map(|p| (p, v)))
        .filter(|(p, _)| Version::parse(current).is_some_and(|c| *p > c))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, raw)| raw.trim().trim_start_matches('v').to_string())
}

/// Whether the manifest was written by an axl older than this one (or before `installed_by`
/// existed) and records a harness: then a refresh is due.
fn due(m: &crate::install::Manifest) -> bool {
    if m.harnesses().is_empty() {
        return false;
    }
    match m.installed_by.as_deref() {
        None => true,
        Some(by) => crate::latest_release::newer(VERSION, by),
    }
}

/// Never answers: the refresh never asks.
struct NoPrompt;

impl crate::cli::Prompt for NoPrompt {
    fn choose(&self, _: &str, _: &[&str]) -> std::io::Result<usize> {
        Err(std::io::Error::other("the hook never asks"))
    }
    fn ask(&self, _: &str) -> std::io::Result<String> {
        Err(std::io::Error::other("the hook never asks"))
    }
}

/// What the refresh did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refresh {
    /// A harness config changed.
    Changed,
    /// Not due, nothing changed, or it failed.
    Unchanged,
    /// Due, but this axl is not the installed one: the stderr line saying so.
    Skipped(String),
}

/// The stderr line when this axl (`exe`) is not the installed one.
pub fn skipped_text(by: Option<&str>, exe: &Path) -> String {
    let by = by.map_or_else(|| "an older axl".to_string(), |b| format!("axl {b}"));
    format!(
        "harness configs were written by {by}; this axl {VERSION} ({}) is not the installed \
         one, so they were not refreshed. Run `axl install --refresh` with the installed axl.",
        exe.display()
    )
}

/// The installed axl's path when `exe` is it: the same file (dev and inode, through symlinks,
/// so a `brew upgrade` behind `/opt/homebrew/bin/axl` still counts) as the `axl` the manifest
/// records, which the refresh keeps writing. A manifest from before that record: `exe`, when
/// it is a known install method or the `axl` on PATH. `None`: not the installed axl.
fn installed_here(
    m: &crate::install::Manifest,
    exe: &Path,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    if let Some(axl) = m.axl.as_deref() {
        // A recorded axl that is gone authorizes nothing.
        return crate::install::paths::same_file(axl, exe).then(|| axl.to_path_buf());
    }
    let canonical = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let known = crate::cli::upgrade::detect(&canonical, home, env)
        != crate::cli::upgrade::InstallMethod::Unknown;
    let on_path =
        crate::install::paths::same_file_on_path(exe, env("PATH").as_deref().map(OsStr::new));
    (known || on_path.is_some()).then(|| exe.to_path_buf())
}

/// Runs `axl install --refresh` in process when it is due and this axl is the installed one.
/// `env` reads `PATH`, `CARGO_HOME`, `XDG_CONFIG_HOME` and `AXL_FLEET_RUN`. Every failure is
/// `Unchanged`.
pub fn refresh_after_upgrade(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Refresh {
    // A fleet run's binary and HOME are the node's, not the user's install.
    if crate::session_mode::fleet_run(env(crate::shared::fleet::RUN_ENV).as_deref(), None) {
        return Refresh::Unchanged;
    }
    let Ok(m) = crate::install::Manifest::load(&crate::client::AxlDir::new(home)) else {
        return Refresh::Unchanged;
    };
    if !due(&m) {
        return Refresh::Unchanged;
    }
    let Ok(exe) = std::env::current_exe() else {
        return Refresh::Unchanged;
    };
    let Some(axl) = installed_here(&m, &exe, home, env) else {
        return Refresh::Skipped(skipped_text(m.installed_by.as_deref(), &exe));
    };
    let path_env = env("PATH").map(std::ffi::OsString::from);
    let service_home = home.to_path_buf();
    let service = move || -> Result<Box<dyn crate::daemon::ServiceControl>, crate::daemon::NoServiceManager> {
        Err(crate::daemon::NoServiceManager {
            home: service_home.clone(),
            port: crate::daemon::DEFAULT_PORT,
        })
    };
    let mut out = Vec::new();
    let mut env = crate::cli::InstallEnv {
        home: home.to_path_buf(),
        path_env,
        current_exe: axl,
        interactive: false,
        prompt: &NoPrompt,
        out: &mut out,
        service: &service,
        reviewer_service: None,
        login_hooks: crate::cli::LoginHooks::default(),
        now: time::OffsetDateTime::now_utc(),
    };
    // No `codex --version` probe: it can take seconds, and the hook has fewer. Codex keeps
    // the delegation hooks its config has. Every write is atomic (temp file and rename).
    // A recorded axl is kept as is: PATH may hold an alias of the same file that could move.
    if crate::cli::install::refresh_with(&mut env, false, false, m.axl.clone())
        .is_ok_and(|r| !r.changed().is_empty())
    {
        Refresh::Changed
    } else {
        Refresh::Unchanged
    }
}

/// The server's advertised version, from `GET <server>/healthz`; `None` on any failure.
pub async fn server_version(client: &reqwest::Client, info: &SessionInfo) -> Option<String> {
    let url = format!("{}/healthz", info.server_url.trim_end_matches('/'));
    let res = client.get(url).send().await.ok()?;
    crate::version::ServerVersions::from_headers(res.headers()).map(|v| v.version)
}

/// What was found, before the once-per-session filter.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Found {
    pub refreshed: bool,
    pub outdated: Option<String>,
    /// The session's bridge upgrades in place (`upgrades_in_place`).
    pub in_place: bool,
}

/// The notices to inject: `found` minus those already recorded in `record` (then recorded
/// there). Without a record, `fresh_start` decides. Each notice comes with its key.
pub fn select(found: &Found, record: Option<&Path>, fresh_start: bool) -> Vec<String> {
    let mut picked: Vec<(String, String)> = Vec::new();
    if found.refreshed {
        picked.push((format!("refreshed {VERSION}"), refreshed_text(VERSION)));
    }
    if let Some(target) = &found.outdated {
        picked.push((
            format!("outdated {target}"),
            outdated_text(VERSION, target, found.in_place),
        ));
    }
    let Some(path) = record else {
        return if fresh_start {
            picked.into_iter().map(|(_, t)| t).collect()
        } else {
            Vec::new()
        };
    };
    let mut seen: BTreeSet<String> = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    picked.retain(|(key, _)| !seen.contains(key));
    if picked.is_empty() {
        return Vec::new();
    }
    seen.extend(picked.iter().map(|(k, _)| k.clone()));
    // Unrecorded means it would show again on every start: leave it out instead.
    if session_file::write_private_json(path, &seen).is_err() {
        return Vec::new();
    }
    picked.into_iter().map(|(_, t)| t).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_is_the_newest_newer_version() {
        assert_eq!(
            outdated_target("0.1.0", Some("0.2.0"), Some("0.3.0")).as_deref(),
            Some("0.3.0")
        );
        assert_eq!(
            outdated_target("0.1.0", Some("v0.4.0"), Some("0.3.0")).as_deref(),
            Some("0.4.0")
        );
        assert_eq!(outdated_target("0.5.0", Some("0.2.0"), Some("0.3.0")), None);
        assert_eq!(outdated_target("0.1.0", None, Some("junk")), None);
        assert_eq!(outdated_target("0.1.0", None, None), None);
    }

    #[test]
    fn texts_name_the_command_and_the_restart() {
        for in_place in [false, true] {
            let t = outdated_text("0.1.0", "0.2.0", in_place);
            assert!(t.contains("axl 0.1.0 is older than 0.2.0"), "{t}");
            assert!(
                t.contains("only if they say yes, run `axl upgrade --yes`"),
                "{t}"
            );
            assert!(t.contains("restart this session"), "{t}");
        }
        let t = outdated_text("0.1.0", "0.2.0", true);
        assert!(t.contains("switches to the new version in place"), "{t}");
        assert!(t.contains("only if Axle's tools still look stale"), "{t}");
        assert!(!outdated_text("0.1.0", "0.2.0", false).contains("in place"));
        assert!(upgrades_in_place(None) == cfg!(unix));
        assert!(!upgrades_in_place(Some("off")));
        assert!(refreshed_text("0.2.0").contains("upgrade to v0.2.0"));
    }

    #[test]
    fn each_notice_once_per_record() {
        let dir = std::env::temp_dir().join(format!("axl-notices-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("1.x.notices");
        let both = Found {
            refreshed: true,
            outdated: Some("9.0.0".into()),
            in_place: true,
        };
        assert_eq!(select(&both, Some(&record), false).len(), 2);
        assert!(
            select(&both, Some(&record), true).is_empty(),
            "already shown"
        );
        // A newer target is a new notice.
        let newer = Found {
            refreshed: true,
            outdated: Some("9.1.0".into()),
            in_place: true,
        };
        let again = select(&newer, Some(&record), false);
        assert_eq!(again.len(), 1);
        assert!(again[0].contains("9.1.0"));
        // No record: only a fresh start shows them.
        assert_eq!(select(&both, None, true).len(), 2);
        assert!(select(&both, None, false).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
