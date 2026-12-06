//! DeepSeek Harness (`dsh`): a native `@deepseek-ai/dsh-mcp-client` row in
//! `$DSH_HOME/cordis.patch.yml` (default `~/.dsh/`) and the instructions block in
//! `$DSH_HOME/AGENTS.md`.
//!
//! `dsh` runs one MCP process for every chat on a host and gives no per-request session
//! id, so axl never merges its chats into one Axle session: DeepSeek is pull only. The
//! process is one session, nothing wakes it, and mail is read with `fetch_inbox` inside a
//! turn. Revisit if `dsh` adds a per-request id.
//!
//! The patch file is edited as text: one marked block appended to the patch list. Other
//! patches, comments and `!!js` expressions are never parsed or evaluated. A file that is
//! not a block list at column 0, or that already has an `axle-mcp` row, is a manual step.

use std::path::{Path, PathBuf};

use super::claude_code::read;
use super::mcp_only::{
    created, entry, files_of, mine, plan_instructions, plan_remove_instructions, remove_yaml_block,
    upsert_patch, yaml_str,
};
use super::{EditError, EntryKind, FileEdit, Harness, Manifest, ManifestEntry, Plan};

const MCP_KEY: &str = "patch.axle-mcp";
const ROW_ID: &str = "axle-mcp";

/// `$DSH_HOME` as `dsh` reads it: unset or blank is `~/.dsh`, `~` and `~/x` start at the
/// home directory.
pub fn dsh_home(home: &Path, dsh_home_env: Option<&str>) -> PathBuf {
    match dsh_home_env.map(str::trim) {
        None | Some("") => home.join(".dsh"),
        Some("~") => home.to_path_buf(),
        Some(p) if p.starts_with("~/") => home.join(&p[2..]),
        Some(p) => PathBuf::from(p),
    }
}

/// The directory for the current process environment.
pub fn home_dir(home: &Path) -> PathBuf {
    dsh_home(home, std::env::var("DSH_HOME").ok().as_deref())
}

/// Every `$DSH_HOME` an earlier install wrote to, from the manifest (the folders of its
/// recorded `cordis.patch.yml` and `AGENTS.md`), whatever `$DSH_HOME` says now.
pub fn recorded_dirs(manifest: &Manifest) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for e in manifest
        .entries
        .iter()
        .filter(|e| e.harness == Harness::Deepseek)
    {
        let known = e
            .file
            .file_name()
            .is_some_and(|n| n == "cordis.patch.yml" || n == "AGENTS.md");
        if let Some(dir) = e.file.parent().filter(|_| known)
            && !dirs.iter().any(|d| d == dir)
        {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

fn body(axl: &str) -> String {
    format!(
        "- insert:\n    - id: {ROW_ID}\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: axle\n        transport: stdio\n        command: {}\n        args:\n          - bridge\n          - --harness\n          - deepseek\n        cwd: !!js process.cwd()\n",
        yaml_str(axl)
    )
}

pub fn plan_install(
    home: &Path,
    axl: &Path,
    manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    plan_install_in(&home_dir(home), axl, manifest)
}

/// `plan_install` with the `$DSH_HOME` directory given.
pub fn plan_install_in(
    dsh: &Path,
    axl: &Path,
    _manifest: &Manifest,
) -> Result<(Plan, Vec<ManifestEntry>, Vec<String>), EditError> {
    let axl = axl.to_string_lossy().into_owned();
    let mut plan = Plan::default();
    let mut entries = Vec::new();

    let file = dsh.join("cordis.patch.yml");
    let before = read(&file)?;
    let body = body(&axl);
    let after = upsert_patch(&file, before.as_deref().unwrap_or(""), &body, ROW_ID, &body)?;
    if before.is_none() {
        entries.push(entry(
            Harness::Deepseek,
            &file,
            EntryKind::CreatedFile,
            "file",
            None,
        ));
    }
    entries.push(entry(
        Harness::Deepseek,
        &file,
        EntryKind::Added,
        MCP_KEY,
        None,
    ));
    plan.edits.push(FileEdit {
        path: file,
        before,
        after: Some(after),
    });

    plan_instructions(
        Harness::Deepseek,
        &dsh.join("AGENTS.md"),
        &mut plan,
        &mut entries,
    )?;
    plan.notes.push(
        "DeepSeek is pull only: its chats share one MCP process, so axl does not wake it. Mail is read with fetch_inbox inside a turn."
            .into(),
    );
    Ok((plan, entries, Vec::new()))
}

/// Plans the removal of the marked row and the instructions block, in the files the
/// manifest recorded (so a changed `$DSH_HOME` still finds them).
pub fn plan_uninstall(_home: &Path, manifest: &Manifest) -> Result<Plan, EditError> {
    let mine = mine(manifest, Harness::Deepseek);
    let mut plan = Plan::default();
    for file in files_of(&mine, MCP_KEY) {
        let Some(before) = read(&file)? else { continue };
        let after = remove_yaml_block(&file, &before)?;
        let gone = created(&mine, &file) && after.trim().is_empty();
        plan.edits.push(FileEdit {
            path: file,
            before: Some(before),
            after: (!gone).then_some(after),
        });
    }
    for file in files_of(&mine, "block") {
        plan_remove_instructions(&mine, &file, &mut plan)?;
    }
    Ok(plan)
}
