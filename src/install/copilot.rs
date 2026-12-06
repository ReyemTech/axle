//! GitHub Copilot CLI: under `$COPILOT_HOME` (default `~/.copilot`),
//! - the `mcpServers.axle` local server in `mcp-config.json`;
//! - `hooks/axle.json`, a hooks file of Axle's own (version 1: `sessionStart`,
//!   `postToolUse`, `agentStop`, each `axl hook <event> --harness copilot`);
//! - the instructions block in `copilot-instructions.md` (user-level instructions).
//!
//! `mcp-config.json` is edited on the shared JSONC CST (`super::jsonc`), so other servers,
//! key order and formatting survive. A file that does not parse, or whose `mcpServers` is
//! not an object, is never rewritten: the editor returns `EditError::NeedsManual` with the
//! exact snippet. The hooks file is Axle's alone: a hand-made one with the same name is
//! adopted (its old value kept in the manifest and the backup), one that is not valid JSON
//! is a manual step, and uninstall deletes it.
//!
//! Repository files (`.github/mcp.json`, `.github/copilot-instructions.md`) are left alone:
//! install changes only the user's own configuration.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstInputValue, CstObject};
use serde_json::{Value, json};

use super::claude_code::{read, shell_word};
use super::jsonc::{self, object, strings};
use super::mcp_only::{
    created, entry, files_of, mine, plan_instructions, plan_remove_instructions,
};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

const MCP_KEY: &str = "mcpServers.axle";
const HOOKS_KEY: &str = "hooks";
/// Copilot's default is 30 s; the hook ends itself well inside this (`hook::ceiling`).
const HOOK_TIMEOUT_SEC: u64 = 10;

/// `$COPILOT_HOME` as Copilot reads it: unset or blank is `~/.copilot`, `~` and `~/x` start
/// at the home directory, and a relative path is taken from the home directory.
pub fn copilot_home(home: &Path, copilot_home_env: Option<&str>) -> PathBuf {
    match copilot_home_env.map(str::trim) {
        None | Some("") => home.join(".copilot"),
        Some("~") => home.to_path_buf(),
        Some(p) if p.starts_with("~/") => home.join(&p[2..]),
        Some(p) if p.starts_with('/') => PathBuf::from(p),
        Some(p) => home.join(p),
    }
}

/// The directory for the current process environment.
pub fn home_dir(home: &Path) -> PathBuf {
    copilot_home(home, std::env::var("COPILOT_HOME").ok().as_deref())
}

/// Every Copilot directory an earlier install wrote to, from the manifest (the folders of
/// its recorded `mcp-config.json` and instructions files), whatever `$COPILOT_HOME` says
/// now. Installs under different `$COPILOT_HOME` values leave several.
pub fn recorded_dirs(manifest: &Manifest) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for e in manifest
        .entries
        .iter()
        .filter(|e| e.harness == Harness::Copilot)
    {
        let known = e
            .file
            .file_name()
            .is_some_and(|n| n == "mcp-config.json" || n == "copilot-instructions.md");
        if let Some(dir) = e.file.parent().filter(|_| known)
            && !dirs.iter().any(|d| d == dir)
        {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

pub fn mcp_config_path(dir: &Path) -> PathBuf {
    dir.join("mcp-config.json")
}

pub fn hooks_path(dir: &Path) -> PathBuf {
    dir.join("hooks").join("axle.json")
}

pub fn instructions_path(dir: &Path) -> PathBuf {
    dir.join("copilot-instructions.md")
}

fn server(axl: &str) -> CstInputValue {
    object(vec![
        ("type", jsonc::string("local")),
        ("command", jsonc::string(axl)),
        ("args", strings(&["bridge", "--harness", "copilot"])),
        ("tools", strings(&["*"])),
    ])
}

fn mcp_snippet(axl: &str) -> String {
    let server = json!({"mcpServers": {"axle": jsonc::to_value(&server(axl))}});
    format!(
        "{}\n",
        serde_json::to_string_pretty(&server).expect("value serializes")
    )
}

/// The hooks file Axle owns, as a value.
pub fn hooks_value(axl: &str) -> Value {
    let hook = |event: &str| {
        json!([{
            "type": "command",
            "bash": format!("{} hook {event} --harness copilot", shell_word(axl)),
            "timeoutSec": HOOK_TIMEOUT_SEC,
        }])
    };
    json!({
        "version": 1,
        "hooks": {
            "sessionStart": hook("session-start"),
            "postToolUse": hook("post-tool-use"),
            "agentStop": hook("stop"),
        }
    })
}

fn hooks_text(axl: &str) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(&hooks_value(axl)).expect("value serializes")
    )
}

/// Plans an install for the current `$COPILOT_HOME`.
pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    plan_install_in(&home_dir(home), axl, manifest)
}

/// `plan_install` with the Copilot directory given: returns the plan, the manifest entries
/// to record and a description of each hand-made entry that was adopted.
pub fn plan_install_in(
    dir: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let axl = axl.to_string_lossy().into_owned();
    let mut plan = Plan::default();
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut adopted: Vec<String> = Vec::new();
    plan_mcp(dir, &axl, manifest, &mut plan, &mut entries, &mut adopted)?;
    plan_hooks(dir, &axl, manifest, &mut plan, &mut entries, &mut adopted)?;
    plan_instructions(
        Harness::Copilot,
        &instructions_path(dir),
        &mut plan,
        &mut entries,
    )?;
    Ok((plan, entries, adopted))
}

fn known(manifest: &Manifest, file: &Path, key: &str) -> bool {
    manifest
        .entries
        .iter()
        .any(|e| e.harness == Harness::Copilot && e.file == file && e.key == key)
}

fn plan_mcp(
    dir: &Path,
    axl: &str,
    manifest: &Manifest,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
    adopted: &mut Vec<String>,
) -> Result<(), EditError> {
    let h = Harness::Copilot;
    let file = mcp_config_path(dir);
    let before = read(&file)?;
    let snip = mcp_snippet(axl);
    let manual = |reason: &str| EditError::NeedsManual {
        file: file.clone(),
        reason: reason.into(),
        snippet: snip.clone(),
    };
    let desired = server(axl);
    let after = if before.is_none() {
        entries.push(entry(h, &file, EntryKind::CreatedFile, "file", None));
        entries.push(entry(h, &file, EntryKind::Added, MCP_KEY, None));
        jsonc::render(object(vec![(
            "mcpServers",
            object(vec![("axle", desired)]),
        )]))
    } else {
        let (root, obj) = jsonc::parse_object(&file, before.as_deref().unwrap_or(""), &snip)?;
        let servers = match obj.get("mcpServers") {
            None => None,
            Some(p) => Some(
                p.value()
                    .and_then(|v| v.as_object())
                    .ok_or_else(|| manual("`mcpServers` is not an object"))?,
            ),
        };
        match servers.as_ref().and_then(|s| s.get("axle")) {
            Some(prop) => {
                let current = prop
                    .value()
                    .and_then(|v| v.to_serde_value())
                    .unwrap_or(Value::Null);
                if current == jsonc::to_value(&desired) {
                    entries.push(entry(h, &file, EntryKind::Added, MCP_KEY, None));
                } else {
                    if current.get("env").is_some() {
                        plan.notes.push(
                            "the old axle entry set env; the managed entry does not (the original is in the manifest and the backup)"
                                .into(),
                        );
                    }
                    prop.set_value(desired);
                    if !known(manifest, &file, MCP_KEY) {
                        adopted.push(format!("{MCP_KEY} in {}", file.display()));
                    }
                    entries.push(entry(h, &file, EntryKind::Adopted, MCP_KEY, Some(current)));
                }
            }
            None => {
                obj.object_value_or_create("mcpServers")
                    .ok_or_else(|| manual("`mcpServers` is not an object"))?
                    .append("axle", desired);
                entries.push(entry(h, &file, EntryKind::Added, MCP_KEY, None));
            }
        }
        root.to_string()
    };
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });
    Ok(())
}

fn plan_hooks(
    dir: &Path,
    axl: &str,
    manifest: &Manifest,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
    adopted: &mut Vec<String>,
) -> Result<(), EditError> {
    let h = Harness::Copilot;
    let file = hooks_path(dir);
    let before = read(&file)?;
    let text = hooks_text(axl);
    match before.as_deref() {
        None => {
            entries.push(entry(h, &file, EntryKind::CreatedFile, "file", None));
            entries.push(entry(h, &file, EntryKind::Added, HOOKS_KEY, None));
        }
        Some(old) => {
            let current: Value = serde_json::from_str(old).map_err(|e| EditError::NeedsManual {
                file: file.clone(),
                reason: format!("it is not valid JSON ({e}); axl will not rewrite it"),
                snippet: text.clone(),
            })?;
            if current == hooks_value(axl) {
                entries.push(entry(h, &file, EntryKind::Added, HOOKS_KEY, None));
            } else {
                // A file from an earlier install (another axl path) is ours already; any
                // other is adopted, its value kept.
                if !known(manifest, &file, HOOKS_KEY) {
                    adopted.push(file.display().to_string());
                }
                entries.push(entry(
                    h,
                    &file,
                    EntryKind::Adopted,
                    HOOKS_KEY,
                    Some(current),
                ));
            }
        }
    }
    // An equal value in other formatting is left as it is.
    let after = match before.as_deref() {
        Some(old) if serde_json::from_str::<Value>(old).ok() == Some(hooks_value(axl)) => {
            old.to_string()
        }
        _ => text,
    };
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });
    Ok(())
}

/// Plans the removal of the `axle` server, Axle's hooks file and the instructions block,
/// from the files the manifest recorded. Adopted hand-made entries are not restored (the
/// backups keep them). A file install created is deleted once nothing else is left in it.
pub fn plan_uninstall(_home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Copilot);
    let mut plan = Plan::default();
    for file in files_of(&mine, MCP_KEY) {
        let Some(before) = read(&file)? else { continue };
        let (root, obj) = jsonc::parse_object(&file, &before, "")?;
        remove_axle(&file, &obj)?;
        let gone = created(&mine, &file) && obj.properties().is_empty();
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: (!gone).then(|| root.to_string()),
        });
    }
    for file in files_of(&mine, HOOKS_KEY) {
        let Some(before) = read(&file)? else { continue };
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: None,
        });
    }
    let blocks: Vec<PathBuf> = files_of(&mine, "block");
    for file in blocks {
        plan_remove_instructions(&mine, &file, &mut plan)?;
    }
    Ok(plan)
}

/// Removes `mcpServers.axle`, and `mcpServers` itself when that leaves it empty.
fn remove_axle(file: &Path, obj: &CstObject) -> Result<(), EditError> {
    let Some(servers_prop) = obj.get("mcpServers") else {
        return Ok(());
    };
    let servers = servers_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| EditError::NeedsManual {
            file: file.to_path_buf(),
            reason: "`mcpServers` is not an object".into(),
            snippet: "remove the `axle` entry under `mcpServers` by hand".into(),
        })?;
    if let Some(p) = servers.get("axle") {
        p.remove();
        if servers.properties().is_empty() {
            servers_prop.remove();
        }
    }
    Ok(())
}
