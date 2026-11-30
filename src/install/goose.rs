//! Goose: the `extensions.axle` stdio extension in `~/.config/goose/config.yaml` and the
//! instructions block in `~/.config/goose/.goosehints`. No hooks: mail is pulled with
//! `fetch_inbox`, and axl never wakes Goose.
//!
//! The YAML is edited as text, as one marked block under `extensions:`, so comments and
//! every other key survive. A config axl cannot place the block in is never rewritten:
//! the editor returns `EditError::NeedsManual` with the exact snippet.

use std::path::{Path, PathBuf};

use super::claude_code::read;
use super::mcp_only::{
    created, entry, files_of, mine, plan_instructions, plan_remove_instructions,
    remove_empty_extensions, remove_yaml_block, upsert_extension, yaml_str,
};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

const MCP_KEY: &str = "extensions.axle";
/// Recorded when axl created the top-level `extensions:` key itself.
const PARENT_KEY: &str = "extensions";

fn dir(home: &Path) -> PathBuf {
    home.join(".config").join("goose")
}

pub fn config_path(home: &Path) -> PathBuf {
    dir(home).join("config.yaml")
}

fn hints_path(home: &Path) -> PathBuf {
    dir(home).join(".goosehints")
}

fn body(axl: &str) -> String {
    format!(
        "axle:\n  enabled: true\n  type: stdio\n  name: axle\n  description: Axle coordination for coding agents\n  cmd: {}\n  args:\n    - bridge\n    - --harness\n    - goose\n  envs: {{}}\n  timeout: 300\n",
        yaml_str(axl)
    )
}

fn snippet(axl: &str) -> String {
    let nested: String = body(axl).lines().map(|l| format!("  {l}\n")).collect();
    format!("extensions:\n{nested}")
}

/// Plans an install: returns the plan and the manifest entries to record.
pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let axl = axl.to_string_lossy().into_owned();
    let mut plan = Plan::default();
    let mut entries = Vec::new();

    let file = config_path(home);
    let before = read(&file)?;
    let (after, made_parent) = upsert_extension(
        &file,
        before.as_deref().unwrap_or(""),
        &body(&axl),
        &snippet(&axl),
    )?;
    if before.is_none() {
        entries.push(entry(
            Harness::Goose,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    entries.push(entry(
        Harness::Goose,
        &file,
        EntryKind::Added,
        MCP_KEY,
        None,
    ));
    // A re-run keeps the record from the run that created the key.
    let known = manifest
        .entries
        .iter()
        .any(|e| e.harness == Harness::Goose && e.file == file && e.key == PARENT_KEY);
    if made_parent || known {
        entries.push(entry(
            Harness::Goose,
            &file,
            EntryKind::Added,
            PARENT_KEY,
            None,
        ));
    }
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });

    plan_instructions(Harness::Goose, &hints_path(home), &mut plan, &mut entries)?;
    Ok((plan, entries, Vec::new()))
}

/// Plans the removal of the marked extension block and the instructions block. A file
/// install created is deleted once nothing else is left in it.
pub fn plan_uninstall(home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Goose);
    let mut plan = Plan::default();
    for file in files_of(&mine, MCP_KEY) {
        let Some(before) = read(&file)? else { continue };
        let mut after = remove_yaml_block(&file, &before)?;
        if mine.iter().any(|e| e.file == file && e.key == PARENT_KEY) {
            after = remove_empty_extensions(&after);
        }
        let gone = created(&mine, &file) && after.trim().is_empty();
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: (!gone).then_some(after),
        });
    }
    plan_remove_instructions(&mine, &hints_path(home), &mut plan)?;
    Ok(plan)
}
