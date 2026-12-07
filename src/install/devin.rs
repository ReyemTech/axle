//! Devin CLI (Cognition's local `devin`): the `axle` MCP bridge in
//! `~/.config/devin/mcp_config.json`, Axle's command hooks under the `hooks` key of
//! `~/.config/devin/config.json`, and the instructions block in `~/.config/devin/AGENTS.md`.
//!
//! What Devin documents (docs.devin.ai CLI hooks overview and lifecycle hooks, MCP
//! configuration, config file and rules; checked 2026-12-06 against 3000.15):
//! - User-level hooks live only under the `hooks` key of `~/.config/devin/config.json`
//!   (a standalone `hooks.v1.json` is project-level). The schema is Claude Code's:
//!   `{"<Event>": [{"matcher"?, "hooks": [{"type": "command", "command", "timeout"?}]}]}`.
//! - Every payload carries a stable `session_id`; `DEVIN_PROJECT_DIR` is set for hooks.
//!   Output is Claude Code's too: `hookSpecificOutput.additionalContext` for
//!   SessionStart, UserPromptSubmit and PostToolUse, and `{"decision": "block", "reason"}`
//!   for Stop, which keeps the turn going.
//! - MCP servers moved to the dedicated `mcp_config.json` files in 3000.3
//!   (`mcpServers.<name>.command/args`); older entries in `config.json` are migrated on start.
//! - `~/.config/devin/AGENTS.md` is a global, always-on rules file.
//! - By default Devin also loads hooks from Claude Code's settings files
//!   (`read_config_from.claude`); Axle's Claude Code hook stays silent under Devin.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstArray, CstInputValue, CstNode, CstObject};
use serde_json::{Value, json};

use super::claude_code::{read, shell_word};
use super::jsonc::{self, object};
use super::mcp_json::{self, from_value, set_object};
use super::mcp_only::{created, entry, mine};
use super::{
    EditError, EntryKind, FileEdit, Harness, INSTRUCTIONS, Manifest, ManifestEntry, Plan,
    remove_block, upsert_block,
};

const HOOKS_KEY: &str = "hooks";
/// Devin's events and the `axl hook` argument for each: SessionStart registers the session
/// (its context reaches the first turn), UserPromptSubmit and PostToolUse deliver mail
/// during a turn, and Stop blocks a turn's end once for urgent mail.
const EVENTS: [(&str, &str); 4] = [
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "user-prompt-submit"),
    ("PostToolUse", "post-tool-use"),
    ("Stop", "stop"),
];
/// Devin stops waiting for a hook after this many seconds; `axl hook` gives up after 5 s.
const HOOK_TIMEOUT: u64 = 10;

/// What Devin agents need beyond the shared instructions: how mail reaches them.
pub const DELIVERY_NOTE: &str = "- Devin: Axle cannot wake an idle Devin session. New mail is added to your context during a turn and when the user submits a prompt; when you wait for another agent, check with `fetch_inbox`.";

/// `~/.config/devin`.
pub fn home_dir(home: &Path) -> PathBuf {
    home.join(".config").join("devin")
}

pub fn mcp_path(home: &Path) -> PathBuf {
    home_dir(home).join("mcp_config.json")
}

pub fn config_path(home: &Path) -> PathBuf {
    home_dir(home).join("config.json")
}

pub fn rules_path(home: &Path) -> PathBuf {
    home_dir(home).join("AGENTS.md")
}

fn rules_body() -> String {
    format!("{}\n{DELIVERY_NOTE}\n", INSTRUCTIONS.trim_end())
}

fn hook_command(axl: &str, arg: &str) -> String {
    format!("{} hook {arg} --harness devin", shell_word(axl))
}

fn handler_value(axl: &str, arg: &str) -> Value {
    json!({"type": "command", "command": hook_command(axl, arg), "timeout": HOOK_TIMEOUT})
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

/// Whether `command` is Axle's Devin hook for `arg`: `<path>/axl hook <arg> --harness
/// devin`, the program possibly quoted. Strict on purpose: Devin also loads Claude Code's
/// hook files, whose Axle commands carry another `--harness` (or none).
pub fn is_devin_hook_command(command: &str, arg: &str) -> bool {
    let suffix = format!(" hook {arg} --harness devin");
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
    mcp_json::plan_install(
        Harness::Devin,
        &mcp_path(home),
        &axl,
        manifest,
        &mut plan,
        &mut entries,
        &mut adopted,
    )?;
    plan_hooks(home, &axl, manifest, &mut plan, &mut entries, &mut adopted)?;
    plan_rules(home, &mut plan, &mut entries)?;
    Ok((plan, entries, adopted))
}

fn known(manifest: &Manifest, file: &Path, key: &str) -> bool {
    manifest
        .entries
        .iter()
        .any(|e| e.harness == Harness::Devin && e.file == file && e.key == key)
}

fn manual(file: &Path, reason: impl Into<String>, snippet: impl Into<String>) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.into(),
    }
}

// ------------------------------------------------------------------ config.json hooks

/// Axle's handler for `arg` among `groups` (`{matcher?, hooks: [handler]}` groups): the
/// group's `hooks` array and the handler node.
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
            if command.is_some_and(|c| is_devin_hook_command(&c, arg)) {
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
    let file = config_path(home);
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
                        Harness::Devin,
                        &file,
                        EntryKind::Adopted,
                        &key,
                        Some(current),
                    ));
                } else {
                    entries.push(entry(Harness::Devin, &file, EntryKind::Added, &key, None));
                }
            }
            None => {
                groups.append(object(vec![(
                    "hooks",
                    CstInputValue::Array(vec![from_value(&desired)]),
                )]));
                entries.push(entry(Harness::Devin, &file, EntryKind::Added, &key, None));
            }
        }
    }
    if created_hooks {
        entries.push(entry(
            Harness::Devin,
            &file,
            EntryKind::Added,
            HOOKS_KEY,
            None,
        ));
    }
    if before.is_none() {
        entries.push(entry(
            Harness::Devin,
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
                "remove Axle's `axl hook … --harness devin` handlers by hand",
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

// ------------------------------------------------------------------ AGENTS.md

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
            Harness::Devin,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    entries.push(entry(
        Harness::Devin,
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

// ------------------------------------------------------------------ uninstall

pub fn plan_uninstall(home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Devin);
    let mut plan = Plan::default();

    mcp_json::plan_uninstall(&mine, &mcp_path(home), &mut plan)?;

    let config = config_path(home);
    if mine
        .iter()
        .any(|e| e.file == config && e.key.starts_with("hooks"))
        && let Some(before) = read(&config)?
    {
        let (root, obj) = jsonc::parse_object(&config, &before, "")?;
        uninstall_hooks(&config, &obj, &mine)?;
        let gone = created(&mine, &config) && obj.properties().is_empty();
        plan.edits.push(FileEdit {
            path: config,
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
        assert!(is_devin_hook_command(
            "/opt/axl/bin/axl hook stop --harness devin",
            "stop"
        ));
        assert!(is_devin_hook_command(
            "'/Users/a b/axl' hook post-tool-use --harness devin",
            "post-tool-use"
        ));
        assert!(!is_devin_hook_command(
            "axl hook stop --harness devin",
            "session-start"
        ));
        assert!(!is_devin_hook_command(
            "axl hook stop --harness kiro",
            "stop"
        ));
        assert!(!is_devin_hook_command("axl hook stop", "stop"));
        assert!(!is_devin_hook_command(
            "/bin/notaxl hook stop --harness devin",
            "stop"
        ));
        assert!(!is_devin_hook_command(
            "axl hook stop --harness devin && rm x",
            "stop"
        ));
    }
}
