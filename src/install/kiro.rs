//! Kiro CLI (`kiro-cli`, V3): the `axle` MCP bridge in `~/.kiro/settings/mcp.json`, Axle's
//! command hooks in `~/.kiro/hooks/axle.json`, and the instructions as an always-included
//! steering file, `~/.kiro/steering/axle.md`.
//!
//! What Kiro documents (kiro.dev hooks, hook types, hook actions, MCP configuration and the
//! CLI V3 hooks migration guide; checked 2026-12-06 against kiro-cli 3.6):
//! - Standalone hook files are `{"version": "v1", "hooks": [hook…]}`, each hook
//!   `{name, trigger, action: {type: "command", command}, timeout?}` with PascalCase
//!   triggers. Workspace (`.kiro/hooks/`) and global (`~/.kiro/hooks/`, CLI V3 only) files
//!   run alongside each other. The IDE does not load global hooks.
//! - A command hook gets the session context as JSON on stdin (`hook_event_name`, `cwd`,
//!   `session_id`). On exit 0 its stdout, as plain text, is added to the agent's context;
//!   a non-zero exit blocks a prompt submission, so `axl hook` (which always exits 0) is safe.
//! - Kiro IDE and CLI read the same user-level `~/.kiro/settings/mcp.json`
//!   (`mcpServers.<name>.command/args`).
//! - Steering files under `~/.kiro/steering/` with `inclusion: always` load in every
//!   workspace.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstArray, CstNode, CstObject};
use serde_json::{Value, json};

use super::claude_code::{read, shell_word};
use super::jsonc;
use super::mcp_json::{self, from_value, set_object};
use super::mcp_only::{created, entry, mine};
use super::{
    EditError, EntryKind, FileEdit, Harness, INSTRUCTIONS, Manifest, ManifestEntry, Plan,
    remove_block, upsert_block,
};

const HOOKS_KEY: &str = "hooks";
const VERSION: &str = "v1";
/// Kiro's triggers and the `axl hook` argument for each. SessionStart registers the session
/// and its output reaches the model; UserPromptSubmit delivers mail with the next prompt;
/// Stop only marks the turn idle and prints nothing (Kiro gives a turn-end hook no way to
/// hand output to the model in the same turn).
const EVENTS: [(&str, &str); 3] = [
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "user-prompt-submit"),
    ("Stop", "stop"),
];
/// Kiro kills a command hook after this many seconds; `axl hook` gives up after 5 s itself.
const HOOK_TIMEOUT: u64 = 10;
const STEERING_FRONTMATTER: &str = "---\ninclusion: always\n---\n";

/// What Kiro agents need beyond the shared instructions: how mail reaches them.
pub const DELIVERY_NOTE: &str = "- Kiro: Axle cannot wake an idle Kiro session. New mail is added to your context when the user submits a prompt; during long work, check it yourself with `fetch_inbox`.";

/// `~/.kiro`.
pub fn home_dir(home: &Path) -> PathBuf {
    home.join(".kiro")
}

pub fn mcp_path(home: &Path) -> PathBuf {
    home_dir(home).join("settings").join("mcp.json")
}

pub fn hooks_path(home: &Path) -> PathBuf {
    home_dir(home).join("hooks").join("axle.json")
}

pub fn steering_path(home: &Path) -> PathBuf {
    home_dir(home).join("steering").join("axle.md")
}

fn steering_body() -> String {
    format!("{}\n{DELIVERY_NOTE}\n", INSTRUCTIONS.trim_end())
}

fn hook_command(axl: &str, arg: &str) -> String {
    format!("{} hook {arg} --harness kiro", shell_word(axl))
}

fn hook_value(axl: &str, trigger: &str, arg: &str) -> Value {
    json!({
        "name": format!("axle-{arg}"),
        "trigger": trigger,
        "action": {"type": "command", "command": hook_command(axl, arg)},
        "timeout": HOOK_TIMEOUT,
    })
}

fn hooks_snippet(axl: &str) -> String {
    let hooks: Vec<Value> = EVENTS
        .iter()
        .map(|(trigger, arg)| hook_value(axl, trigger, arg))
        .collect();
    serde_json::to_string_pretty(&json!({"version": VERSION, "hooks": hooks})).unwrap() + "\n"
}

/// Whether `command` is Axle's Kiro hook for `arg` (`session-start`, `user-prompt-submit`,
/// `stop`): `<path>/axl hook <arg> --harness kiro`, the program possibly quoted. Strict on
/// purpose, so another harness's Axle hook is never taken for Kiro's.
pub fn is_kiro_hook_command(command: &str, arg: &str) -> bool {
    let suffix = format!(" hook {arg} --harness kiro");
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
        Harness::Kiro,
        &mcp_path(home),
        &axl,
        manifest,
        &mut plan,
        &mut entries,
        &mut adopted,
    )?;
    plan_hooks(home, &axl, manifest, &mut plan, &mut entries, &mut adopted)?;
    plan_steering(home, &mut plan, &mut entries)?;
    Ok((plan, entries, adopted))
}

fn known(manifest: &Manifest, file: &Path, key: &str) -> bool {
    manifest
        .entries
        .iter()
        .any(|e| e.harness == Harness::Kiro && e.file == file && e.key == key)
}

fn manual(file: &Path, reason: impl Into<String>, snippet: impl Into<String>) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.into(),
    }
}

// ------------------------------------------------------------------ hooks/axle.json

/// Axle's hook for `arg` in Kiro's flat `hooks` array.
fn find_hook(hooks: &CstArray, arg: &str) -> Option<CstNode> {
    hooks.elements().into_iter().find(|hook| {
        hook.as_object()
            .and_then(|h| h.get("action"))
            .and_then(|p| p.value())
            .and_then(|v| v.as_object())
            .and_then(|a| a.get("command"))
            .and_then(|p| p.value())
            .and_then(|v| v.as_string_lit())
            .and_then(|s| s.decoded_value().ok())
            .is_some_and(|c| is_kiro_hook_command(&c, arg))
    })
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
    match obj.get("version") {
        Some(prop) => {
            let current = prop
                .value()
                .and_then(|v| v.to_serde_value())
                .unwrap_or(Value::Null);
            if current != json!(VERSION) {
                return Err(manual(
                    &file,
                    format!("its `version` is {current}, not \"{VERSION}\""),
                    &snippet,
                ));
            }
        }
        None => {
            obj.append("version", jsonc::string(VERSION));
            entries.push(entry(
                Harness::Kiro,
                &file,
                EntryKind::Added,
                "version",
                None,
            ));
        }
    }
    if obj
        .get(HOOKS_KEY)
        .is_some_and(|prop| prop.value().and_then(|v| v.as_array()).is_none())
    {
        return Err(manual(&file, "`hooks` is not an array", &snippet));
    }
    let created_hooks = obj.get(HOOKS_KEY).is_none();
    let hooks = obj
        .array_value_or_create(HOOKS_KEY)
        .expect("validated array");
    for (trigger, arg) in EVENTS {
        let key = format!("hooks.{trigger}");
        let desired = hook_value(axl, trigger, arg);
        match find_hook(&hooks, arg) {
            Some(hook) => {
                let node = hook.as_object().expect("matched hook object");
                let current = node.to_serde_value().unwrap_or(Value::Null);
                if current != desired {
                    set_object(&node, &desired);
                    if !known(manifest, &file, &key) {
                        adopted.push(format!("{key} in {}", file.display()));
                    }
                    entries.push(entry(
                        Harness::Kiro,
                        &file,
                        EntryKind::Adopted,
                        &key,
                        Some(current),
                    ));
                } else {
                    entries.push(entry(Harness::Kiro, &file, EntryKind::Added, &key, None));
                }
            }
            None => {
                hooks.append(from_value(&desired));
                entries.push(entry(Harness::Kiro, &file, EntryKind::Added, &key, None));
            }
        }
    }
    if created_hooks {
        entries.push(entry(
            Harness::Kiro,
            &file,
            EntryKind::Added,
            HOOKS_KEY,
            None,
        ));
    }
    if before.is_none() {
        entries.push(entry(
            Harness::Kiro,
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
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            manual(
                file,
                "`hooks` is not an array",
                "remove Axle's `axl hook … --harness kiro` hooks by hand",
            )
        })?;
    for (trigger, arg) in EVENTS {
        let key = format!("hooks.{trigger}");
        let Some(recorded) = mine.iter().find(|e| e.file == file && e.key == key) else {
            continue;
        };
        let Some(hook) = find_hook(&hooks, arg) else {
            continue;
        };
        match recorded.kind {
            EntryKind::Adopted => {
                if let (Some(original), Some(node)) = (&recorded.original, hook.as_object()) {
                    set_object(&node, original);
                }
            }
            EntryKind::Added => hook.remove(),
            _ => {}
        }
    }
    let ours = |key: &str| {
        mine.iter()
            .any(|e| e.file == file && e.key == key && e.kind == EntryKind::Added)
    };
    if hooks.elements().is_empty() && ours(HOOKS_KEY) {
        hooks_prop.remove();
        if ours("version")
            && obj.properties().len() == 1
            && let Some(version) = obj.get("version")
        {
            version.remove();
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ steering/axle.md

fn plan_steering(
    home: &Path,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
) -> Result<(), EditError> {
    let file = steering_path(home);
    let before = read(&file)?;
    let body = steering_body();
    let seed = before.as_deref().unwrap_or(STEERING_FRONTMATTER);
    let after = upsert_block(seed, &body).map_err(|e| manual(&file, e.describe(&file), &body))?;
    if before.is_none() {
        entries.push(entry(
            Harness::Kiro,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    entries.push(entry(Harness::Kiro, &file, EntryKind::Block, "block", None));
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });
    Ok(())
}

// ------------------------------------------------------------------ uninstall

pub fn plan_uninstall(home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Kiro);
    let mut plan = Plan::default();

    mcp_json::plan_uninstall(&mine, &mcp_path(home), &mut plan)?;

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

    let steering = steering_path(home);
    if mine.iter().any(|e| e.file == steering && e.key == "block")
        && let Some(before) = read(&steering)?
    {
        let after = remove_block(&before).map_err(|e| {
            manual(
                &steering,
                e.describe(&steering),
                "remove the `# >>> axle >>>` block by hand",
            )
        })?;
        let gone = created(&mine, &steering)
            && (after.trim().is_empty() || after.trim() == STEERING_FRONTMATTER.trim());
        plan.edits.push(FileEdit {
            path: steering,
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
        assert!(is_kiro_hook_command(
            "/opt/axl/bin/axl hook stop --harness kiro",
            "stop"
        ));
        assert!(is_kiro_hook_command(
            "'/Users/a b/axl' hook user-prompt-submit --harness kiro",
            "user-prompt-submit"
        ));
        assert!(!is_kiro_hook_command(
            "axl hook stop --harness kiro",
            "session-start"
        ));
        assert!(!is_kiro_hook_command(
            "axl hook stop --harness grok",
            "stop"
        ));
        assert!(!is_kiro_hook_command("axl hook stop", "stop"));
        assert!(!is_kiro_hook_command(
            "/bin/notaxl hook stop --harness kiro",
            "stop"
        ));
        assert!(!is_kiro_hook_command(
            "axl hook stop --harness kiro && rm x",
            "stop"
        ));
    }
}
