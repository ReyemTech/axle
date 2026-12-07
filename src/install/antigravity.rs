//! Antigravity (the `agy` CLI and the Antigravity App): the `axle` MCP bridge in
//! `~/.gemini/config/mcp_config.json`, Axle's command hooks as the named `axle` entry of
//! `~/.gemini/config/hooks.json`, and the instructions as an always-on global rule,
//! `~/.gemini/config/rules/axle.md`.
//!
//! What Antigravity documents (Antigravity hooks reference and the Gemini CLI migration
//! guide; checked live 2026-12-06 against agy 1.5.25 and the App 2.38.0):
//! - Global hooks live in `~/.gemini/config/hooks.json` (the CLI does not read hooks from
//!   its `settings.json`). The file maps hook names to definitions:
//!   `{"axle": {"enabled": true, "SessionStart": [handler…], …}}`. For SessionStart,
//!   PreInvocation and Stop the handlers sit directly under the event, with no matcher.
//! - Global MCP servers live in `~/.gemini/config/mcp_config.json`
//!   (`mcpServers.<name>.command/args/env`).
//! - Global rules under `~/.gemini/config/rules/` with `trigger: always_on` load in every
//!   workspace. Antigravity also reads `~/.gemini/GEMINI.md`, which the Gemini CLI install
//!   writes; that block is the shared, harness-neutral instructions.
//! - The CLI and the App read the same `~/.gemini/config` files.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::CstObject;
use serde_json::{Value, json};

use super::claude_code::{read, shell_word};
use super::jsonc;
use super::mcp_json::{self, from_value};
use super::mcp_only::{created, entry, mine};
use super::{
    EditError, EntryKind, FileEdit, Harness, INSTRUCTIONS, Manifest, ManifestEntry, Plan,
    remove_block, upsert_block,
};

/// The hook entry's name in `hooks.json`, and its manifest key.
const HOOK_NAME: &str = "axle";
/// Antigravity's events and the `axl hook` argument for each. SessionStart registers the
/// session; PreInvocation (before every model call) delivers new mail and asks for the
/// watcher; Stop continues the turn once for urgent mail.
const EVENTS: [(&str, &str); 3] = [
    ("SessionStart", "session-start"),
    ("PreInvocation", "user-prompt-submit"),
    ("Stop", "stop"),
];
/// Antigravity kills a hook after this many seconds; `axl hook` gives up after 5 s itself.
const HOOK_TIMEOUT: u64 = 10;
const RULE_FRONTMATTER: &str = "---\ntrigger: always_on\n---\n";

/// What Antigravity agents need beyond the shared instructions: how the idle wake works.
pub const WATCH_NOTE: &str = "- Antigravity: Axle wakes an idle Antigravity conversation through a background `axl watch --once`. When Axle asks you to start it, run the exact command it gives with `run_command` as a background command that is not a daemon, then carry on or end your turn. When it completes, Axle has something for you: read it with `fetch_inbox`, then start it again. Run only one.";

/// `~/.gemini/config`, where Antigravity's global hooks, MCP servers and rules live.
pub fn config_dir(home: &Path) -> PathBuf {
    home.join(".gemini").join("config")
}

pub fn hooks_path(home: &Path) -> PathBuf {
    config_dir(home).join("hooks.json")
}

pub fn mcp_path(home: &Path) -> PathBuf {
    config_dir(home).join("mcp_config.json")
}

pub fn rules_path(home: &Path) -> PathBuf {
    config_dir(home).join("rules").join("axle.md")
}

/// The App bundle on macOS.
pub const APP_BUNDLE: &str = "/Applications/Antigravity.app";

/// `~/.gemini/antigravity`, the App's data directory.
pub fn app_data_dir(home: &Path) -> PathBuf {
    home.join(".gemini").join("antigravity")
}

/// Whether Antigravity left a trace under `home`: an app data directory
/// (`~/.gemini/antigravity`, `antigravity-cli`, `antigravity-ide`) or its global hooks or
/// MCP file. `~/.gemini` alone is Gemini CLI's and does not count.
pub fn present_in(home: &Path) -> bool {
    let data = std::fs::read_dir(home.join(".gemini")).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("antigravity"))
                && e.file_type().is_ok_and(|t| t.is_dir())
        })
    });
    data || hooks_path(home).is_file() || mcp_path(home).is_file()
}

fn rule_body() -> String {
    format!("{}\n{WATCH_NOTE}\n", INSTRUCTIONS.trim_end())
}

fn hook_command(axl: &str, arg: &str) -> String {
    format!("{} hook {arg} --harness antigravity", shell_word(axl))
}

/// The `axle` hook entry.
fn hook_value(axl: &str) -> Value {
    let mut v = serde_json::Map::new();
    v.insert("enabled".into(), json!(true));
    for (event, arg) in EVENTS {
        v.insert(
            event.into(),
            json!([{"type": "command", "command": hook_command(axl, arg), "timeout": HOOK_TIMEOUT}]),
        );
    }
    Value::Object(v)
}

fn hooks_snippet(axl: &str) -> String {
    serde_json::to_string_pretty(&json!({ HOOK_NAME: hook_value(axl) })).unwrap() + "\n"
}

/// Whether `command` is Axle's Antigravity hook for `arg`: `<path>/axl hook <arg> --harness
/// antigravity`, the program possibly quoted. Strict on purpose, so another harness's Axle
/// hook (or a user's command) is never taken for Antigravity's.
pub fn is_antigravity_hook_command(command: &str, arg: &str) -> bool {
    let suffix = format!(" hook {arg} --harness antigravity");
    command.trim().strip_suffix(&suffix).is_some_and(|program| {
        let program = program.trim().trim_matches(['\'', '"']);
        Path::new(program).file_name().and_then(|n| n.to_str()) == Some("axl")
    })
}

/// Whether a hook entry is Axle's: every handler of every event is an Axle Antigravity hook
/// for that event, and at least one is there.
fn is_axle_entry(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    let mut seen = false;
    for (key, value) in obj {
        if key == "enabled" {
            continue;
        }
        let Some(arg) = EVENTS.iter().find(|(e, _)| e == key).map(|(_, a)| *a) else {
            return false;
        };
        let Some(handlers) = value.as_array() else {
            return false;
        };
        for h in handlers {
            let ok = h
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|c| is_antigravity_hook_command(c, arg));
            if !ok {
                return false;
            }
            seen = true;
        }
    }
    seen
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
        Harness::Antigravity,
        &mcp_path(home),
        &axl,
        manifest,
        &mut plan,
        &mut entries,
        &mut adopted,
    )?;
    plan_hooks(home, &axl, manifest, &mut plan, &mut entries, &mut adopted)?;
    plan_rule(home, &mut plan, &mut entries)?;
    Ok((plan, entries, adopted))
}

fn manual(file: &Path, reason: impl Into<String>, snippet: impl Into<String>) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.into(),
    }
}

// ------------------------------------------------------------------ hooks.json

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
    let desired = hook_value(axl);
    match obj.get(HOOK_NAME) {
        Some(prop) => {
            let current = prop
                .value()
                .and_then(|v| v.to_serde_value())
                .unwrap_or(Value::Null);
            if current == desired {
                entries.push(entry(
                    Harness::Antigravity,
                    &file,
                    EntryKind::Added,
                    HOOK_NAME,
                    None,
                ));
            } else {
                prop.set_value(from_value(&desired));
                let known = manifest.entries.iter().any(|e| {
                    e.harness == Harness::Antigravity && e.file == file && e.key == HOOK_NAME
                });
                // An older install's own entry is refreshed, not adopted: uninstall then
                // removes it instead of putting a stale `axl` path back.
                let ours = is_axle_entry(&current);
                if !known && !ours {
                    adopted.push(format!("{HOOK_NAME} in {}", file.display()));
                }
                // The manifest keeps the first record, so a re-run never overwrites what
                // the first install adopted.
                let (kind, original) = if ours {
                    (EntryKind::Added, None)
                } else {
                    (EntryKind::Adopted, Some(current))
                };
                entries.push(entry(
                    Harness::Antigravity,
                    &file,
                    kind,
                    HOOK_NAME,
                    original,
                ));
            }
        }
        None => {
            obj.append(HOOK_NAME, from_value(&desired));
            entries.push(entry(
                Harness::Antigravity,
                &file,
                EntryKind::Added,
                HOOK_NAME,
                None,
            ));
        }
    }
    if before.is_none() {
        entries.push(entry(
            Harness::Antigravity,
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

/// Takes the `axle` entry out (or puts back what install adopted). An entry that is no
/// longer Axle's (the user changed it since) is left alone.
fn uninstall_hooks(obj: &CstObject, recorded: &ManifestEntry) {
    let Some(prop) = obj.get(HOOK_NAME) else {
        return;
    };
    let current = prop
        .value()
        .and_then(|v| v.to_serde_value())
        .unwrap_or(Value::Null);
    if !is_axle_entry(&current) {
        return;
    }
    match (recorded.kind, &recorded.original) {
        (EntryKind::Adopted, Some(original)) => prop.set_value(from_value(original)),
        _ => prop.remove(),
    }
}

// ------------------------------------------------------------------ rules/axle.md

fn plan_rule(
    home: &Path,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
) -> Result<(), EditError> {
    let file = rules_path(home);
    let before = read(&file)?;
    let body = rule_body();
    let seed = before.as_deref().unwrap_or(RULE_FRONTMATTER);
    let after = upsert_block(seed, &body).map_err(|e| manual(&file, e.describe(&file), &body))?;
    if before.is_none() {
        entries.push(entry(
            Harness::Antigravity,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    entries.push(entry(
        Harness::Antigravity,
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
    let mine = mine(manifest, Harness::Antigravity);
    let mut plan = Plan::default();

    mcp_json::plan_uninstall(&mine, &mcp_path(home), &mut plan)?;

    let hooks = hooks_path(home);
    if let Some(recorded) = mine.iter().find(|e| e.file == hooks && e.key == HOOK_NAME)
        && let Some(before) = read(&hooks)?
    {
        let (root, obj) = jsonc::parse_object(&hooks, &before, "")?;
        uninstall_hooks(&obj, recorded);
        let gone = created(&mine, &hooks) && obj.properties().is_empty();
        plan.edits.push(FileEdit {
            path: hooks,
            before: Some(before),
            after: (!gone).then(|| root.to_string()),
        });
    }

    let rule = rules_path(home);
    if mine.iter().any(|e| e.file == rule && e.key == "block")
        && let Some(before) = read(&rule)?
    {
        let after = remove_block(&before).map_err(|e| {
            manual(
                &rule,
                e.describe(&rule),
                "remove the `# >>> axle >>>` block by hand",
            )
        })?;
        let gone = created(&mine, &rule)
            && (after.trim().is_empty() || after.trim() == RULE_FRONTMATTER.trim());
        plan.edits.push(FileEdit {
            path: rule,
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
        assert!(is_antigravity_hook_command(
            "/opt/axl/bin/axl hook stop --harness antigravity",
            "stop"
        ));
        assert!(is_antigravity_hook_command(
            "'/Users/a b/axl' hook user-prompt-submit --harness antigravity",
            "user-prompt-submit"
        ));
        assert!(!is_antigravity_hook_command(
            "axl hook stop --harness antigravity",
            "session-start"
        ));
        assert!(!is_antigravity_hook_command(
            "axl hook stop --harness gemini",
            "stop"
        ));
        assert!(!is_antigravity_hook_command("axl hook stop", "stop"));
        assert!(!is_antigravity_hook_command(
            "/bin/notaxl hook stop --harness antigravity",
            "stop"
        ));
        assert!(!is_antigravity_hook_command(
            "axl hook stop --harness antigravity && rm x",
            "stop"
        ));
    }

    #[test]
    fn entry_recognition() {
        assert!(is_axle_entry(&hook_value("/x/axl")));
        assert!(is_axle_entry(&hook_value("/other path/axl")));
        let mut foreign = hook_value("/x/axl");
        foreign["Stop"][0]["command"] = json!("./notify.sh");
        assert!(!is_axle_entry(&foreign));
        assert!(!is_axle_entry(&json!({"enabled": true})));
        assert!(!is_axle_entry(&json!("x")));
    }
}
