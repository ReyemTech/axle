//! The git pre-commit and pre-push guards `axl install --git-guard` writes into one
//! repository (docs/superpowers/specs/2026-11-29-file-reservations-design.md, step 3).
//!
//! Each hook is an `# >>> axle >>>` block in `<hooks dir>/<hook>`, where the hooks
//! directory is what `git rev-parse --git-path hooks` names (so `core.hooksPath` and linked
//! worktrees are respected). A new hook is a two-line `#!/bin/sh` script plus the block. An
//! existing shell hook is chained: the block goes right after its `#!` line and the rest of
//! the script runs as before. Any other existing hook (another language, or not executable)
//! is refused with the line to add by hand. The block always lets the commit through.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::EditError;
use super::fsutil::{BLOCK_END, BLOCK_START, FileEdit, remove_block, upsert_block};

/// The shebang of a hook the guard creates.
const NEW_HOOK: &str = "#!/bin/sh\n";
/// Interpreters whose scripts the block can be put into.
const SHELLS: [&str; 5] = ["sh", "bash", "zsh", "dash", "ksh"];

/// The hooks directory of the repository `cwd` is in, absolute: `git rev-parse --git-path
/// hooks` run at the work tree's top level (a relative answer, such as a relative
/// `core.hooksPath`, is read from there, as git does).
pub fn hooks_dir(cwd: &Path) -> Result<PathBuf, String> {
    let git = |dir: &Path, args: &[&str]| -> Result<String, String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "{} is not inside a git work tree (run `axl install --git-guard` in the repository)",
                cwd.display()
            ));
        }
        let text = String::from_utf8(out.stdout).map_err(|_| "git printed a non-UTF-8 path")?;
        Ok(text.trim_end_matches(['\n', '\r']).to_string())
    };
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let hooks = PathBuf::from(git(&top, &["rev-parse", "--git-path", "hooks"])?);
    Ok(if hooks.is_absolute() {
        hooks
    } else {
        top.join(hooks)
    })
}

/// `s` as one single-quoted shell word.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The hooks the guard installs.
pub const HOOKS: [&str; 2] = ["pre-commit", "pre-push"];

/// The lines between the markers of hook `name` (`pre-commit` or `pre-push`): run the guard
/// if `axl` is still there, and never fail.
pub fn block_body(axl: &Path, name: &str) -> String {
    let axl = shell_quote(&axl.display().to_string());
    let what = if name == "pre-push" {
        "# Axle git guard: warns when another agent's follow-up is fixing this branch's PR.\n\
         # It never blocks the push."
    } else {
        "# Axle git guard: warns when staged files are reserved by other live work in this\n\
         # project. It never blocks the commit."
    };
    if name == "pre-push" {
        // git's ref lines go to the guard, then back on stdin for the rest of a chained hook.
        return format!(
            "{what} `axl uninstall --git-guard` removes it.\n\
             if command -v {axl} >/dev/null 2>&1; then\n\
             axl_refs=$(cat)\n\
             printf '%s\\n' \"$axl_refs\" | {axl} guard pre-push \"$@\" || :\n\
             exec <<AXL_REFS\n\
             $axl_refs\n\
             AXL_REFS\n\
             fi"
        );
    }
    format!(
        "{what} `axl uninstall --git-guard` removes it.\n\
         if command -v {axl} >/dev/null 2>&1; then {axl} guard {name} </dev/null || :; fi"
    )
}

/// The hook's name (`pre-commit` when it has none).
fn name_of(hook: &Path) -> &str {
    hook.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pre-commit")
}

/// The marker block as it sits in `hook`.
fn block(axl: &Path, hook: &Path) -> String {
    format!(
        "{BLOCK_START}\n{}\n{BLOCK_END}\n",
        block_body(axl, name_of(hook))
    )
}

/// Whether the first line names a shell the block can run in: `#!/bin/sh`,
/// `#!/usr/bin/env bash`, and the like.
fn is_shell_script(text: &str) -> bool {
    let Some(first) = text.lines().next() else {
        return false;
    };
    let Some(rest) = first.strip_prefix("#!") else {
        return false;
    };
    let mut words = rest.split_whitespace();
    let Some(prog) = words.next() else {
        return false;
    };
    let mut name = prog.rsplit('/').next().unwrap_or(prog);
    if name == "env" {
        // `env -S bash -e` and the like: the first word that is not a flag.
        match words.find(|w| !w.starts_with('-')) {
            Some(w) => name = w,
            None => return false,
        }
    }
    SHELLS.contains(&name)
}

/// What install does to `hook`: the edit, and whether the guard creates the file (so
/// uninstall may delete it). An existing hook that already has the block is refreshed in
/// place; one that cannot take it is `NeedsManual`.
pub fn plan_install(hook: &Path, axl: &Path) -> Result<(FileEdit, bool), EditError> {
    let before = match std::fs::read_to_string(hook) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(EditError::NeedsManual {
                file: hook.to_path_buf(),
                reason: format!("cannot read the existing {} hook ({e})", name_of(hook)),
                snippet: block(axl, hook),
            });
        }
    };
    let Some(text) = before else {
        return Ok((
            FileEdit {
                path: hook.to_path_buf(),
                before: None,
                after: Some(format!("{NEW_HOOK}{}", block(axl, hook))),
            },
            true,
        ));
    };
    let manual = |reason: &str| EditError::NeedsManual {
        file: hook.to_path_buf(),
        reason: reason.to_string(),
        snippet: block(axl, hook),
    };
    let has_block = text.lines().any(|l| l == BLOCK_START);
    let after = if has_block {
        upsert_block(&text, &block_body(axl, name_of(hook)))
            .map_err(|e| manual(&e.describe(hook)))?
    } else {
        let executable = std::fs::metadata(hook)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if !executable {
            return Err(manual(&format!(
                "a {} hook exists but is not executable, so git skips it; make it \
                 executable or remove it, then re-run",
                name_of(hook)
            )));
        }
        if !is_shell_script(&text) {
            return Err(manual(&format!(
                "the existing {} hook is not a shell script, so axl cannot chain to \
                 it; add the guard to it yourself",
                name_of(hook)
            )));
        }
        let split = text.find('\n').map_or(text.len(), |i| i + 1);
        let mut out = text[..split].to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&block(axl, hook));
        out.push_str(&text[split..]);
        out
    };
    Ok((
        FileEdit {
            path: hook.to_path_buf(),
            before: Some(text),
            after: Some(after),
        },
        false,
    ))
}

/// What uninstall does to `hook`: the block removed, and the file deleted when the guard
/// created it and nothing else was added since. `None` when there is nothing to change (no
/// file, or no block in it).
pub fn plan_uninstall(hook: &Path, created: bool) -> Result<Option<FileEdit>, EditError> {
    let text = match std::fs::read_to_string(hook) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(EditError::Io(e)),
    };
    let rest = remove_block(&text).map_err(|e| EditError::NeedsManual {
        file: hook.to_path_buf(),
        reason: e.describe(hook),
        snippet: String::new(),
    })?;
    if rest == text {
        return Ok(None);
    }
    let after = if created && (rest.trim().is_empty() || rest == NEW_HOOK) {
        None
    } else {
        Some(rest)
    };
    Ok(Some(FileEdit {
        path: hook.to_path_buf(),
        before: Some(text),
        after,
    }))
}
