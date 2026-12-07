//! Grok Build (xAI's `grok` CLI): the `[mcp_servers.axle]` bridge in `~/.grok/config.toml`,
//! Axle's command hooks in `~/.grok/hooks/axle.json`, and the instructions block in
//! `~/.grok/rules/axle.md`.
//!
//! Why these files and not a `grok plugin install` (Grok Build docs, checked 2026-12-06
//! against grok 1.0.45):
//! - Global hook files under `~/.grok/hooks/*.json` are always trusted, take Claude Code's
//!   hook schema, and need no `grok` binary at install time. A plugin's hooks are the same
//!   hooks, behind an install registry Axle's manifest cannot record or restore.
//! - Grok merges MCP servers from `config.toml`, `~/.claude.json`, `~/.cursor/mcp.json` and
//!   plugin `.mcp.json` files, in that priority order, by name. Only a `config.toml` entry is
//!   sure to win over the `axle` server Claude Code's or Cursor's install wrote.
//! - Grok never shows SessionStart output to the model, so the instructions are a global
//!   rules file (`~/.grok/rules/*.md` loads in every project, trusted or not).

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstArray, CstInputValue, CstNode, CstObject};
use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table};

use super::claude_code::{read, shell_word};
use super::jsonc::{self, object, string};
use super::mcp_only::{created, entry, mine};
use super::{
    EditError, EntryKind, FileEdit, Harness, INSTRUCTIONS, Manifest, ManifestEntry, Plan,
    remove_block, upsert_block,
};

const MCP_KEY: &str = "mcp_servers.axle";
const HOOKS_KEY: &str = "hooks";
const BRIDGE_ARGS: [&str; 3] = ["bridge", "--harness", "grok"];
/// Grok's event names and the `axl hook` argument for each. SessionStart only registers the
/// session (Grok drops its output); PostToolUse delivers mail during a turn; Stop delivers
/// urgent mail at the turn's end and asks for the monitor when none is running.
const EVENTS: [(&str, &str); 3] = [
    ("SessionStart", "session-start"),
    ("PostToolUse", "post-tool-use"),
    ("Stop", "stop"),
];
/// Grok kills a hook after this many seconds; `axl hook` gives up after 5 s on its own.
const HOOK_TIMEOUT: u64 = 10;

/// What Grok agents need beyond the shared instructions: how the idle wake works.
pub const MONITOR_NOTE: &str = "- Grok: Axle wakes an idle Grok session through a persistent monitor. When Axle's Stop hook asks you to start one, call the `monitor` tool with the exact command it gives, `persistent: true` and the description `axl watch`, then end your turn. Each line the monitor prints means Axle has something for this session: read it with `fetch_inbox`. Run only one; it lasts for the whole session.";

/// `~/.grok`.
pub fn home_dir(home: &Path) -> PathBuf {
    home.join(".grok")
}

pub fn config_path(home: &Path) -> PathBuf {
    home_dir(home).join("config.toml")
}

pub fn hooks_path(home: &Path) -> PathBuf {
    home_dir(home).join("hooks").join("axle.json")
}

pub fn rules_path(home: &Path) -> PathBuf {
    home_dir(home).join("rules").join("axle.md")
}

/// The rules file's block: the shared instructions plus [`MONITOR_NOTE`].
fn rules_body() -> String {
    format!("{}\n{MONITOR_NOTE}\n", INSTRUCTIONS.trim_end())
}

fn hook_command(axl: &str, arg: &str) -> String {
    format!("{} hook {arg} --harness grok", shell_word(axl))
}

fn handler_value(axl: &str, arg: &str) -> Value {
    json!({"type": "command", "command": hook_command(axl, arg), "timeout": HOOK_TIMEOUT})
}

fn toml_string(s: &str) -> String {
    toml_edit::Value::from(s).to_string().trim().to_string()
}

fn mcp_snippet(axl: &str) -> String {
    format!(
        "[mcp_servers.axle]\ncommand = {}\nargs = [\"bridge\", \"--harness\", \"grok\"]\n",
        toml_string(axl)
    )
}

fn hooks_snippet(axl: &str) -> String {
    let mut hooks = serde_json::Map::new();
    for (event, arg) in EVENTS {
        hooks.insert(
            event.into(),
            json!([{ "hooks": [handler_value(axl, arg)] }]),
        );
    }
    serde_json::to_string_pretty(&json!({ "hooks": hooks })).unwrap() + "\n"
}

/// Whether `command` is Axle's Grok hook for `arg` (`session-start`, `post-tool-use`,
/// `stop`): `<path>/axl hook <arg> --harness grok`, the program possibly quoted. Strict on
/// purpose: Grok also runs Claude Code's and Cursor's hook files, whose Axle commands carry
/// another `--harness` (or none) and are not this harness's.
pub fn is_grok_hook_command(command: &str, arg: &str) -> bool {
    let suffix = format!(" hook {arg} --harness grok");
    command.trim().strip_suffix(&suffix).is_some_and(|program| {
        let program = program.trim().trim_matches(['\'', '"']);
        Path::new(program).file_name().and_then(|n| n.to_str()) == Some("axl")
    })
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
    plan_config(home, &axl, manifest, &mut plan, &mut entries, &mut adopted)?;
    plan_hooks(home, &axl, manifest, &mut plan, &mut entries, &mut adopted)?;
    plan_rules(home, &mut plan, &mut entries)?;
    Ok((plan, entries, adopted))
}

fn known(manifest: &Manifest, file: &Path, key: &str) -> bool {
    manifest
        .entries
        .iter()
        .any(|e| e.harness == Harness::Grok && e.file == file && e.key == key)
}

fn manual(file: &Path, reason: impl Into<String>, snippet: impl Into<String>) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.into(),
    }
}

// ------------------------------------------------------------------ config.toml

fn bridge_args() -> Array {
    let mut a = Array::new();
    for s in BRIDGE_ARGS {
        a.push(s);
    }
    a
}

fn mcp_table(axl: &str) -> Table {
    let mut t = Table::new();
    t.insert("command", toml_edit::value(axl));
    t.insert("args", toml_edit::value(bridge_args()));
    t
}

fn mcp_inline(axl: &str) -> InlineTable {
    let mut t = InlineTable::new();
    t.insert("command", toml_edit::Value::from(axl));
    t.insert("args", toml_edit::Value::Array(bridge_args()));
    t
}

/// `item` as JSON, for the manifest's record of what was replaced.
fn item_json(item: &Item) -> Value {
    let mut doc = DocumentMut::new();
    doc.insert("x", item.clone());
    toml::from_str::<Value>(&doc.to_string())
        .ok()
        .and_then(|v| v.get("x").cloned())
        .unwrap_or(Value::Null)
}

/// A recorded JSON value back as a TOML table item (`None` when it cannot be one).
fn json_item(value: &Value) -> Option<Item> {
    let mut wrap = toml::Table::new();
    wrap.insert("x".into(), toml::Value::try_from(value).ok()?);
    let doc: DocumentMut = toml::to_string(&wrap).ok()?.parse().ok()?;
    doc.as_table().get("x").cloned()
}

fn plan_config(
    home: &Path,
    axl: &str,
    manifest: &Manifest,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
    adopted: &mut Vec<String>,
) -> Result<(), EditError> {
    let file = config_path(home);
    let before = read(&file)?;
    let snippet = mcp_snippet(axl);
    let mut doc: DocumentMut =
        before
            .as_deref()
            .unwrap_or("")
            .parse()
            .map_err(|e: toml_edit::TomlError| {
                manual(
                    &file,
                    format!("it is not valid TOML ({e}); axl will not rewrite it"),
                    &snippet,
                )
            })?;
    let desired = json!({"command": axl, "args": BRIDGE_ARGS});
    let existing: Option<Value> = match doc.get("mcp_servers") {
        None => None,
        Some(Item::Table(t)) => t.get("axle").map(item_json),
        Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
            t.get("axle").map(|v| item_json(&Item::Value(v.clone())))
        }
        Some(_) => return Err(manual(&file, "`mcp_servers` is not a table", &snippet)),
    };
    if existing.as_ref() != Some(&desired) {
        match doc.get_mut("mcp_servers") {
            None => {
                let mut servers = Table::new();
                servers.set_implicit(true);
                servers.insert("axle", Item::Table(mcp_table(axl)));
                doc.insert("mcp_servers", Item::Table(servers));
            }
            Some(Item::Table(t)) => {
                t.insert("axle", Item::Table(mcp_table(axl)));
            }
            Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
                t.insert("axle", toml_edit::Value::InlineTable(mcp_inline(axl)));
            }
            Some(_) => unreachable!("shape checked above"),
        }
    }
    match existing {
        Some(current) if current != desired => {
            if !known(manifest, &file, MCP_KEY) {
                adopted.push(format!("{MCP_KEY} in {}", file.display()));
            }
            entries.push(entry(
                Harness::Grok,
                &file,
                EntryKind::Adopted,
                MCP_KEY,
                Some(current),
            ));
        }
        _ => entries.push(entry(Harness::Grok, &file, EntryKind::Added, MCP_KEY, None)),
    }
    if before.is_none() {
        entries.push(entry(
            Harness::Grok,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(doc.to_string()),
    });
    Ok(())
}

/// Takes `mcp_servers.axle` out (or puts back what install adopted), and `mcp_servers`
/// itself when that leaves it empty and install is the one that wrote it.
fn uninstall_mcp(doc: &mut DocumentMut, recorded: &ManifestEntry) {
    let restore = (recorded.kind == EntryKind::Adopted)
        .then(|| recorded.original.as_ref().and_then(json_item))
        .flatten();
    let empty = match doc.get_mut("mcp_servers") {
        Some(Item::Table(t)) => {
            match restore {
                Some(item) => {
                    t.insert("axle", item);
                }
                None => {
                    t.remove("axle");
                }
            }
            t.is_empty() && t.is_implicit()
        }
        Some(Item::Value(toml_edit::Value::InlineTable(t))) => {
            match restore.and_then(|item| item.into_value().ok()) {
                Some(value) => {
                    t.insert("axle", value);
                }
                None => {
                    t.remove("axle");
                }
            }
            false
        }
        _ => false,
    };
    if empty {
        doc.remove("mcp_servers");
    }
}

// ------------------------------------------------------------------ hooks/axle.json

/// Axle's handler for `arg` among `groups` (Grok's `{matcher?, hooks: [handler]}` groups):
/// the group's `hooks` array and the handler node.
fn find_handler(groups: &CstArray, arg: &str) -> Option<(CstArray, CstNode)> {
    for group in groups.elements() {
        let Some(handlers) = group
            .as_object()
            .and_then(|g| g.get("hooks"))
            .and_then(|p| p.value())
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for handler in handlers.elements() {
            let command = handler
                .as_object()
                .and_then(|h| h.get("command"))
                .and_then(|p| p.value())
                .and_then(|v| v.as_string_lit())
                .and_then(|s| s.decoded_value().ok());
            if command.is_some_and(|c| is_grok_hook_command(&c, arg)) {
                return Some((handlers, handler));
            }
        }
    }
    None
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
    let snippet = hooks_snippet(axl);
    let (root, obj) = jsonc::parse_object(&file, before.as_deref().unwrap_or(""), &snippet)?;
    if obj
        .get(HOOKS_KEY)
        .is_some_and(|prop| prop.value().and_then(|v| v.as_object()).is_none())
    {
        return Err(manual(&file, "`hooks` is not an object", &snippet));
    }
    let created_hooks = obj.get(HOOKS_KEY).is_none();
    let hooks = obj
        .object_value_or_create(HOOKS_KEY)
        .expect("validated object");
    for (event, arg) in EVENTS {
        let key = format!("hooks.{event}");
        let groups = hooks
            .array_value_or_create(event)
            .ok_or_else(|| manual(&file, format!("`{key}` is not an array"), &snippet))?;
        let desired = handler_value(axl, arg);
        match find_handler(&groups, arg) {
            Some((_, handler)) => {
                let node = handler.as_object().expect("matched handler object");
                let current = node.to_serde_value().unwrap_or(Value::Null);
                if current != desired {
                    set_object(&node, &desired);
                    if !known(manifest, &file, &key) {
                        adopted.push(format!("{key} in {}", file.display()));
                    }
                    entries.push(entry(
                        Harness::Grok,
                        &file,
                        EntryKind::Adopted,
                        &key,
                        Some(current),
                    ));
                } else {
                    entries.push(entry(Harness::Grok, &file, EntryKind::Added, &key, None));
                }
            }
            None => {
                groups.append(object(vec![(
                    "hooks",
                    CstInputValue::Array(vec![from_value(&desired)]),
                )]));
                entries.push(entry(Harness::Grok, &file, EntryKind::Added, &key, None));
            }
        }
    }
    if created_hooks {
        entries.push(entry(
            Harness::Grok,
            &file,
            EntryKind::Added,
            HOOKS_KEY,
            None,
        ));
    }
    if before.is_none() {
        entries.push(entry(
            Harness::Grok,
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

fn uninstall_hooks(file: &Path, obj: &CstObject, mine: &[&ManifestEntry]) -> Result<(), EditError> {
    let Some(hooks_prop) = obj.get(HOOKS_KEY) else {
        return Ok(());
    };
    let hooks = hooks_prop
        .value()
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            manual(
                file,
                "`hooks` is not an object",
                "remove Axle's `axl hook … --harness grok` handlers by hand",
            )
        })?;
    for (event, arg) in EVENTS {
        let key = format!("hooks.{event}");
        let Some(recorded) = mine.iter().find(|e| e.file == file && e.key == key) else {
            continue;
        };
        let Some(groups_prop) = hooks.get(event) else {
            continue;
        };
        let groups = groups_prop
            .value()
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                manual(
                    file,
                    format!("`{key}` is not an array"),
                    format!("remove Axle's hook from `{key}` by hand"),
                )
            })?;
        let Some((handlers, handler)) = find_handler(&groups, arg) else {
            continue;
        };
        match recorded.kind {
            EntryKind::Adopted => {
                if let (Some(original), Some(node)) = (&recorded.original, handler.as_object()) {
                    set_object(&node, original);
                }
            }
            EntryKind::Added => {
                handler.remove();
                if handlers.elements().is_empty() {
                    // The group held only Axle's handler: it goes too.
                    for group in groups.elements() {
                        let empty = group
                            .as_object()
                            .and_then(|g| g.get("hooks"))
                            .and_then(|p| p.value())
                            .and_then(|v| v.as_array())
                            .is_some_and(|a| a.elements().is_empty());
                        if empty {
                            group.remove();
                        }
                    }
                }
            }
            _ => {}
        }
        if groups.elements().is_empty() {
            groups_prop.remove();
        }
    }
    if mine
        .iter()
        .any(|e| e.file == file && e.key == HOOKS_KEY && e.kind == EntryKind::Added)
        && hooks.properties().is_empty()
    {
        hooks_prop.remove();
    }
    Ok(())
}

/// Makes the JSON object `node` equal to `value` (an object), keeping its place.
fn set_object(node: &CstObject, value: &Value) {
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

fn from_value(value: &Value) -> CstInputValue {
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

// ------------------------------------------------------------------ rules/axle.md

fn plan_rules(
    home: &Path,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
) -> Result<(), EditError> {
    let file = rules_path(home);
    let before = read(&file)?;
    let body = rules_body();
    let after = upsert_block(before.as_deref().unwrap_or(""), &body)
        .map_err(|e| manual(&file, e.describe(&file), body.clone()))?;
    if before.is_none() {
        entries.push(entry(
            Harness::Grok,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    entries.push(entry(Harness::Grok, &file, EntryKind::Block, "block", None));
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });
    Ok(())
}

// ------------------------------------------------------------------ uninstall

pub fn plan_uninstall(home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Grok);
    let mut plan = Plan::default();

    let config = config_path(home);
    if let Some(recorded) = mine.iter().find(|e| e.file == config && e.key == MCP_KEY)
        && let Some(before) = read(&config)?
    {
        let mut doc: DocumentMut = before.parse().map_err(|e: toml_edit::TomlError| {
            manual(
                &config,
                format!("it is not valid TOML ({e}); axl will not rewrite it"),
                "remove `[mcp_servers.axle]` by hand",
            )
        })?;
        uninstall_mcp(&mut doc, recorded);
        let after = doc.to_string();
        let gone = created(&mine, &config) && after.trim().is_empty();
        plan.edits.push(FileEdit {
            path: config,
            before: Some(before),
            after: (!gone).then_some(after),
        });
    }

    let hooks = hooks_path(home);
    if mine
        .iter()
        .any(|e| e.file == hooks && e.key.starts_with("hooks"))
        && let Some(before) = read(&hooks)?
    {
        let (root, obj) = jsonc::parse_object(&hooks, &before, "")?;
        uninstall_hooks(&hooks, &obj, &mine)?;
        let gone = created(&mine, &hooks) && obj.properties().is_empty();
        plan.edits.push(FileEdit {
            path: hooks,
            before: Some(before),
            after: (!gone).then(|| root.to_string()),
        });
    }

    let rules = rules_path(home);
    if mine.iter().any(|e| e.file == rules && e.key == "block")
        && let Some(before) = read(&rules)?
    {
        let after = remove_block(&before).map_err(|e| {
            manual(
                &rules,
                e.describe(&rules),
                "remove the `# >>> axle >>>` block by hand",
            )
        })?;
        let gone = created(&mine, &rules) && after.trim().is_empty();
        plan.edits.push(FileEdit {
            path: rules,
            before: Some(before),
            after: (!gone).then_some(after),
        });
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_is_strict() {
        assert!(is_grok_hook_command(
            "/opt/axl/bin/axl hook stop --harness grok",
            "stop"
        ));
        assert!(is_grok_hook_command(
            "'/Users/a b/axl' hook session-start --harness grok",
            "session-start"
        ));
        assert!(is_grok_hook_command(
            "axl hook post-tool-use --harness grok",
            "post-tool-use"
        ));
        // Another event, another harness, no harness, or another program: not Grok's.
        assert!(!is_grok_hook_command(
            "axl hook stop --harness grok",
            "session-start"
        ));
        assert!(!is_grok_hook_command(
            "axl hook stop --harness cursor",
            "stop"
        ));
        assert!(!is_grok_hook_command("axl hook stop", "stop"));
        assert!(!is_grok_hook_command(
            "/bin/notaxl hook stop --harness grok",
            "stop"
        ));
        assert!(!is_grok_hook_command(
            "axl hook stop --harness grok && rm x",
            "stop"
        ));
    }
}
