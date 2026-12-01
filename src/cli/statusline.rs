//! `axl install --statusline` and its undo: the opt-in Claude Code statusline reader (see
//! `install::statusline`). Writes go through `install::apply`, so `~/.claude/settings.json`
//! is backed up (`settings.json.axl-backup-<stamp>`) before it changes, and the user's own
//! `statusLine` is recorded in the install manifest for `axl statusline` and for uninstall.

use std::io::Write;
use std::path::Path;

use time::OffsetDateTime;

use crate::client::{AxlDir, ClientError};
use crate::install::{EditError, Manifest, Plan, StatuslineEntry, apply, render_diff, statusline};

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

fn edit_error(e: EditError) -> ClientError {
    match e {
        EditError::NeedsManual { .. } => usage(e.to_string()),
        EditError::Io(e) => ClientError::Io(e),
    }
}

/// `~/.claude/settings.json`.
pub fn settings_path(home: &Path) -> std::path::PathBuf {
    home.join(".claude").join("settings.json")
}

/// Points Claude Code's statusline at `<axl> statusline`, recording the line it replaces.
/// With `dry_run`, prints the diff and writes nothing.
pub fn install_statusline(
    home: &Path,
    axl: &Path,
    dry_run: bool,
    now: OffsetDateTime,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    // Never save over a manifest that could not be read: it is the only record.
    let mut manifest = Manifest::load(&dir).map_err(|e| usage(e.to_string()))?;
    let settings = settings_path(home);
    let Some((edit, original)) = statusline::plan_install(&settings, axl).map_err(edit_error)?
    else {
        let _ = writeln!(
            out,
            "Statusline reader: already installed ({})",
            settings.display()
        );
        return Ok(());
    };
    let plan = Plan {
        edits: vec![edit],
        links: Vec::new(),
        notes: Vec::new(),
    };
    if dry_run {
        let _ = write!(out, "{}", render_diff(&plan));
        let _ = writeln!(out, "dry run: nothing written");
        return Ok(());
    }
    if let Some(parent) = settings.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Record before writing: a crash between the two leaves a record of the user's line,
    // never a rewritten line with no record. `plan_install` only gets here when the line is
    // not the reader's, so it is the user's current one (changed by hand since an earlier
    // install, too): the wrapper runs it and uninstall restores it.
    manifest.statusline = Some(StatuslineEntry {
        file: settings.clone(),
        original,
    });
    manifest.save(&dir)?;
    apply(&plan, now)?;
    let _ = writeln!(out, "Statusline reader: installed ({})", settings.display());
    let _ = writeln!(
        out,
        "Claude Code's statusline now runs through `axl statusline`, which prints your own \
         line unchanged and passes the 5-hour and weekly limits to Axle. `axl uninstall \
         --statusline` puts your line back."
    );
    Ok(())
}

/// Puts the recorded `statusLine` back (or removes it when there was none), backing up the
/// settings file, and drops the record. A line changed by hand since is left as it is.
pub fn uninstall_statusline(
    home: &Path,
    now: OffsetDateTime,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let mut manifest = Manifest::load(&dir).map_err(|e| usage(e.to_string()))?;
    let Some(entry) = manifest.statusline.clone() else {
        let _ = writeln!(out, "Statusline reader: not installed");
        return Ok(());
    };
    let edit =
        statusline::plan_uninstall(&entry.file, entry.original.as_ref()).map_err(edit_error)?;
    let line = match edit {
        Some(edit) => {
            apply(
                &Plan {
                    edits: vec![edit],
                    links: Vec::new(),
                    notes: Vec::new(),
                },
                now,
            )?;
            "removed, your statusline is back"
        }
        None => "nothing to remove (the statusline was changed since; left as it is)",
    };
    manifest.statusline = None;
    manifest.persist(&dir)?;
    let _ = writeln!(out, "Statusline reader: {line} ({})", entry.file.display());
    Ok(())
}
