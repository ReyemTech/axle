//! Cursor's user-level MCP server and command hooks, plus its Axle rule block.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstArray, CstInputValue, CstNode, CstObject};
use serde_json::Value;

use super::claude_code::{read, shell_word};
use super::jsonc::{self, object, string, strings};
use super::mcp_only::{created, entry, mine};
use super::{
    EditError, EntryKind, FileEdit, Harness, INSTRUCTIONS, Manifest, ManifestEntry, Plan,
    remove_block, upsert_block,
};
use crate::hook::Event;

const MCP_KEY: &str = "mcpServers.axle";
const HOOKS_KEY: &str = "hooks";
const HOOK_EVENTS: [&str; 3] = ["sessionStart", "stop", "sessionEnd"];
const RULE_FRONTMATTER: &str =
    "---\ndescription: Axle agent instructions\nalwaysApply: true\n---\n";

pub fn mcp_path(home: &Path) -> PathBuf {
    home.join(".cursor/mcp.json")
}

pub fn hooks_path(home: &Path) -> PathBuf {
    home.join(".cursor/hooks.json")
}

pub fn rules_path(home: &Path) -> PathBuf {
    home.join(".cursor/rules/axle.mdc")
}

fn server(axl: &str) -> CstInputValue {
    object(vec![
        ("command", string(axl)),
        ("args", strings(&["bridge", "--harness", "cursor"])),
    ])
}

fn hook_command(axl: &str, event: &str) -> String {
    format!("{} hook {event} --harness cursor", shell_word(axl))
}

fn hook_value(axl: &str, event: &str) -> CstInputValue {
    let cli_event = match event {
        "sessionStart" => "session-start",
        "sessionEnd" => "session-end",
        other => other,
    };
    let mut props = vec![("command", string(&hook_command(axl, cli_event)))];
    if event == "stop" {
        props.push(("loop_limit", jsonc::number(25)));
    }
    object(props)
}

fn hook_event(event: &str) -> Event {
    match event {
        "sessionStart" => Event::SessionStart,
        "stop" => Event::Stop,
        "sessionEnd" => Event::SessionEnd,
        _ => unreachable!("fixed hook event"),
    }
}

pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let axl = axl.to_string_lossy().into_owned();
    let mut plan = Plan::default();
    let mut entries = Vec::new();
    let mut adopted = Vec::new();

    let file = mcp_path(home);
    let before = read(&file)?;
    let snippet = format!(
        "{{\n  \"mcpServers\": {{\n    \"axle\": {{\n      \"command\": {},\n      \"args\": [\"bridge\", \"--harness\", \"cursor\"]\n    }}\n  }}\n}}\n",
        serde_json::to_string(&axl).unwrap()
    );
    let (root, obj) = jsonc::parse_object(&file, before.as_deref().unwrap_or(""), &snippet)?;
    if obj
        .get("mcpServers")
        .is_some_and(|prop| prop.value().and_then(|v| v.as_object()).is_none())
    {
        return Err(manual(&file, "`mcpServers` is not an object", &snippet));
    }
    let created_servers = obj.get("mcpServers").is_none();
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
                if !known(manifest, &file, MCP_KEY) {
                    adopted.push(format!("{MCP_KEY} in {}", file.display()));
                }
                entries.push(entry(
                    Harness::Cursor,
                    &file,
                    EntryKind::Adopted,
                    MCP_KEY,
                    Some(current),
                ));
            } else {
                entries.push(entry(
                    Harness::Cursor,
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
                Harness::Cursor,
                &file,
                EntryKind::Added,
                MCP_KEY,
                None,
            ));
        }
    }
    if created_servers {
        entries.push(entry(
            Harness::Cursor,
            &file,
            EntryKind::Added,
            "mcpServers",
            None,
        ));
    }
    if before.is_none() {
        entries.push(entry(
            Harness::Cursor,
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

    plan_hooks(home, &axl, manifest, &mut plan, &mut entries, &mut adopted)?;
    plan_cursor_rules(home, &mut plan, &mut entries)?;
    Ok((plan, entries, adopted))
}

fn plan_hooks(
    home: &Path,
    axl: &str,
    manifest: &Manifest,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
    adopted: &mut Vec<String>,
) -> Result<(), EditError> {
    let file = hooks_path(home);
    let before = read(&file)?;
    let snippet = format!(
        "{{\"version\":1,\"hooks\":{{\"sessionStart\":[{{\"command\":{}}}],\"stop\":[{{\"command\":{}}}],\"sessionEnd\":[{{\"command\":{}}}]}}}}",
        serde_json::to_string(&hook_command(axl, "session-start")).unwrap(),
        serde_json::to_string(&hook_command(axl, "stop")).unwrap(),
        serde_json::to_string(&hook_command(axl, "session-end")).unwrap()
    );
    let (root, obj) = jsonc::parse_object(&file, before.as_deref().unwrap_or(""), &snippet)?;
    match obj.get("version") {
        Some(prop) => {
            let current = prop
                .value()
                .and_then(|value| value.to_serde_value())
                .unwrap_or(Value::Null);
            if current != Value::Number(1.into()) {
                prop.set_value(jsonc::number(1));
                entries.push(entry(
                    Harness::Cursor,
                    &file,
                    EntryKind::Adopted,
                    "version",
                    Some(current),
                ));
                if !known(manifest, &file, "version") {
                    adopted.push(format!("version in {}", file.display()));
                }
            }
        }
        None => {
            obj.append("version", jsonc::number(1));
            entries.push(entry(
                Harness::Cursor,
                &file,
                EntryKind::Added,
                "version",
                None,
            ));
        }
    }
    if obj
        .get("hooks")
        .is_some_and(|prop| prop.value().and_then(|v| v.as_object()).is_none())
    {
        return Err(manual(&file, "`hooks` is not an object", &snippet));
    }
    let created_hooks = obj.get("hooks").is_none();
    let hooks = obj
        .object_value_or_create("hooks")
        .expect("validated object");
    for event in HOOK_EVENTS {
        let key = format!("hooks.{event}");
        let groups = hooks
            .array_value_or_create(event)
            .ok_or_else(|| manual(&file, &format!("`{key}` is not an array"), &snippet))?;
        if let Some(existing) = find_cursor_hook(&groups, hook_event(event)) {
            let hook = existing.as_object().expect("matched hook object");
            let current = hook.to_serde_value().unwrap_or(Value::Null);
            let desired = jsonc::to_value(&hook_value(axl, event));
            let desired_command = hook_command(
                axl,
                match event {
                    "sessionStart" => "session-start",
                    "sessionEnd" => "session-end",
                    other => other,
                },
            );
            if current.get("command").and_then(Value::as_str) != Some(desired_command.as_str())
                || (event == "stop" && current.get("loop_limit") != desired.get("loop_limit"))
            {
                hook.get("command")
                    .expect("matched command")
                    .set_value(string(&desired_command));
                if event == "stop" {
                    match hook.get("loop_limit") {
                        Some(prop) => prop.set_value(jsonc::number(25)),
                        None => {
                            hook.append("loop_limit", jsonc::number(25));
                        }
                    }
                }
                if !known(manifest, &file, &key) {
                    adopted.push(format!("{key} in {}", file.display()));
                }
                entries.push(entry(
                    Harness::Cursor,
                    &file,
                    EntryKind::Adopted,
                    &key,
                    Some(current),
                ));
            } else {
                entries.push(entry(Harness::Cursor, &file, EntryKind::Added, &key, None));
            }
        } else {
            groups.append(hook_value(axl, event));
            entries.push(entry(Harness::Cursor, &file, EntryKind::Added, &key, None));
        }
    }
    if created_hooks {
        entries.push(entry(
            Harness::Cursor,
            &file,
            EntryKind::Added,
            HOOKS_KEY,
            None,
        ));
    }
    if before.is_none() {
        entries.push(entry(
            Harness::Cursor,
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
    Ok(())
}

pub fn plan_uninstall(_home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Cursor);
    let mut plan = Plan::default();
    for file in files_of(&mine, MCP_KEY) {
        let Some(before) = read(&file)? else { continue };
        let (root, obj) = jsonc::parse_object(&file, &before, "")?;
        restore_mcp(&file, &obj, &mine)?;
        let gone = created(&mine, &file) && obj.properties().is_empty();
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: (!gone).then(|| root.to_string()),
        });
    }
    let mut hook_files = Vec::new();
    for event in HOOK_EVENTS {
        for file in files_of(&mine, &format!("hooks.{event}")) {
            if !hook_files.contains(&file) {
                hook_files.push(file);
            }
        }
    }
    for file in hook_files {
        let Some(before) = read(&file)? else { continue };
        let (root, obj) = jsonc::parse_object(&file, &before, "")?;
        uninstall_hooks(&file, &obj, &mine)?;
        let gone = created(&mine, &file) && obj.properties().is_empty();
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: (!gone).then(|| root.to_string()),
        });
    }
    for file in files_of(&mine, "block") {
        let Some(before) = read(&file)? else { continue };
        let after = remove_block(&before).map_err(|error| EditError::NeedsManual {
            file: file.clone(),
            reason: error.describe(&file),
            snippet: "remove the `# >>> axle >>>` block by hand".into(),
        })?;
        let after = if created(&mine, &file)
            && (after.trim() == RULE_FRONTMATTER.trim() || after.trim().is_empty())
        {
            None
        } else {
            Some(after)
        };
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after,
        });
    }
    Ok(plan)
}

fn plan_cursor_rules(
    home: &Path,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
) -> Result<(), EditError> {
    let file = rules_path(home);
    let before = read(&file)?;
    let seed = before.as_deref().unwrap_or(RULE_FRONTMATTER);
    let after = upsert_block(seed, INSTRUCTIONS).map_err(|error| EditError::NeedsManual {
        file: file.clone(),
        reason: error.describe(&file),
        snippet: INSTRUCTIONS.to_string(),
    })?;
    if before.is_none() {
        entries.push(entry(
            Harness::Cursor,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    entries.push(entry(
        Harness::Cursor,
        &file,
        EntryKind::Block,
        "block",
        None,
    ));
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });
    Ok(())
}

fn find_cursor_hook(groups: &CstArray, event: Event) -> Option<CstNode> {
    for hook in groups.elements() {
        let Some(obj) = hook.as_object() else {
            continue;
        };
        let Some(command) = obj
            .get("command")
            .and_then(|prop| prop.value())
            .and_then(|value| value.as_string_lit())
            .and_then(|value| value.decoded_value().ok())
        else {
            continue;
        };
        if is_cursor_hook_command(&command, event) {
            return Some(hook.clone());
        }
    }
    None
}

fn is_cursor_hook_command(command: &str, event: Event) -> bool {
    let event = match event {
        Event::SessionStart => "session-start",
        Event::Stop => "stop",
        Event::SessionEnd => "session-end",
        _ => return false,
    };
    let suffix = format!(" hook {event} --harness cursor");
    command.strip_suffix(&suffix).is_some_and(|program| {
        let program = program.trim_matches(['\'', '"']);
        Path::new(program)
            .file_name()
            .and_then(|name| name.to_str())
            == Some("axl")
    })
}

fn uninstall_hooks(file: &Path, obj: &CstObject, mine: &[&ManifestEntry]) -> Result<(), EditError> {
    let Some(hooks_prop) = obj.get("hooks") else {
        return Ok(());
    };
    let hooks = hooks_prop.value().and_then(|value| value.as_object()).ok_or_else(|| EditError::NeedsManual {
        file: file.to_path_buf(), reason: "`hooks` is not an object".into(), snippet: "remove Axle's entries from `hooks.sessionStart`, `hooks.stop` and `hooks.sessionEnd`".into(),
    })?;
    for event in HOOK_EVENTS {
        let key = format!("hooks.{event}");
        let Some(entry) = mine
            .iter()
            .find(|entry| entry.file == file && entry.key == key)
        else {
            continue;
        };
        let Some(groups_prop) = hooks.get(event) else {
            continue;
        };
        let groups = groups_prop
            .value()
            .and_then(|value| value.as_array())
            .ok_or_else(|| EditError::NeedsManual {
                file: file.to_path_buf(),
                reason: format!("`{key}` is not an array"),
                snippet: format!("remove Axle's hook from `{key}` by hand"),
            })?;
        let Some(hook) = find_cursor_hook(&groups, hook_event(event)) else {
            continue;
        };
        match entry.kind {
            EntryKind::Adopted => {
                if let Some(original) = &entry.original {
                    restore_hook(&hook, original);
                }
            }
            EntryKind::Added => {
                hook.remove();
            }
            _ => {}
        }
        if groups.elements().is_empty() {
            groups_prop.remove();
        }
    }
    if mine
        .iter()
        .any(|entry| entry.file == file && entry.key == HOOKS_KEY && entry.kind == EntryKind::Added)
        && hooks.properties().is_empty()
    {
        hooks_prop.remove();
    }
    if let Some(version_entry) = mine
        .iter()
        .find(|entry| entry.file == file && entry.key == "version")
        && let Some(version) = obj.get("version")
    {
        match version_entry.kind {
            EntryKind::Added if hooks.properties().is_empty() => version.remove(),
            EntryKind::Added => {}
            EntryKind::Adopted => {
                if let Some(original) = &version_entry.original {
                    version.set_value(from_value(original));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn restore_hook(node: &CstNode, original: &Value) {
    let Some(hook) = node.as_object() else { return };
    let Some(original) = original.as_object() else {
        return;
    };
    for prop in hook.properties() {
        if prop
            .decoded_name()
            .is_some_and(|name| !original.contains_key(&name))
        {
            prop.remove();
        }
    }
    for (key, value) in original {
        match hook.get(key) {
            Some(prop) => prop.set_value(from_value(value)),
            None => {
                hook.append(key, from_value(value));
            }
        }
    }
}

fn restore_mcp(file: &Path, obj: &CstObject, mine: &[&ManifestEntry]) -> Result<(), EditError> {
    let Some(entry) = mine
        .iter()
        .find(|entry| entry.file == file && entry.key == MCP_KEY)
    else {
        return Ok(());
    };
    let Some(servers_prop) = obj.get("mcpServers") else {
        return Ok(());
    };
    let servers = servers_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| EditError::NeedsManual {
            file: file.to_path_buf(),
            reason: "`mcpServers` is not an object".into(),
            snippet: "restore `mcpServers.axle` by hand".into(),
        })?;
    if let Some(axle) = servers.get("axle") {
        if entry.kind == EntryKind::Adopted {
            if let Some(original) = &entry.original {
                axle.set_value(from_value(original));
            }
        } else if entry.kind == EntryKind::Added {
            axle.remove();
        }
    }
    if servers.properties().is_empty()
        && mine
            .iter()
            .any(|e| e.file == file && e.key == "mcpServers" && e.kind == EntryKind::Added)
    {
        servers_prop.remove();
    }
    Ok(())
}

fn known(manifest: &Manifest, file: &Path, key: &str) -> bool {
    manifest
        .entries
        .iter()
        .any(|entry| entry.harness == Harness::Cursor && entry.file == file && entry.key == key)
}

fn files_of(mine: &[&ManifestEntry], key: &str) -> Vec<PathBuf> {
    mine.iter()
        .filter(|entry| entry.key == key)
        .map(|entry| entry.file.clone())
        .collect()
}

fn manual(file: &Path, reason: &str, snippet: &str) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.into(),
    }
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
