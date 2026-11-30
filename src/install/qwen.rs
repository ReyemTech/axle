//! Qwen Code: the `mcpServers.axle` stdio server in `~/.qwen/settings.json` and the
//! instructions block in `~/.qwen/QWEN.md`. No hooks: mail is pulled with `fetch_inbox`,
//! and axl never wakes Qwen. Qwen starts one MCP process per session, so the bridge's
//! process session is one chat.
//!
//! The settings file is edited on the shared JSONC CST (`super::jsonc`), so comments, key
//! order and trailing commas outside the edited spot survive. A file the CST cannot
//! parse, or whose `mcpServers` is not an object, is never rewritten: the editor returns
//! `EditError::NeedsManual` with the exact snippet.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstInputValue, CstObject};
use serde_json::Value;

use super::claude_code::read;
use super::jsonc::{self, object, strings};
use super::mcp_only::{
    created, entry, files_of, mine, plan_instructions, plan_remove_instructions,
};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

const MCP_KEY: &str = "mcpServers.axle";

fn dir(home: &Path) -> PathBuf {
    home.join(".qwen")
}

pub fn settings_path(home: &Path) -> PathBuf {
    dir(home).join("settings.json")
}

fn server(axl: &str) -> CstInputValue {
    object(vec![
        ("command", jsonc::string(axl)),
        ("args", strings(&["bridge", "--harness", "qwen"])),
    ])
}

fn snippet(axl: &str) -> String {
    let axl = serde_json::to_string(axl).expect("string serializes");
    format!(
        "{{\n  \"mcpServers\": {{\n    \"axle\": {{\n      \"command\": {axl},\n      \"args\": [\"bridge\", \"--harness\", \"qwen\"]\n    }}\n  }}\n}}\n"
    )
}

/// Plans an install: returns the plan, the manifest entries to record and a description
/// of each hand-made entry that was adopted.
pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let axl = axl.to_string_lossy().into_owned();
    let mut plan = Plan::default();
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut adopted: Vec<String> = Vec::new();

    let file = settings_path(home);
    let before = read(&file)?;
    let snip = snippet(&axl);
    let manual = |reason: &str| EditError::NeedsManual {
        file: file.clone(),
        reason: reason.into(),
        snippet: snip.clone(),
    };
    let desired = server(&axl);
    let after = if before.is_none() {
        entries.push(entry(
            Harness::Qwen,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
        entries.push(entry(Harness::Qwen, &file, EntryKind::Added, MCP_KEY, None));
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
                    entries.push(entry(Harness::Qwen, &file, EntryKind::Added, MCP_KEY, None));
                } else {
                    if current.get("env").is_some() {
                        plan.notes.push(
                            "the old axle entry set env; the managed entry does not (the original is in the manifest and the backup)"
                                .into(),
                        );
                    }
                    prop.set_value(desired);
                    let known = manifest
                        .entries
                        .iter()
                        .any(|e| e.harness == Harness::Qwen && e.file == file && e.key == MCP_KEY);
                    if !known {
                        adopted.push(format!("{MCP_KEY} in {}", file.display()));
                    }
                    entries.push(entry(
                        Harness::Qwen,
                        &file,
                        EntryKind::Adopted,
                        MCP_KEY,
                        Some(current),
                    ));
                }
            }
            None => {
                obj.object_value_or_create("mcpServers")
                    .ok_or_else(|| manual("`mcpServers` is not an object"))?
                    .append("axle", desired);
                entries.push(entry(Harness::Qwen, &file, EntryKind::Added, MCP_KEY, None));
            }
        }
        root.to_string()
    };
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });

    plan_instructions(
        Harness::Qwen,
        &dir(home).join("QWEN.md"),
        &mut plan,
        &mut entries,
    )?;
    Ok((plan, entries, adopted))
}

/// Plans the removal of the `axle` server and the instructions block. Adopted hand-made
/// entries are not restored (the backups keep them). A file install created is deleted
/// once nothing else is left in it.
pub fn plan_uninstall(home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Qwen);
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
    plan_remove_instructions(&mine, &dir(home).join("QWEN.md"), &mut plan)?;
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
