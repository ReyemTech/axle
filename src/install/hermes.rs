//! Hermes Agent's pull-only `pre_llm_call` hook in `~/.hermes/config.yaml`.
//!
//! Hermes starts one MCP gateway before any session exists, so Axle installs no MCP
//! server entry. The trusted per-turn hook resolves identity from Hermes' own session
//! database and returns context at the start of a turn.

use std::path::{Path, PathBuf};

use serde_json::json;

use super::claude_code::{read, shell_word};
use super::mcp_only::{created, entry, files_of, mine, remove_yaml_block, yaml_str};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

const START: &str = "# >>> axle >>>";
const END: &str = "# <<< axle <<<";
const KEY: &str = "hooks.pre_llm_call";
const TIMEOUT: u8 = 30;

pub fn home_dir(home: &Path) -> PathBuf {
    std::env::var_os("HERMES_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".hermes"))
}

pub fn config_path(home: &Path) -> PathBuf {
    home_dir(home).join("config.yaml")
}

fn hook_item(axl: &str, indent: usize) -> String {
    let pad = " ".repeat(indent);
    let command = format!(
        "{} hook user-prompt-submit --harness hermes",
        shell_word(axl)
    );
    format!(
        "{pad}{START}\n{pad}- command: {}\n{pad}  timeout: {TIMEOUT}\n{pad}{END}\n",
        yaml_str(&command)
    )
}

fn event_block(axl: &str, indent: usize) -> String {
    format!(
        "{}pre_llm_call:\n{}",
        " ".repeat(indent),
        hook_item(axl, indent + 2)
    )
}

fn top_hooks(line: &str) -> bool {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.starts_with(' ') || line.starts_with('#') {
        return false;
    }
    let line = line.trim_start_matches('\t');
    let rest = line
        .strip_prefix("\"hooks\"")
        .or_else(|| line.strip_prefix("'hooks'"))
        .or_else(|| line.strip_prefix("hooks"));
    rest.is_some_and(|rest| rest.trim_start().starts_with(':'))
}

fn starts_with_yaml_key(line: &str, key: &str) -> bool {
    let line = line.trim_start();
    let rest = line
        .strip_prefix(key)
        .or_else(|| line.strip_prefix(&format!("'{key}'")))
        .or_else(|| line.strip_prefix(&format!("\"{key}\"")));
    rest.is_some_and(|rest| rest.trim_start().starts_with(':'))
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn manual(file: &Path, axl: &str, reason: &str) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: format!("hooks:\n{}", event_block(axl, 2)),
    }
}

fn upsert(file: &Path, text: &str, axl: &str) -> Result<(String, bool, bool), EditError> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let starts = lines.iter().filter(|l| l.trim() == START).count();
    let ends = lines.iter().filter(|l| l.trim() == END).count();
    let start = lines.iter().position(|l| l.trim() == START);
    let end = lines.iter().position(|l| l.trim() == END);
    if starts > 1
        || ends > 1
        || start.is_some() != end.is_some()
        || start.is_some_and(|s| end.is_some_and(|e| e <= s))
    {
        return Err(manual(
            file,
            axl,
            "Axle's YAML markers are incomplete or out of order",
        ));
    }

    let root = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| top_hooks(line).then_some(i))
        .collect::<Vec<_>>();
    if root.len() > 1 {
        return Err(manual(
            file,
            axl,
            "the config has multiple top-level `hooks` mappings",
        ));
    }

    let Some(hooks_at) = root.first().copied() else {
        if start.is_some() {
            return Err(manual(
                file,
                axl,
                "managed hook block exists without a `hooks` mapping",
            ));
        }
        let mut after = text.to_string();
        if !after.is_empty() && !after.ends_with('\n') {
            after.push('\n');
        }
        if !after.is_empty() {
            after.push('\n');
        }
        after.push_str("hooks:\n");
        after.push_str(&event_block(axl, 2));
        return Ok((after, true, true));
    };

    if lines[hooks_at].trim_end() != "hooks:" {
        return Err(manual(file, axl, "`hooks` is not a plain block mapping"));
    }
    let hooks_end = (hooks_at + 1..lines.len())
        .find(|&i| {
            !lines[i].trim().is_empty()
                && !lines[i].trim_start().starts_with('#')
                && indent(lines[i]) == 0
        })
        .unwrap_or(lines.len());
    let event_indent = (hooks_at + 1..hooks_end)
        .find(|&i| !lines[i].trim().is_empty() && !lines[i].trim_start().starts_with('#'))
        .map(|i| indent(lines[i]));
    if event_indent.is_some_and(|indent| indent != 2) {
        return Err(manual(
            file,
            axl,
            "the `hooks` mapping uses an unsupported event-key indentation",
        ));
    }
    let events: Vec<usize> = (hooks_at + 1..hooks_end)
        .filter(|&i| indent(lines[i]) == 2 && starts_with_yaml_key(lines[i], "pre_llm_call"))
        .collect();
    if events.len() > 1 {
        return Err(manual(
            file,
            axl,
            "the config has multiple `pre_llm_call` entries",
        ));
    }

    if let (Some(s), Some(e)) = (start, end) {
        let Some(event_at) = events.first().copied() else {
            return Err(manual(
                file,
                axl,
                "managed hook block exists without its event key",
            ));
        };
        let event_end = (event_at + 1..hooks_end)
            .find(|&i| {
                !lines[i].trim().is_empty()
                    && !lines[i].trim_start().starts_with('#')
                    && indent(lines[i]) <= 2
            })
            .unwrap_or(hooks_end);
        if s <= event_at || e >= event_end || indent(lines[s]) != 4 || indent(lines[e]) != 4 {
            return Err(manual(
                file,
                axl,
                "Axle's marked hook item is not under `hooks.pre_llm_call`",
            ));
        }
        let mut after = String::new();
        for (i, line) in lines.iter().enumerate() {
            if i == s {
                after.push_str(&hook_item(axl, 4));
            }
            if i < s || i > e {
                after.push_str(line);
            }
        }
        return Ok((after, false, false));
    }

    if !events.is_empty() {
        return Err(manual(
            file,
            axl,
            "`hooks.pre_llm_call` already has a user-owned hook",
        ));
    }
    let block = event_block(axl, 2);
    let mut after = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i == hooks_end {
            if !after.is_empty() && !after.ends_with('\n') {
                after.push('\n');
            }
            after.push_str(&block);
        }
        after.push_str(line);
    }
    if hooks_end == lines.len() {
        if !after.is_empty() && !after.ends_with('\n') {
            after.push('\n');
        }
        after.push_str(&block);
    }
    Ok((after, false, true))
}

/// Remove a just-created mapping key if its block contains only comments and blank lines.
/// User entries added after installation make the block nonempty and are kept.
fn prune_empty_key(text: &str, key: &str, key_indent: usize) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some(at) = lines
        .iter()
        .position(|line| indent(line) == key_indent && starts_with_yaml_key(line, key))
    else {
        return text.to_string();
    };
    let end = (at + 1..lines.len())
        .find(|&i| {
            !lines[i].trim().is_empty()
                && !lines[i].trim_start().starts_with('#')
                && indent(lines[i]) <= key_indent
        })
        .unwrap_or(lines.len());
    if lines[at + 1..end]
        .iter()
        .any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
    {
        return text.to_string();
    }
    lines[..at]
        .iter()
        .chain(lines[end..].iter())
        .copied()
        .collect()
}

fn created_keys(manifest: &Manifest) -> (bool, bool) {
    manifest
        .entries
        .iter()
        .find(|entry| entry.harness == Harness::Hermes && entry.key == KEY)
        .and_then(|entry| entry.original.as_ref())
        .map(|original| {
            (
                original["created_hooks"].as_bool().unwrap_or(false),
                original["created_event"].as_bool().unwrap_or(false),
            )
        })
        .unwrap_or_default()
}

/// Every Hermes directory an earlier install wrote to (the folders of its recorded
/// `config.yaml`), whatever `$HERMES_HOME` says now.
pub fn recorded_dirs(manifest: &Manifest) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for e in manifest
        .entries
        .iter()
        .filter(|e| e.harness == Harness::Hermes && e.key == KEY)
    {
        if let Some(dir) = e.file.parent()
            && !dirs.iter().any(|d| d == dir)
        {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    plan_install_in(&home_dir(home), axl, manifest)
}

/// `plan_install` for the Hermes directory `dir` (a recorded `$HERMES_HOME`).
pub fn plan_install_in(
    dir: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let file = dir.join("config.yaml");
    let before = read(&file)?;
    let (after, created_hooks, created_event) = upsert(
        &file,
        before.as_deref().unwrap_or(""),
        &axl.to_string_lossy(),
    )?;
    let mut entries = Vec::new();
    if before.is_none() {
        entries.push(entry(
            Harness::Hermes,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    if !manifest
        .entries
        .iter()
        .any(|e| e.harness == Harness::Hermes && e.file == file && e.key == KEY)
    {
        let mut added = entry(Harness::Hermes, &file, EntryKind::Added, KEY, None);
        added.original = Some(json!({
            "created_hooks": created_hooks,
            "created_event": created_event,
        }));
        entries.push(added);
    }
    let plan = Plan {
        edits: vec![FileEdit {
            path: file,
            before,
            after: Some(after),
        }],
        ..Plan::default()
    };
    Ok((plan, entries, Vec::new()))
}

pub fn plan_uninstall(_home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Hermes);
    let mut plan = Plan::default();
    let (created_hooks, created_event) = created_keys(manifest);
    for file in files_of(&mine, KEY) {
        let Some(before) = read(&file)? else { continue };
        let mut after = remove_yaml_block(&file, &before)?;
        if created_event {
            after = prune_empty_key(&after, "pre_llm_call", 2);
        }
        if created_hooks {
            after = prune_empty_key(&after, "hooks", 0);
        }
        let delete = created(&mine, &file) && after.trim().is_empty();
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: (!delete).then_some(after),
        });
    }
    Ok(plan)
}
