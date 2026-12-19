//! The diff `axl check` runs on: files changed since the merge-base of `HEAD` with the
//! default branch, committed or not, plus untracked files git does not ignore.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The diff to check.
#[derive(Debug, Clone)]
pub struct Diff {
    pub head: String,
    pub base: String,
    pub base_ref: String,
    /// Paths relative to the repository root, sorted, each once.
    pub changed_files: Vec<String>,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            err.lines().next().unwrap_or("failed").trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// The repository root `dir` is in, or an error when it is not in a git work tree.
pub fn root(dir: &Path) -> Result<PathBuf, String> {
    git(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// The checked-out branch's short name; `None` on a detached `HEAD`.
pub fn branch(root: &Path) -> Option<String> {
    git(root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .ok()
        .filter(|b| !b.is_empty())
}

/// Whether the working tree differs from `HEAD` (changes or untracked files git does not
/// ignore); `true` when git cannot tell.
pub fn dirty(root: &Path) -> bool {
    git(root, &["status", "--porcelain"]).map_or(true, |s| !s.is_empty())
}

/// The default branch to diff against: `origin/HEAD`'s target, else the first of
/// `origin/main`, `origin/master`, `main`, `master` that exists.
pub fn default_branch(root: &Path) -> Result<String, String> {
    if let Ok(r) = git(
        root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) && !r.is_empty()
    {
        return Ok(r);
    }
    ["origin/main", "origin/master", "main", "master"]
        .into_iter()
        .find(|r| {
            git(
                root,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{r}^{{commit}}"),
                ],
            )
            .is_ok()
        })
        .map(str::to_string)
        .ok_or_else(|| "no default branch (origin/HEAD, main or master) found".to_string())
}

/// The diff of `root`'s `HEAD` and working tree against the merge-base with the default branch.
pub fn diff(root: &Path) -> Result<Diff, String> {
    let base_ref = default_branch(root)?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let base = git(root, &["merge-base", "HEAD", &base_ref])?;
    // `-z` so names with spaces or newlines arrive whole; a rename lists both names.
    let tracked = git(root, &["diff", "--name-only", "-z", "--no-renames", &base])?;
    let untracked = git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut changed_files: Vec<String> = tracked
        .split('\0')
        .chain(untracked.split('\0'))
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .collect();
    changed_files.sort();
    changed_files.dedup();
    Ok(Diff {
        head,
        base,
        base_ref,
        changed_files,
    })
}

/// The patch from `base` to the working tree, for `ask` rules. shortcut: untracked files are
/// not in it (only in the changed-file list); a check on a committed tree sees everything.
pub fn patch(root: &Path, base: &str) -> Result<String, String> {
    git(
        root,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            base,
        ],
    )
}
