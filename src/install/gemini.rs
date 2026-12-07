//! Gemini CLI: its MCP bridge, user hooks and instructions in `~/.gemini/settings.json`
//! and `~/.gemini/GEMINI.md`.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstArray, CstInputValue, CstObject};
use serde_json::Value;

use super::claude_code::{read, shell_word};
use super::jsonc::{self, object, string, strings};
use super::mcp_only::{created, entry, mine, plan_instructions, plan_remove_instructions};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

const MCP_KEY: &str = "mcpServers.axle";
const BACKGROUND_COMPLETION_KEY: &str = "tools.shell.backgroundCompletionBehavior";
const MODEL_STEERING_KEY: &str = "experimental.modelSteering";
const HOOKS: [(&str, &str, &str); 5] = [
    ("SessionStart", "startup", "session-start"),
    ("SessionStart", "resume", "session-start"),
    ("SessionStart", "clear", "session-start"),
    ("BeforeAgent", "*", "user-prompt-submit"),
    ("AfterAgent", "*", "stop"),
];

fn settings_path(home: &Path) -> PathBuf {
    home.join(".gemini/settings.json")
}

/// Whether Gemini's user settings enable model steering, which is required for idle wakes
/// to start a turn.
pub fn model_steering_enabled(home: &Path) -> bool {
    let file = settings_path(home);
    let Ok(Some(before)) = read(&file) else {
        return false;
    };
    let Ok((_, settings)) = jsonc::parse_object(&file, &before, "") else {
        return false;
    };
    settings
        .get("experimental")
        .and_then(|p| p.value().and_then(|v| v.as_object()))
        .and_then(|experimental| experimental.get("modelSteering"))
        .and_then(|p| p.value().and_then(|v| v.to_serde_value()))
        == Some(Value::Bool(true))
}

fn server(axl: &str) -> CstInputValue {
    object(vec![
        ("command", string(axl)),
        ("args", strings(&["bridge", "--harness", "gemini"])),
    ])
}

fn install_background_completion(
    file: &Path,
    settings: &CstObject,
    manifest: &[ManifestEntry],
    entries: &mut Vec<ManifestEntry>,
    adopted: &mut Vec<String>,
) -> Result<(), String> {
    let created_tools = settings.get("tools").is_none();
    let tools = settings
        .object_value_or_create("tools")
        .expect("validated object");
    let created_shell = tools.get("shell").is_none();
    if tools
        .get("shell")
        .is_some_and(|p| p.value().and_then(|v| v.as_object()).is_none())
    {
        return Err("`tools.shell` is not an object".into());
    }
    let shell = tools
        .object_value_or_create("shell")
        .expect("validated object");
    match shell.get("backgroundCompletionBehavior") {
        Some(prop) => {
            let current = prop
                .value()
                .and_then(|v| v.to_serde_value())
                .unwrap_or(Value::Null);
            if current != Value::String("inject".into()) {
                prop.set_value(string("inject"));
            }
            let known = manifest.iter().any(|e| {
                e.harness == Harness::Gemini && e.file == file && e.key == BACKGROUND_COMPLETION_KEY
            });
            if !known {
                adopted.push(format!("{BACKGROUND_COMPLETION_KEY} in {}", file.display()));
            }
            entries.push(entry(
                Harness::Gemini,
                file,
                EntryKind::Adopted,
                BACKGROUND_COMPLETION_KEY,
                Some(current),
            ));
        }
        None => {
            shell.append("backgroundCompletionBehavior", string("inject"));
            entries.push(entry(
                Harness::Gemini,
                file,
                EntryKind::Added,
                BACKGROUND_COMPLETION_KEY,
                None,
            ));
        }
    }
    if created_shell {
        entries.push(entry(
            Harness::Gemini,
            file,
            EntryKind::Added,
            "tools.shell",
            None,
        ));
    }
    if created_tools {
        entries.push(entry(
            Harness::Gemini,
            file,
            EntryKind::Added,
            "tools",
            None,
        ));
    }
    Ok(())
}

fn install_model_steering(
    file: &Path,
    settings: &CstObject,
    manifest: &[ManifestEntry],
    entries: &mut Vec<ManifestEntry>,
    adopted: &mut Vec<String>,
) -> Result<(), String> {
    if settings
        .get("experimental")
        .is_some_and(|p| p.value().and_then(|v| v.as_object()).is_none())
    {
        return Err("`experimental` is not an object".into());
    }
    let created_experimental = settings.get("experimental").is_none();
    let experimental = settings
        .object_value_or_create("experimental")
        .expect("validated object");
    match experimental.get("modelSteering") {
        Some(prop) => {
            let current = prop
                .value()
                .and_then(|v| v.to_serde_value())
                .unwrap_or(Value::Null);
            if current != Value::Bool(true) {
                prop.set_value(CstInputValue::Bool(true));
            }
            let known = manifest.iter().any(|e| {
                e.harness == Harness::Gemini && e.file == file && e.key == MODEL_STEERING_KEY
            });
            if !known {
                adopted.push(format!("{MODEL_STEERING_KEY} in {}", file.display()));
            }
            entries.push(entry(
                Harness::Gemini,
                file,
                EntryKind::Adopted,
                MODEL_STEERING_KEY,
                Some(current),
            ));
        }
        None => {
            experimental.append("modelSteering", CstInputValue::Bool(true));
            entries.push(entry(
                Harness::Gemini,
                file,
                EntryKind::Added,
                MODEL_STEERING_KEY,
                None,
            ));
        }
    }
    if created_experimental {
        entries.push(entry(
            Harness::Gemini,
            file,
            EntryKind::Added,
            "experimental",
            None,
        ));
    }
    Ok(())
}

fn hook_group(axl: &str, matcher: &str, event: &str) -> CstInputValue {
    object(vec![
        ("matcher", string(matcher)),
        (
            "hooks",
            CstInputValue::Array(vec![object(vec![
                ("name", string(&format!("axle-{event}"))),
                ("type", string("command")),
                ("command", string(&hook_command(axl, event))),
                ("timeout", jsonc::number(4000)),
            ])]),
        ),
    ])
}

fn hook_command(axl: &str, event: &str) -> String {
    format!("{} hook {event} --harness gemini", shell_word(axl))
}

fn snippet(axl: &str) -> String {
    let session_start = HOOKS
        .iter()
        .filter(|(name, _, _)| *name == "SessionStart")
        .map(|(_, matcher, event)| hook_group(axl, matcher, event))
        .collect();
    let before_agent = HOOKS
        .iter()
        .filter(|(name, _, _)| *name == "BeforeAgent")
        .map(|(_, matcher, event)| hook_group(axl, matcher, event))
        .collect();
    let after_agent = HOOKS
        .iter()
        .filter(|(name, _, _)| *name == "AfterAgent")
        .map(|(_, matcher, event)| hook_group(axl, matcher, event))
        .collect();
    jsonc::render(object(vec![
        ("mcpServers", object(vec![("axle", server(axl))])),
        (
            "tools",
            object(vec![(
                "shell",
                object(vec![("backgroundCompletionBehavior", string("inject"))]),
            )]),
        ),
        (
            "hooks",
            object(vec![
                ("SessionStart", CstInputValue::Array(session_start)),
                ("BeforeAgent", CstInputValue::Array(before_agent)),
                ("AfterAgent", CstInputValue::Array(after_agent)),
            ]),
        ),
    ]))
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
    if obj
        .get("tools")
        .is_some_and(|p| p.value().and_then(|v| v.as_object()).is_none())
    {
        return Err(manual("`tools` is not an object"));
    }
    if obj
        .get("experimental")
        .is_some_and(|p| p.value().and_then(|v| v.as_object()).is_none())
    {
        return Err(manual("`experimental` is not an object"));
    }

    let mut plan = Plan::default();
    let mut entries = Vec::new();
    let mut adopted = Vec::new();
    install_background_completion(&file, &obj, &manifest.entries, &mut entries, &mut adopted)
        .map_err(|reason| manual(&reason))?;
    install_model_steering(&file, &obj, &manifest.entries, &mut entries, &mut adopted)
        .map_err(|reason| manual(&reason))?;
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
        if !ensure_axle_hook(&arr, &axl, matcher, event) {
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
    // Antigravity (agy and the App) reads `~/.gemini/GEMINI.md` too, so this block is the
    // shared, harness-neutral instructions only: nothing Gemini-CLI-specific goes in it.
    plan_instructions(
        Harness::Gemini,
        &home.join(".gemini/GEMINI.md"),
        &mut plan,
        &mut entries,
    )?;
    Ok((plan, entries, adopted))
}

fn ensure_axle_hook(groups: &CstArray, axl: &str, matcher: &str, event: &str) -> bool {
    let command = hook_command(axl, event);
    let name = format!("axle-{event}");
    for group in groups.elements() {
        let Some(group) = group.as_object() else {
            continue;
        };
        let matches = group
            .get("matcher")
            .and_then(|p| p.value())
            .and_then(|v| v.as_string_lit())
            .and_then(|s| s.decoded_value().ok())
            .as_deref()
            == Some(matcher);
        if !matches {
            continue;
        }
        let Some(hooks) = group.array_value("hooks") else {
            continue;
        };
        for hook in hooks.elements() {
            let Some(hook) = hook.as_object() else {
                continue;
            };
            let hook_name = hook
                .get("name")
                .and_then(|p| p.value())
                .and_then(|v| v.as_string_lit())
                .and_then(|s| s.decoded_value().ok());
            let existing_command = hook
                .get("command")
                .and_then(|p| p.value())
                .and_then(|v| v.as_string_lit())
                .and_then(|s| s.decoded_value().ok());
            if hook_name.as_deref() == Some(name.as_str())
                && existing_command
                    .as_deref()
                    .is_some_and(|old| is_gemini_hook_command(old, event))
            {
                if existing_command.as_deref() != Some(command.as_str())
                    && let Some(command_prop) = hook.get("command")
                {
                    command_prop.set_value(string(&command));
                }
                return true;
            }
        }
    }
    false
}

fn is_gemini_hook_command(command: &str, event: &str) -> bool {
    let suffix = format!(" hook {event} --harness gemini");
    let Some(program) = command.strip_suffix(&suffix) else {
        return false;
    };
    decode_shell_word(program).is_some_and(|program| {
        Path::new(&program)
            .file_name()
            .and_then(|name| name.to_str())
            == Some("axl")
    })
}

fn decode_shell_word(word: &str) -> Option<String> {
    if !word.starts_with('\'') {
        return (!word.is_empty()
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/._-+@:".contains(c)))
        .then(|| word.to_string());
    }

    let chars: Vec<_> = word.chars().collect();
    if chars.last() != Some(&'\'') {
        return None;
    }
    let end = chars.len() - 1;
    let mut decoded = String::new();
    let mut i = 1;
    while i < end {
        if chars[i] == '\'' {
            if i + 3 >= end || chars[i + 1] != '\\' || chars[i + 2] != '\'' || chars[i + 3] != '\''
            {
                return None;
            }
            decoded.push('\'');
            i += 4;
        } else {
            decoded.push(chars[i]);
            i += 1;
        }
    }
    Some(decoded)
}

pub fn plan_uninstall(_home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Gemini);
    let mut plan = Plan::default();
    let file = settings_path_from_manifest(&mine);
    if let Some(file) = file
        && let Some(before) = read(&file)?
    {
        let (root, obj) = jsonc::parse_object(&file, &before, "")?;
        restore_background_completion(&file, &obj, &mine)?;
        restore_model_steering(&file, &obj, &mine)?;
        let hooks_prop = obj.get("hooks");
        let hooks = hooks_prop
            .as_ref()
            .map(|p| {
                p.value()
                    .and_then(|v| v.as_object())
                    .ok_or_else(|| EditError::NeedsManual {
                        file: file.clone(),
                        reason: "`hooks` is not an object".into(),
                        snippet: "remove Axle's hooks from `hooks.SessionStart`, `hooks.BeforeAgent` and `hooks.AfterAgent`".into(),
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
        .find(|e| {
            e.key.starts_with("mcpServers")
                || e.key.starts_with("hooks.")
                || e.key == BACKGROUND_COMPLETION_KEY
                || e.key == MODEL_STEERING_KEY
        })
        .map(|e| e.file.clone())
}

fn restore_model_steering(
    file: &Path,
    settings: &CstObject,
    mine: &[&ManifestEntry],
) -> Result<(), EditError> {
    let Some(entry) = mine
        .iter()
        .find(|e| e.file == file && e.key == MODEL_STEERING_KEY)
    else {
        return Ok(());
    };
    let Some(experimental_prop) = settings.get("experimental") else {
        return Ok(());
    };
    let experimental = experimental_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| EditError::NeedsManual {
            file: file.to_path_buf(),
            reason: "`experimental` is not an object".into(),
            snippet: "restore `experimental.modelSteering` by hand".into(),
        })?;
    let Some(steering) = experimental.get("modelSteering") else {
        return Ok(());
    };
    match entry.kind {
        EntryKind::Adopted => {
            if let Some(original) = &entry.original {
                steering.set_value(from_value(original));
            }
        }
        EntryKind::Added => {
            steering.remove();
            if mine
                .iter()
                .any(|e| e.file == file && e.key == "experimental" && e.kind == EntryKind::Added)
                && experimental.properties().is_empty()
            {
                experimental_prop.remove();
            }
        }
        _ => {}
    }
    Ok(())
}

fn restore_background_completion(
    file: &Path,
    settings: &CstObject,
    mine: &[&ManifestEntry],
) -> Result<(), EditError> {
    let Some(entry) = mine
        .iter()
        .find(|e| e.file == file && e.key == BACKGROUND_COMPLETION_KEY)
    else {
        return Ok(());
    };
    let Some(tools_prop) = settings.get("tools") else {
        return Ok(());
    };
    let tools = tools_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| EditError::NeedsManual {
            file: file.to_path_buf(),
            reason: "`tools` is not an object".into(),
            snippet: "restore `tools.shell.backgroundCompletionBehavior` by hand".into(),
        })?;
    let Some(shell_prop) = tools.get("shell") else {
        return Ok(());
    };
    let shell = shell_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| EditError::NeedsManual {
            file: file.to_path_buf(),
            reason: "`tools.shell` is not an object".into(),
            snippet: "restore `tools.shell.backgroundCompletionBehavior` by hand".into(),
        })?;
    let Some(behavior) = shell.get("backgroundCompletionBehavior") else {
        return Ok(());
    };
    match entry.kind {
        EntryKind::Adopted => {
            if let Some(original) = &entry.original {
                behavior.set_value(from_value(original));
            }
        }
        EntryKind::Added => {
            behavior.remove();
            if mine
                .iter()
                .any(|e| e.file == file && e.key == "tools.shell" && e.kind == EntryKind::Added)
                && shell.properties().is_empty()
            {
                shell_prop.remove();
            }
            if mine
                .iter()
                .any(|e| e.file == file && e.key == "tools" && e.kind == EntryKind::Added)
                && tools.properties().is_empty()
            {
                tools_prop.remove();
            }
        }
        _ => {}
    }
    Ok(())
}

fn from_value(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(value) => CstInputValue::Bool(*value),
        Value::Number(value) => CstInputValue::Number(value.to_string()),
        Value::String(value) => string(value),
        Value::Array(values) => CstInputValue::Array(values.iter().map(from_value).collect()),
        Value::Object(values) => CstInputValue::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), from_value(value)))
                .collect(),
        ),
    }
}

fn remove_axle_hooks(hooks: &CstObject) {
    for event in ["SessionStart", "BeforeAgent", "AfterAgent"] {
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
                let name = handler
                    .as_object()
                    .and_then(|h| h.get("name"))
                    .and_then(|p| p.value())
                    .and_then(|n| n.as_string_lit())
                    .and_then(|s| s.decoded_value().ok())
                    .and_then(|name| name.strip_prefix("axle-").map(str::to_owned));
                let event = name.as_deref().filter(|event| {
                    matches!(*event, "session-start" | "user-prompt-submit" | "stop")
                });
                let is_axle = event.is_some_and(|event| {
                    handler
                        .as_object()
                        .and_then(|h| h.get("command"))
                        .and_then(|p| p.value())
                        .and_then(|n| n.as_string_lit())
                        .and_then(|s| s.decoded_value().ok())
                        .is_some_and(|command| is_gemini_hook_command(&command, event))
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
