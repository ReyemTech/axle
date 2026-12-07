//! The `mcpServers.axle` entry in a JSON MCP config file (`{"mcpServers": {"axle": {…}}}`),
//! shared by the harness editors whose MCP file has that shape and is edited in place:
//! comments and every other server survive, an `axle` entry that differs is adopted (and put
//! back at uninstall), and an `mcpServers` object install created goes again when it ends up
//! empty.

use std::path::Path;

use jsonc_parser::cst::{CstInputValue, CstObject};
use serde_json::Value;

use super::claude_code::read;
use super::jsonc::{self, string, strings};
use super::mcp_only::{created, entry};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

pub const SERVERS: &str = "mcpServers";
pub const KEY: &str = "mcpServers.axle";

/// `{"command": axl, "args": ["bridge", "--harness", harness]}`.
pub fn server(axl: &str, harness: &str) -> CstInputValue {
    jsonc::object(vec![
        ("command", string(axl)),
        ("args", strings(&["bridge", "--harness", harness])),
    ])
}

/// What to add by hand when the file cannot be edited.
pub fn snippet(axl: &str, harness: &str) -> String {
    let v = serde_json::json!({"mcpServers": {"axle": jsonc::to_value(&server(axl, harness))}});
    serde_json::to_string_pretty(&v).unwrap() + "\n"
}

fn manual(file: &Path, reason: &str, snippet: &str) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.into(),
    }
}

/// Plans `mcpServers.axle` = `axl bridge --harness <name>` in `file`.
pub fn plan_install(
    h: Harness,
    file: &Path,
    axl: &str,
    manifest: &Manifest,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
    adopted: &mut Vec<String>,
) -> Result<(), EditError> {
    let before = read(file)?;
    let snippet = snippet(axl, h.name());
    let (root, obj) = jsonc::parse_object(file, before.as_deref().unwrap_or(""), &snippet)?;
    if obj
        .get(SERVERS)
        .is_some_and(|prop| prop.value().and_then(|v| v.as_object()).is_none())
    {
        return Err(manual(file, "`mcpServers` is not an object", &snippet));
    }
    let created_servers = obj.get(SERVERS).is_none();
    let servers = obj
        .object_value_or_create(SERVERS)
        .expect("validated object");
    let desired = server(axl, h.name());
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
        entries.push(entry(h, file, EntryKind::Added, SERVERS, None));
    }
    if before.is_none() {
        entries.push(entry(h, file, EntryKind::CreatedFile, "file", None));
    }
    plan.edits.push(FileEdit {
        path: file.to_path_buf(),
        before,
        after: Some(root.to_string()),
    });
    Ok(())
}

/// Plans taking `mcpServers.axle` out of `file` (or putting back what install adopted),
/// when the manifest recorded it there.
pub fn plan_uninstall(
    mine: &[&ManifestEntry],
    file: &Path,
    plan: &mut Plan,
) -> Result<(), EditError> {
    let Some(recorded) = mine.iter().find(|e| e.file == file && e.key == KEY) else {
        return Ok(());
    };
    let Some(before) = read(file)? else {
        return Ok(());
    };
    let (root, obj) = jsonc::parse_object(file, &before, "")?;
    restore(file, &obj, recorded, mine)?;
    let gone = created(mine, file) && obj.properties().is_empty();
    plan.edits.push(FileEdit {
        path: file.to_path_buf(),
        before: Some(before),
        after: (!gone).then(|| root.to_string()),
    });
    Ok(())
}

fn restore(
    file: &Path,
    obj: &CstObject,
    recorded: &ManifestEntry,
    mine: &[&ManifestEntry],
) -> Result<(), EditError> {
    let Some(servers_prop) = obj.get(SERVERS) else {
        return Ok(());
    };
    let servers = servers_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            manual(
                file,
                "`mcpServers` is not an object",
                "restore `mcpServers.axle` by hand",
            )
        })?;
    if let Some(axle) = servers.get("axle") {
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
    if servers.properties().is_empty()
        && mine
            .iter()
            .any(|e| e.file == file && e.key == SERVERS && e.kind == EntryKind::Added)
    {
        servers_prop.remove();
    }
    Ok(())
}

/// A JSON value as a CST input.
pub fn from_value(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(b) => CstInputValue::Bool(*b),
        Value::Number(n) => CstInputValue::Number(n.to_string()),
        Value::String(s) => string(s),
        Value::Array(values) => CstInputValue::Array(values.iter().map(from_value).collect()),
        Value::Object(values) => CstInputValue::Object(
            values
                .iter()
                .map(|(k, v)| (k.clone(), from_value(v)))
                .collect(),
        ),
    }
}

/// Makes the JSON object `node` equal to `value` (an object), keeping its place.
pub fn set_object(node: &CstObject, value: &Value) {
    let Some(value) = value.as_object() else {
        return;
    };
    for prop in node.properties() {
        if prop
            .decoded_name()
            .is_some_and(|name| !value.contains_key(&name))
        {
            prop.remove();
        }
    }
    for (key, v) in value {
        match node.get(key) {
            Some(prop) => prop.set_value(from_value(v)),
            None => {
                node.append(key, from_value(v));
            }
        }
    }
}
