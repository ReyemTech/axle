//! OpenClaw: the `mcp.servers.axle` stdio server in the gateway's `openclaw.json`. No hooks
//! and no receiver: OpenClaw is pull only, and mail is read with `fetch_inbox` inside a turn.
//!
//! What OpenClaw documents (docs.openclaw.ai "Configuration — MCP, skills, and plugins" and
//! "Environment variables"; checked 2026-12-06):
//! - The config is JSON5 at `$OPENCLAW_CONFIG_PATH`, else `<state dir>/openclaw.json`. The
//!   state dir is `$OPENCLAW_STATE_DIR`, else `~/.openclaw` (`~/.openclaw-<profile>` under
//!   `$OPENCLAW_PROFILE`), where `$OPENCLAW_HOME` replaces the home directory. Both
//!   explicit paths expand `~`.
//! - Stdio servers are `mcp.servers.<name>` = `{command, args}`. The gateway watches the
//!   file and reloads it.
//! - The gateway starts a stdio server per OpenClaw session, but nothing in the process
//!   (no env var, no `_meta` on requests) says which agent or session it serves, and the
//!   gateway has no way for Axle to start a turn. So the bridge is one Axle session that is
//!   never woken. Revisit if OpenClaw adds a per-request session id.
//!
//! The file is edited on the shared JSONC CST (`super::jsonc`), whose parser accepts JSON5
//! (comments, unquoted keys, single quotes, trailing commas, hex and non-finite numbers).
//! Everything outside the edited spot is kept byte for byte, comments included, and the
//! install writes a timestamped backup as for every harness. A file the parser rejects,
//! or whose `mcp` / `mcp.servers` is not an object, is never rewritten: the editor returns
//! `EditError::NeedsManual` with the exact snippet.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstInputValue, CstObject};
use serde_json::Value;

use super::claude_code::read;
use super::jsonc::{self, string, strings};
use super::mcp_json::from_value;
use super::mcp_only::{created, entry, files_of, mine};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

pub const KEY: &str = "mcp.servers.axle";
const MCP: &str = "mcp";
const SERVERS: &str = "servers";
const SERVERS_KEY: &str = "mcp.servers";
const FILE_NAME: &str = "openclaw.json";

/// The note every install plan carries.
pub const PULL_ONLY_NOTE: &str = "OpenClaw is pull only: its gateway gives the MCP server no agent, session or per-request id and no way to start a turn, so axl does not wake it. Mail is read with fetch_inbox inside a turn.";

/// The `OPENCLAW_*` variables that decide where the config lives.
#[derive(Clone, Debug, Default)]
pub struct OpenclawEnv {
    pub config_path: Option<String>,
    pub state_dir: Option<String>,
    pub profile: Option<String>,
    pub home: Option<String>,
}

impl OpenclawEnv {
    /// The variables of the current process.
    pub fn current() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            config_path: get("OPENCLAW_CONFIG_PATH"),
            state_dir: get("OPENCLAW_STATE_DIR"),
            profile: get("OPENCLAW_PROFILE"),
            home: get("OPENCLAW_HOME"),
        }
    }
}

/// `~` and `~/x` start at `home`; anything else is taken as given.
fn expand(home: &Path, p: &str) -> PathBuf {
    match p {
        "~" => home.to_path_buf(),
        _ if p.starts_with("~/") => home.join(&p[2..]),
        _ => PathBuf::from(p),
    }
}

/// OpenClaw's state directory for `env`.
pub fn state_dir(home: &Path, env: &OpenclawEnv) -> PathBuf {
    if let Some(dir) = &env.state_dir {
        return expand(home, dir);
    }
    let base = env
        .home
        .as_deref()
        .map_or_else(|| home.to_path_buf(), |h| expand(home, h));
    match env.profile.as_deref() {
        None | Some("default") => base.join(".openclaw"),
        Some(profile) => base.join(format!(".openclaw-{profile}")),
    }
}

/// The active `openclaw.json` for `env`.
pub fn config_path(home: &Path, env: &OpenclawEnv) -> PathBuf {
    match &env.config_path {
        Some(p) => expand(home, p),
        None => state_dir(home, env).join(FILE_NAME),
    }
}

/// The directory that says OpenClaw is set up here (the config file's folder), for
/// detection.
pub fn home_dir(home: &Path) -> PathBuf {
    let file = config_path(home, &OpenclawEnv::current());
    file.parent().map_or(file.clone(), Path::to_path_buf)
}

/// Every folder an earlier install wrote `openclaw.json` to, from the manifest, whatever
/// the `OPENCLAW_*` variables say now.
pub fn recorded_dirs(manifest: &Manifest) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for e in manifest
        .entries
        .iter()
        .filter(|e| e.harness == Harness::Openclaw && e.key == KEY)
    {
        if let Some(dir) = e.file.parent()
            && !dirs.iter().any(|d| d == dir)
        {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

fn server(axl: &str) -> CstInputValue {
    jsonc::object(vec![
        ("command", string(axl)),
        ("args", strings(&["bridge", "--harness", "openclaw"])),
    ])
}

/// What to add by hand when the file cannot be edited.
pub fn snippet(axl: &str) -> String {
    let v = serde_json::json!({"mcp": {"servers": {"axle": jsonc::to_value(&server(axl))}}});
    serde_json::to_string_pretty(&v).unwrap() + "\n"
}

fn manual(file: &Path, reason: &str, snippet: &str) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.into(),
    }
}

/// `key` in `obj` as an object, created when missing; `Err` when it holds something else.
/// The bool is whether it was created.
fn object_at(
    obj: &CstObject,
    key: &str,
    file: &Path,
    path: &str,
    snippet: &str,
) -> Result<(CstObject, bool), EditError> {
    if obj
        .get(key)
        .is_some_and(|prop| prop.value().and_then(|v| v.as_object()).is_none())
    {
        return Err(manual(file, &format!("`{path}` is not an object"), snippet));
    }
    let created = obj.get(key).is_none();
    let child = obj.object_value_or_create(key).expect("validated object");
    Ok((child, created))
}

/// Plans an install into the config the current environment points at.
pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    plan_install_at(&config_path(home, &OpenclawEnv::current()), axl, manifest)
}

/// `plan_install` for every config an earlier install recorded in `dir` (`recorded_dirs`),
/// merged into one plan: two `$OPENCLAW_CONFIG_PATH` files can share a folder.
pub fn plan_install_in(
    dir: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let mut files: Vec<PathBuf> = Vec::new();
    for e in manifest
        .entries
        .iter()
        .filter(|e| e.harness == Harness::Openclaw && e.key == KEY && e.file.parent() == Some(dir))
    {
        if !files.contains(&e.file) {
            files.push(e.file.clone());
        }
    }
    if files.is_empty() {
        files.push(dir.join(FILE_NAME));
    }
    let mut plan = Plan::default();
    let mut entries = Vec::new();
    let mut adopted = Vec::new();
    for file in &files {
        let (p, e, a) = plan_install_at(file, axl, manifest)?;
        plan.edits.extend(p.edits);
        plan.links.extend(p.links);
        for n in p.notes {
            if !plan.notes.contains(&n) {
                plan.notes.push(n);
            }
        }
        entries.extend(e);
        adopted.extend(a);
    }
    Ok((plan, entries, adopted))
}

/// Plans `mcp.servers.axle` = `axl bridge --harness openclaw` in `file`.
pub fn plan_install_at(
    file: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let axl = axl.to_string_lossy().into_owned();
    let h = Harness::Openclaw;
    let mut plan = Plan::default();
    let mut entries = Vec::new();
    let mut adopted = Vec::new();

    let before = read(file)?;
    let snippet = snippet(&axl);
    let (root, obj) = jsonc::parse_object(file, before.as_deref().unwrap_or(""), &snippet)?;
    // Check both levels before creating either, so a refused file is left untouched.
    if let Some(mcp) = obj
        .get(MCP)
        .and_then(|p| p.value())
        .and_then(|v| v.as_object())
        && mcp
            .get(SERVERS)
            .is_some_and(|prop| prop.value().and_then(|v| v.as_object()).is_none())
    {
        return Err(manual(file, "`mcp.servers` is not an object", &snippet));
    }
    let (mcp, created_mcp) = object_at(&obj, MCP, file, MCP, &snippet)?;
    let (servers, created_servers) = object_at(&mcp, SERVERS, file, SERVERS_KEY, &snippet)?;
    let desired = server(&axl);
    match servers.get("axle") {
        Some(prop) => {
            let current = prop
                .value()
                .and_then(|v| v.to_serde_value())
                .unwrap_or(Value::Null);
            if current != jsonc::to_value(&desired) {
                prop.set_value(desired);
                let known = manifest
                    .entries
                    .iter()
                    .any(|e| e.harness == h && e.file == file && e.key == KEY);
                if !known {
                    adopted.push(format!("{KEY} in {}", file.display()));
                }
                entries.push(entry(h, file, EntryKind::Adopted, KEY, Some(current)));
            } else {
                entries.push(entry(h, file, EntryKind::Added, KEY, None));
            }
        }
        None => {
            servers.append("axle", desired);
            entries.push(entry(h, file, EntryKind::Added, KEY, None));
        }
    }
    if created_servers {
        entries.push(entry(h, file, EntryKind::Added, SERVERS_KEY, None));
    }
    if created_mcp {
        entries.push(entry(h, file, EntryKind::Added, MCP, None));
    }
    if before.is_none() {
        entries.push(entry(h, file, EntryKind::CreatedFile, "file", None));
    }
    plan.edits.push(FileEdit {
        path: file.to_path_buf(),
        before,
        after: Some(root.to_string()),
    });
    plan.notes.push(PULL_ONLY_NOTE.into());
    Ok((plan, entries, adopted))
}

/// Plans taking `mcp.servers.axle` out of every config the manifest recorded it in (or
/// putting back what install adopted), so a changed `$OPENCLAW_CONFIG_PATH` still finds it.
pub fn plan_uninstall(_home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Openclaw);
    let mut plan = Plan::default();
    for file in files_of(&mine, KEY) {
        let Some(before) = read(&file)? else { continue };
        let (root, obj) = jsonc::parse_object(&file, &before, "")?;
        restore(&file, &obj, &mine)?;
        let gone = created(&mine, &file) && obj.properties().is_empty();
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: (!gone).then(|| root.to_string()),
        });
    }
    Ok(plan)
}

fn restore(file: &Path, obj: &CstObject, mine: &[&ManifestEntry]) -> Result<(), EditError> {
    let by_hand = "restore `mcp.servers.axle` by hand";
    let added = |key: &str| {
        mine.iter()
            .any(|e| e.file == file && e.key == key && e.kind == EntryKind::Added)
    };
    let Some(mcp_prop) = obj.get(MCP) else {
        return Ok(());
    };
    let mcp = mcp_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| manual(file, "`mcp` is not an object", by_hand))?;
    let Some(servers_prop) = mcp.get(SERVERS) else {
        return Ok(());
    };
    let servers = servers_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| manual(file, "`mcp.servers` is not an object", by_hand))?;
    let recorded = mine.iter().find(|e| e.file == file && e.key == KEY);
    if let (Some(recorded), Some(axle)) = (recorded, servers.get("axle")) {
        match recorded.kind {
            EntryKind::Adopted => {
                if let Some(original) = &recorded.original {
                    axle.set_value(from_value(original));
                }
            }
            EntryKind::Added => axle.remove(),
            _ => {}
        }
    }
    if servers.properties().is_empty() && added(SERVERS_KEY) {
        servers_prop.remove();
    }
    if mcp.properties().is_empty() && added(MCP) {
        mcp_prop.remove();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> OpenclawEnv {
        OpenclawEnv::from_lookup(|k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn config_path_follows_openclaw_env() {
        let home = Path::new("/home/u");
        assert_eq!(
            config_path(home, &env(&[])),
            Path::new("/home/u/.openclaw/openclaw.json")
        );
        assert_eq!(
            config_path(home, &env(&[("OPENCLAW_PROFILE", "work")])),
            Path::new("/home/u/.openclaw-work/openclaw.json")
        );
        assert_eq!(
            config_path(home, &env(&[("OPENCLAW_HOME", "/srv/oc")])),
            Path::new("/srv/oc/.openclaw/openclaw.json")
        );
        assert_eq!(
            config_path(
                home,
                &env(&[("OPENCLAW_STATE_DIR", "~/state"), ("OPENCLAW_PROFILE", "x")])
            ),
            Path::new("/home/u/state/openclaw.json")
        );
        assert_eq!(
            config_path(
                home,
                &env(&[
                    ("OPENCLAW_CONFIG_PATH", "~/cfg/oc.json5"),
                    ("OPENCLAW_STATE_DIR", "/elsewhere"),
                ])
            ),
            Path::new("/home/u/cfg/oc.json5")
        );
        assert_eq!(
            config_path(home, &env(&[("OPENCLAW_CONFIG_PATH", "  ")])),
            Path::new("/home/u/.openclaw/openclaw.json")
        );
    }
}
