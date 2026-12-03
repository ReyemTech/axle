//! Gemini CLI: its MCP bridge, user hooks and instructions in `~/.gemini/settings.json`
//! and `~/.gemini/GEMINI.md`.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstArray, CstInputValue, CstObject};
use serde_json::Value;

use super::claude_code::read;
use super::jsonc::{self, object, string, strings};
use super::mcp_only::{created, entry, mine, plan_instructions, plan_remove_instructions};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

const MCP_KEY: &str = "mcpServers.axle";
const HOOKS: [(&str, &str, &str); 4] = [
    ("SessionStart", "startup", "session-start"),
    ("SessionStart", "resume", "session-start"),
    ("SessionStart", "clear", "session-start"),
    ("AfterAgent", "*", "stop"),
];

fn settings_path(home: &Path) -> PathBuf {
    home.join(".gemini/settings.json")
}

fn server(axl: &str) -> CstInputValue {
    object(vec![
        ("command", string(axl)),
        ("args", strings(&["bridge", "--harness", "gemini"])),
    ])
}

fn hook_group(axl: &str, matcher: &str, event: &str) -> CstInputValue {
    object(vec![
        ("matcher", string(matcher)),
        (
            "hooks",
            CstInputValue::Array(vec![object(vec![
                ("name", string(&format!("axle-{event}"))),
                ("type", string("command")),
                (
                    "command",
                    string(&format!("{axl} hook {event} --harness gemini")),
                ),
                ("timeout", jsonc::number(4000)),
            ])]),
        ),
    ])
}

fn snippet(axl: &str) -> String {
    format!(
        "{{\n  \"mcpServers\": {{\n    \"axle\": {{\n      \"command\": {},\n      \"args\": [\"bridge\", \"--harness\", \"gemini\"]\n    }}\n  }},\n  \"hooks\": {{\n    \"SessionStart\": [\n      {{\"matcher\": \"startup\", \"hooks\": [{{\"name\": \"axle-session-start\", \"type\": \"command\", \"command\": {} }}]}},\n      {{\"matcher\": \"resume\", \"hooks\": [{{\"name\": \"axle-session-start\", \"type\": \"command\", \"command\": {} }}]}},\n      {{\"matcher\": \"clear\", \"hooks\": [{{\"name\": \"axle-session-start\", \"type\": \"command\", \"command\": {} }}]}}\n    ],\n    \"AfterAgent\": [{{\"matcher\": \"*\", \"hooks\": [{{\"name\": \"axle-stop\", \"type\": \"command\", \"command\": {} }}]}}]\n  }}\n}}\n",
        serde_json::to_string(axl).unwrap(),
        serde_json::to_string(&format!("{axl} hook session-start --harness gemini")).unwrap(),
        serde_json::to_string(&format!("{axl} hook session-start --harness gemini")).unwrap(),
        serde_json::to_string(&format!("{axl} hook session-start --harness gemini")).unwrap(),
        serde_json::to_string(&format!("{axl} hook stop --harness gemini")).unwrap(),
    )
}

pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let axl = axl.to_string_lossy().into_owned();
    let file = settings_path(home);
    let before = read(&file)?;
    let snippet = snippet(&axl);
    let manual = |reason: &str| EditError::NeedsManual {
        file: file.clone(),
        reason: reason.into(),
        snippet: snippet.clone(),
    };
    let (root, obj) = jsonc::parse_object(&file, before.as_deref().unwrap_or(""), &snippet)?;
    for key in ["mcpServers", "hooks"] {
        if obj
            .get(key)
            .is_some_and(|p| p.value().and_then(|v| v.as_object()).is_none())
        {
            return Err(manual(&format!("`{key}` is not an object")));
        }
    }

    let mut plan = Plan::default();
    let mut entries = Vec::new();
    let mut adopted = Vec::new();
    let created_mcp_servers = obj.get("mcpServers").is_none();
    let created_hooks = obj.get("hooks").is_none();
    let servers = obj
        .object_value_or_create("mcpServers")
        .expect("validated object");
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
                    .any(|e| e.harness == Harness::Gemini && e.file == file && e.key == MCP_KEY);
                if !known {
                    adopted.push(format!("{MCP_KEY} in {}", file.display()));
                }
                entries.push(entry(
                    Harness::Gemini,
                    &file,
                    EntryKind::Adopted,
                    MCP_KEY,
                    Some(current),
                ));
            } else {
                entries.push(entry(
                    Harness::Gemini,
                    &file,
                    EntryKind::Added,
                    MCP_KEY,
                    None,
                ));
            }
        }
        None => {
            servers.append("axle", desired);
            entries.push(entry(
                Harness::Gemini,
                &file,
                EntryKind::Added,
                MCP_KEY,
                None,
            ));
        }
    }
    let hooks = obj
        .object_value_or_create("hooks")
        .expect("validated object");
    for (name, matcher, event) in HOOKS {
        let key = format!("hooks.{name}");
        let arr = hooks
            .array_value_or_create(name)
            .ok_or_else(|| manual(&format!("`{key}` is not an array")))?;
        if !has_axle_hook(&arr, &axl, matcher, event) {
            arr.append(hook_group(&axl, matcher, event));
        }
        entries.push(entry(Harness::Gemini, &file, EntryKind::Added, &key, None));
    }
    if created_mcp_servers {
        entries.push(entry(
            Harness::Gemini,
            &file,
            EntryKind::Added,
            "mcpServers",
            None,
        ));
    }
    if created_hooks {
        entries.push(entry(
            Harness::Gemini,
            &file,
            EntryKind::Added,
            "hooks",
            None,
        ));
    }
    if before.is_none() {
        entries.push(entry(
            Harness::Gemini,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(root.to_string()),
    });
    plan_instructions(
        Harness::Gemini,
        &home.join(".gemini/GEMINI.md"),
        &mut plan,
        &mut entries,
    )?;
    Ok((plan, entries, adopted))
}

fn has_axle_hook(groups: &CstArray, axl: &str, matcher: &str, event: &str) -> bool {
    let command = format!("{axl} hook {event} --harness gemini");
    groups.elements().iter().any(|group| {
        let matches = group
            .as_object()
            .and_then(|g| g.get("matcher"))
            .and_then(|p| p.value())
            .and_then(|v| v.as_string_lit())
            .and_then(|s| s.decoded_value().ok())
            .as_deref()
            == Some(matcher);
        matches
            && group
                .as_object()
                .and_then(|g| g.array_value("hooks"))
                .is_some_and(|hooks| {
                    hooks.elements().iter().any(|hook| {
                        hook.as_object()
                            .and_then(|h| h.get("command"))
                            .and_then(|p| p.value())
                            .and_then(|v| v.as_string_lit())
                            .and_then(|s| s.decoded_value().ok())
                            .as_deref()
                            == Some(command.as_str())
                    })
                })
    })
}

pub fn plan_uninstall(_home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Gemini);
    let mut plan = Plan::default();
    let file = settings_path_from_manifest(&mine);
    if let Some(file) = file
        && let Some(before) = read(&file)?
    {
        let (root, obj) = jsonc::parse_object(&file, &before, "")?;
        let hooks_prop = obj.get("hooks");
        let hooks = hooks_prop
            .as_ref()
            .map(|p| {
                p.value()
                    .and_then(|v| v.as_object())
                    .ok_or_else(|| EditError::NeedsManual {
                        file: file.clone(),
                        reason: "`hooks` is not an object".into(),
                        snippet:
                            "remove Axle's hooks from `hooks.SessionStart` and `hooks.AfterAgent`"
                                .into(),
                    })
            })
            .transpose()?;
        if let Some(servers_prop) = obj.get("mcpServers") {
            let servers = servers_prop
                .value()
                .and_then(|v| v.as_object())
                .ok_or_else(|| EditError::NeedsManual {
                    file: file.clone(),
                    reason: "`mcpServers` is not an object".into(),
                    snippet: "remove `mcpServers.axle` by hand".into(),
                })?;
            if let Some(axle) = servers.get("axle") {
                axle.remove();
            }
            if servers.properties().is_empty()
                && mine
                    .iter()
                    .any(|e| e.key == "mcpServers" && e.kind == EntryKind::Added)
            {
                servers_prop.remove();
            }
        }
        if let Some(hooks) = hooks {
            remove_axle_hooks(&hooks);
            if hooks.properties().is_empty()
                && mine
                    .iter()
                    .any(|e| e.key == "hooks" && e.kind == EntryKind::Added)
            {
                hooks_prop.expect("hooks property").remove();
            }
        }
        let gone = created(&mine, &file) && obj.properties().is_empty();
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: (!gone).then(|| root.to_string()),
        });
    }
    plan_remove_instructions(&mine, &_home.join(".gemini/GEMINI.md"), &mut plan)?;
    Ok(plan)
}

fn settings_path_from_manifest(mine: &[&ManifestEntry]) -> Option<PathBuf> {
    mine.iter()
        .find(|e| e.key.starts_with("mcpServers") || e.key.starts_with("hooks."))
        .map(|e| e.file.clone())
}

fn remove_axle_hooks(hooks: &CstObject) {
    for event in ["SessionStart", "AfterAgent"] {
        let Some(prop) = hooks.get(event) else {
            continue;
        };
        let Some(groups) = prop.array_value() else {
            continue;
        };
        for group in groups.elements() {
            let Some(group_obj) = group.as_object() else {
                continue;
            };
            let Some(handlers) = group_obj.array_value("hooks") else {
                continue;
            };
            for handler in handlers.elements() {
                let is_axle = handler
                    .as_object()
                    .and_then(|h| h.get("name"))
                    .and_then(|p| p.value())
                    .and_then(|n| n.as_string_lit())
                    .and_then(|s| s.decoded_value().ok())
                    .is_some_and(|name| name.starts_with("axle-"))
                    && handler
                        .as_object()
                        .and_then(|h| h.get("command"))
                        .and_then(|p| p.value())
                        .and_then(|n| n.as_string_lit())
                        .and_then(|s| s.decoded_value().ok())
                        .is_some_and(|command| {
                            let parts: Vec<_> = command.split_whitespace().collect();
                            parts
                                .first()
                                .is_some_and(|program| program.rsplit('/').next() == Some("axl"))
                                && parts.len() >= 5
                                && parts[parts.len() - 4] == "hook"
                                && matches!(parts[parts.len() - 3], "session-start" | "stop")
                                && parts[parts.len() - 2] == "--harness"
                                && parts[parts.len() - 1] == "gemini"
                        });
                if is_axle {
                    handler.remove();
                }
            }
            if handlers.elements().is_empty() {
                group.remove();
            }
        }
        if groups.elements().is_empty() {
            prop.remove();
        }
    }
}
