//! `axl worktree add <short id>`: a linked git worktree for a task, prepared from this
//! checkout. It copies the local ignored files the repository selects (`.worktreeinclude`
//! and `worktree.include` in `.axle/config.toml`) and symlinks the heavy directories it
//! names in `worktree.shared_dirs`. Every input is checked before anything is created: a
//! path that leaves the repository, goes through `.git` or a symlink, or would overwrite
//! something refuses the whole command. Once the worktree exists, a copy or link that cannot
//! be made is reported and the rest stays in place; nothing is force-removed.
//!
//! What it made is recorded in the worktree's own git dir (`axle-worktree.json`), so a later
//! cleanup knows the worktree is Axle's and which paths are copies or links. The settings
//! here are repo-local: the server accepts the `[worktree]` table in `.axle/config.toml`
//! (see [`parse_table`]) but never turns it into settings.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

use serde::{Deserialize, Serialize};

mod cleanup;

/// The repo-local config file holding the `[worktree]` table.
pub const CONFIG_FILE: &str = ".axle/config.toml";
/// Gitignore-style patterns of ignored files to copy into a new worktree.
pub const INCLUDE_FILE: &str = ".worktreeinclude";
/// The metadata file in a managed worktree's git dir.
pub const METADATA_FILE: &str = "axle-worktree.json";
/// Where new worktrees go by default, under the main checkout.
pub const DEFAULT_DIR: &str = ".worktrees";

#[derive(Debug, clap::Args)]
pub struct WorktreeArgs {
    #[command(subcommand)]
    pub command: WorktreeCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum WorktreeCommand {
    /// Create a linked worktree for a task: `.worktrees/<short id>` under the main checkout
    /// on a new branch `<short id>` from the default branch, with the ignored files
    /// `.worktreeinclude` selects copied and `worktree.shared_dirs` symlinked
    Add(AddArgs),
    /// Remove worktrees whose task is done or merged (or idle past
    /// `worktree.cleanup.idle_days`), keeping anything with local changes, a live lease or
    /// unclear evidence; `preview` changes nothing
    Cleanup(CleanupArgs),
}

#[derive(Debug, clap::Args)]
pub struct CleanupArgs {
    #[command(subcommand)]
    pub command: CleanupCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum CleanupCommand {
    /// Say what `run` would remove or keep, and why; changes nothing
    Preview,
    /// Remove the eligible worktrees (never with --force) and the local branches a merged
    /// PR's exact head matches
    Run,
}

#[derive(Debug, clap::Args)]
pub struct AddArgs {
    /// The task's short id (`axl-xxxxxxxx`)
    pub short_id: String,
    /// Where to create the worktree (default: .worktrees/<short id> under the main checkout)
    #[arg(long)]
    pub path: Option<PathBuf>,
    /// The branch to check out: a new one is created; an existing one is checked out as is
    /// (default: <short id>)
    #[arg(long)]
    pub branch: Option<String>,
    /// The commit a new branch starts from (default: the default branch, e.g. origin/main)
    #[arg(long)]
    pub base: Option<String>,
}

/// The `[worktree]` table of `.axle/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeConfig {
    /// More `.worktreeinclude` patterns.
    #[serde(default)]
    pub include: Vec<String>,
    /// Ignored directories, relative to the repository root, that new worktrees symlink to.
    #[serde(default)]
    pub shared_dirs: Vec<String>,
    #[serde(default)]
    pub cleanup: CleanupConfig,
}

/// `[worktree.cleanup]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupConfig {
    /// Days without activity after which a managed worktree is a cleanup candidate; `None`
    /// turns idle cleanup off.
    pub idle_days: Option<u32>,
}

/// Parses and checks a `[worktree]` table, with every reason it is refused.
pub fn parse_table(value: &toml::Value) -> Result<WorktreeConfig, Vec<String>> {
    let config: WorktreeConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| vec![format!("worktree: {}", e.message())])?;
    let mut errors = Vec::new();
    for p in &config.include {
        if let Err(why) = check_pattern(p) {
            errors.push(format!("worktree.include {p:?}: {why}"));
        }
    }
    for d in &config.shared_dirs {
        if let Err(why) = check_rel_path(d) {
            errors.push(format!("worktree.shared_dirs {d:?}: {why}"));
        }
    }
    if config.cleanup.idle_days == Some(0) {
        errors.push("worktree.cleanup.idle_days must be at least 1".into());
    }
    if errors.is_empty() {
        Ok(config)
    } else {
        Err(errors)
    }
}

/// A gitignore-style pattern may not name `..` or `.git`.
fn check_pattern(pattern: &str) -> Result<(), String> {
    let p = pattern.trim();
    if p.is_empty() {
        return Err("empty pattern".into());
    }
    let body = p.strip_prefix('!').unwrap_or(p);
    if body.split('/').any(|c| c == ".." || c == ".git") {
        return Err("may not name .. or .git".into());
    }
    Ok(())
}

/// A path relative to the repository root, inside it, and not in `.git`.
fn check_rel_path(path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path.trim_end_matches('/'));
    if path.is_empty() || p.as_os_str().is_empty() {
        return Err("empty path".into());
    }
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(n) if n == ".git" => return Err("may not be in .git".into()),
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            _ => return Err("must be relative and inside the repository".into()),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("must name a directory inside the repository".into());
    }
    Ok(out)
}

/// The `[worktree]` table of `root`'s `.axle/config.toml` (default when there is none), and
/// the patterns of its `.worktreeinclude` and `worktree.include`.
pub fn load(root: &Path) -> Result<(WorktreeConfig, Vec<String>), Vec<String>> {
    let config = match std::fs::read_to_string(root.join(CONFIG_FILE)) {
        Ok(text) => {
            let doc: toml::Table = text
                .parse()
                .map_err(|e: toml::de::Error| vec![format!("{CONFIG_FILE}: {}", e.message())])?;
            match doc.get("worktree") {
                Some(v) => parse_table(v).map_err(|errs| {
                    errs.into_iter()
                        .map(|e| format!("{CONFIG_FILE}: {e}"))
                        .collect::<Vec<_>>()
                })?,
                None => WorktreeConfig::default(),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => WorktreeConfig::default(),
        Err(e) => return Err(vec![format!("{CONFIG_FILE}: {e}")]),
    };
    let mut patterns = Vec::new();
    let mut errors = Vec::new();
    match std::fs::read_to_string(root.join(INCLUDE_FILE)) {
        Ok(text) => {
            for (i, line) in text.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                match check_pattern(line) {
                    Ok(()) => patterns.push(line.to_string()),
                    Err(why) => errors.push(format!("{INCLUDE_FILE}:{}: {line:?}: {why}", i + 1)),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => errors.push(format!("{INCLUDE_FILE}: {e}")),
    }
    patterns.extend(config.include.iter().map(|p| p.trim().to_string()));
    if errors.is_empty() {
        Ok((config, patterns))
    } else {
        Err(errors)
    }
}

/// What `axl worktree add` records in the new worktree's git dir.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metadata {
    pub managed: bool,
    pub short_id: String,
    pub branch: String,
    pub base: Option<String>,
    pub path: PathBuf,
    pub source: PathBuf,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: time::OffsetDateTime,
    /// Ignored files copied, relative to the worktree root.
    pub copied: Vec<String>,
    /// Shared directories symlinked, relative to the worktree root.
    pub linked: Vec<String>,
    /// Copies or links not made, each with why.
    pub failed: Vec<String>,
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
            args.first().copied().unwrap_or_default(),
            err.lines().next().unwrap_or("failed").trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// The NUL-separated paths `git` prints for `args`, with `input` on stdin.
fn git_z(dir: &Path, args: &[&str], input: &[String]) -> Result<Vec<String>, String> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("git: {e}"))?;
    let mut stdin = child.stdin.take().expect("piped");
    let body: Vec<u8> = input
        .iter()
        .flat_map(|p| [p.as_bytes(), b"\0"].concat())
        .collect();
    let writer = std::thread::spawn(move || stdin.write_all(&body));
    let out = child.wait_with_output().map_err(|e| format!("git: {e}"))?;
    let _ = writer.join();
    // check-ignore exits 1 when nothing matched.
    if !out.status.success()
        && !(args.first() == Some(&"check-ignore") && out.status.code() == Some(1))
    {
        return Err(format!(
            "git {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("failed")
                .trim()
        ));
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}

/// Of `paths` (relative to `root`), those git ignores in `root`.
fn ignored(root: &Path, paths: &[String]) -> Result<BTreeSet<String>, String> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    Ok(git_z(root, &["check-ignore", "-z", "--stdin"], paths)?
        .into_iter()
        .collect())
}

/// Whether `rel` resolves inside `root` without passing through a symlink.
fn real_path_inside(root: &Path, rel: &Path) -> bool {
    std::fs::canonicalize(root.join(rel)).is_ok_and(|p| p == root.join(rel))
}

fn valid_name(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with(['.', '-'])
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// What to make in the new worktree, all checked before it exists.
struct Plan {
    copies: Vec<String>,
    links: Vec<String>,
    /// Configured shared dirs absent in the source, skipped.
    missing: Vec<String>,
}

fn plan(root: &Path, config: &WorktreeConfig, patterns: &[String]) -> Result<Plan, Vec<String>> {
    let mut errors = Vec::new();
    let mut links = Vec::new();
    let mut missing = Vec::new();
    for d in &config.shared_dirs {
        let rel = check_rel_path(d).map_err(|why| vec![format!("{d}: {why}")])?;
        let shown = rel.to_string_lossy().into_owned();
        match std::fs::symlink_metadata(root.join(&rel)) {
            Err(_) => missing.push(shown),
            Ok(m) if m.is_dir() && real_path_inside(root, &rel) => links.push(shown),
            Ok(_) => errors.push(format!(
                "shared dir {shown}: not a real directory inside the repository (a symlink or a file)"
            )),
        }
    }
    let ignored_links = ignored(root, &links).map_err(|e| vec![e])?;
    for l in &links {
        if !ignored_links.contains(l) {
            errors.push(format!(
                "shared dir {l}: not ignored by git; only ignored directories are shared"
            ));
        }
    }
    let mut copies = Vec::new();
    if !patterns.is_empty() {
        // With `--ignored`, `-x` patterns are the only exclude rules, so this lists exactly
        // the untracked files matching an include pattern (not the complement).
        let mut args = vec!["ls-files", "-z", "--others", "--ignored"];
        for p in patterns {
            args.extend(["-x", p.as_str()]);
        }
        let candidates = git_z(root, &args, &[]).map_err(|e| vec![e])?;
        // Only what git also ignores under the repository's own rules.
        let really_ignored = ignored(root, &candidates).map_err(|e| vec![e])?;
        for c in candidates
            .into_iter()
            .filter(|c| really_ignored.contains(c))
        {
            let rel = match check_rel_path(&c) {
                Ok(rel) => rel,
                Err(why) => {
                    errors.push(format!("{c}: {why}"));
                    continue;
                }
            };
            if links.iter().any(|l| rel.starts_with(l)) {
                continue; // in a shared dir: the link covers it
            }
            match std::fs::symlink_metadata(root.join(&rel)) {
                Ok(m) if m.is_file() && real_path_inside(root, &rel) => copies.push(c),
                _ => errors.push(format!(
                    "{c}: not a regular file inside the repository (a symlink?); refusing to copy"
                )),
            }
        }
    }
    if errors.is_empty() {
        Ok(Plan {
            copies,
            links,
            missing,
        })
    } else {
        Err(errors)
    }
}

fn copy_new(src: &Path, dest: &Path) -> std::io::Result<()> {
    let mut from = std::fs::File::open(src)?;
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    std::io::copy(&mut from, &mut to)?;
    to.set_permissions(from.metadata()?.permissions())
}

/// Makes the parent of `wt/rel` as real directories inside `wt`, one component at a time.
/// An existing component that is a symlink or not a directory is refused before anything
/// below it is made, so nothing is ever created through a link (the base branch may track one).
fn real_parent(wt: &Path, rel: &Path) -> Result<(), String> {
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    let mut dir = wt.to_path_buf();
    for part in parent.components() {
        dir.push(part);
        let shown = dir.strip_prefix(wt).unwrap_or(&dir).display().to_string();
        let meta = match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir(&dir)
                .and_then(|()| std::fs::symlink_metadata(&dir))
                .map_err(|e| format!("{shown}: {e}"))?,
            other => other.map_err(|e| format!("{shown}: {e}"))?,
        };
        // `symlink_metadata` does not follow links, so a symlink is never `is_dir`.
        if !meta.is_dir() {
            return Err(format!(
                "{shown} is a symlink or not a directory in the new worktree; refusing to create through it"
            ));
        }
    }
    Ok(())
}

fn fail(lines: &[String]) -> ExitCode {
    for l in lines {
        eprintln!("axl worktree add: {l}");
    }
    eprintln!("axl worktree add: nothing created");
    ExitCode::FAILURE
}

pub async fn run(args: WorktreeArgs) -> ExitCode {
    match args.command {
        WorktreeCommand::Add(a) => add(a),
        WorktreeCommand::Cleanup(c) => cleanup::run(matches!(c.command, CleanupCommand::Run)).await,
    }
}

fn add(args: AddArgs) -> ExitCode {
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => return fail(&[format!("no working directory ({e})")]),
    };
    let root = match crate::check::git::root(&cwd)
        .and_then(|r| std::fs::canonicalize(&r).map_err(|e| format!("{}: {e}", r.display())))
    {
        Ok(r) => r,
        Err(e) => return fail(&[e]),
    };
    if !valid_name(&args.short_id) {
        return fail(&[format!(
            "{:?} is not a short id (letters, digits, -, _ and .)",
            args.short_id
        )]);
    }
    let branch = args.branch.clone().unwrap_or_else(|| args.short_id.clone());
    if git(&root, &["check-ref-format", "--branch", &branch]).is_err() {
        return fail(&[format!("{branch:?} is not a valid branch name")]);
    }
    let (config, patterns) = match load(&root) {
        Ok(c) => c,
        Err(errs) => return fail(&errs),
    };
    let path = match &args.path {
        Some(p) => cwd.join(p),
        None => {
            // The main checkout: the parent of the common `.git`, so a run from a linked
            // worktree does not nest.
            let main = git(
                &root,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .ok()
            .map(PathBuf::from)
            .filter(|d| d.file_name().is_some_and(|n| n == ".git"))
            .and_then(|d| d.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| root.clone());
            main.join(DEFAULT_DIR).join(&args.short_id)
        }
    };
    if std::fs::symlink_metadata(&path).is_ok() {
        return fail(&[format!(
            "{} already exists; not overwritten",
            path.display()
        )]);
    }
    let plan = match plan(&root, &config, &patterns) {
        Ok(p) => p,
        Err(errs) => return fail(&errs),
    };
    let path_str = path.to_string_lossy().into_owned();
    let exists = git(
        &root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok();
    let (created, base) = if exists {
        if args.base.is_some() {
            return fail(&[format!(
                "branch {branch} already exists; --base only applies to a new branch"
            )]);
        }
        (git(&root, &["worktree", "add", &path_str, &branch]), None)
    } else {
        let base = match args
            .base
            .clone()
            .map_or_else(|| crate::check::git::default_branch(&root), Ok)
        {
            Ok(b) => b,
            Err(e) => return fail(&[e]),
        };
        (
            git(&root, &["worktree", "add", "-b", &branch, &path_str, &base]),
            Some(base),
        )
    };
    if let Err(e) = created {
        return fail(&[e]);
    }
    let wt = std::fs::canonicalize(&path).unwrap_or(path);
    println!("Created {} on branch {branch}", wt.display());

    let mut failed = Vec::new();
    let mut copied = Vec::new();
    match ignored(&wt, &plan.copies) {
        Err(e) => failed.push(format!("copies: {e}")),
        Ok(still) => {
            for c in &plan.copies {
                let rel = Path::new(c);
                let dest = wt.join(rel);
                let why = if !still.contains(c) {
                    Err("not ignored in the new worktree".to_string())
                } else if std::fs::symlink_metadata(&dest).is_ok() {
                    Err("already exists in the new worktree; not overwritten".to_string())
                } else {
                    real_parent(&wt, rel)
                        .and_then(|()| copy_new(&root.join(rel), &dest).map_err(|e| e.to_string()))
                };
                match why {
                    Ok(()) => copied.push(c.clone()),
                    Err(why) => failed.push(format!("copy {c}: {why}")),
                }
            }
        }
    }
    let mut linked = Vec::new();
    for l in &plan.links {
        let rel = Path::new(l);
        let dest = wt.join(rel);
        let made = if std::fs::symlink_metadata(&dest).is_ok() {
            Err("already exists in the new worktree; not overwritten".to_string())
        } else {
            real_parent(&wt, rel).and_then(|()| {
                std::os::unix::fs::symlink(root.join(rel), &dest).map_err(|e| e.to_string())
            })
        };
        match made {
            Ok(()) => linked.push(l.clone()),
            Err(why) => failed.push(format!("link {l}: {why}")),
        }
    }
    let unignored_links: Vec<_> = match ignored(&wt, &linked) {
        Ok(set) => linked
            .iter()
            .filter(|l| !set.contains(*l))
            .cloned()
            .collect(),
        Err(_) => Vec::new(),
    };

    let meta = Metadata {
        managed: true,
        short_id: args.short_id.clone(),
        branch: branch.clone(),
        base,
        path: wt.clone(),
        source: root.clone(),
        created_at: time::OffsetDateTime::now_utc(),
        copied: copied.clone(),
        linked: linked.clone(),
        failed: failed.clone(),
    };
    match git(&wt, &["rev-parse", "--absolute-git-dir"]) {
        Ok(dir) => {
            let body = serde_json::to_vec_pretty(&meta).expect("serializable");
            if let Err(e) = std::fs::write(Path::new(&dir).join(METADATA_FILE), body) {
                failed.push(format!("metadata: {e}"));
            }
        }
        Err(e) => failed.push(format!("metadata: {e}")),
    }

    println!("Copied {} ignored file(s)", copied.len());
    for c in &copied {
        println!("  {c}");
    }
    println!("Linked {} shared dir(s)", linked.len());
    for l in &linked {
        println!("  {l} -> {}", root.join(l).display());
    }
    for m in &plan.missing {
        println!("Skipped shared dir {m}: not in {}", root.display());
    }
    for l in &unignored_links {
        println!(
            "Warning: link {l} is not ignored in the new worktree (a pattern ending in / does not match a symlink); git sees it as untracked"
        );
    }
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        for f in &failed {
            eprintln!("axl worktree add: {f}");
        }
        eprintln!(
            "axl worktree add: the worktree was created but its setup is incomplete; nothing was removed"
        );
        ExitCode::FAILURE
    }
}
