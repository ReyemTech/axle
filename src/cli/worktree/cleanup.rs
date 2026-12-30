//! `axl worktree cleanup preview|run`: one decision per linked worktree, made the same way
//! for both. A worktree is removed only when it is Axle's (its `axle-worktree.json`, or a
//! task workspace naming exactly this host, path and branch), the server's evidence names
//! one task for it, that task is done or its PR for the branch merged (or it has been idle
//! past `worktree.cleanup.idle_days`), no live lease holds it, and it has no local changes.
//! Anything unclear is kept, with the reason. Removal is `git worktree remove` without
//! `--force`; a local branch is deleted only with git's old-OID guard, when a merged PR of
//! the project's repository has exactly that branch and head.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::shared::worktree::{Evidence, EvidenceTask, MAX_NAMES};

use super::{METADATA_FILE, Metadata, git, git_z};

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Default)]
struct Entry {
    path: PathBuf,
    head: Option<String>,
    /// Short name; `None` when detached.
    branch: Option<String>,
    bare: bool,
    locked: bool,
    prunable: bool,
}

fn list(root: &Path) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    let mut cur: Option<Entry> = None;
    for field in git_z(root, &["worktree", "list", "--porcelain", "-z"], &[])?
        .into_iter()
        .chain([String::new()])
    {
        if let Some(p) = field.strip_prefix("worktree ") {
            out.extend(cur.take());
            cur = Some(Entry {
                // Canonical, so it compares with the current checkout and recorded paths.
                path: std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)),
                ..Entry::default()
            });
            continue;
        }
        let Some(e) = cur.as_mut() else { continue };
        if let Some(h) = field.strip_prefix("HEAD ") {
            e.head = Some(h.to_string());
        } else if let Some(b) = field.strip_prefix("branch ") {
            e.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        } else if field == "bare" {
            e.bare = true;
        } else if field == "locked" || field.starts_with("locked ") {
            e.locked = true;
        } else if field == "prunable" || field.starts_with("prunable ") {
            e.prunable = true;
        }
    }
    out.extend(cur);
    Ok(out)
}

/// The `axl-xxxxxxxx` short ids in `s`.
fn short_ids_in(s: &str) -> Vec<String> {
    let b = s.as_bytes();
    (0..b.len())
        .filter(|&i| b[i..].starts_with(b"axl-") && b.len() >= i + 12)
        .filter(|&i| b[i + 4..i + 12].iter().all(u8::is_ascii_hexdigit))
        .filter(|&i| b.get(i + 12).is_none_or(|c| !c.is_ascii_hexdigit()))
        .map(|i| s[i..i + 12].to_ascii_lowercase())
        .collect()
}

fn metadata(wt: &Path) -> Option<Metadata> {
    let dir = git(wt, &["rev-parse", "--absolute-git-dir"]).ok()?;
    let body = std::fs::read(Path::new(&dir).join(METADATA_FILE)).ok()?;
    serde_json::from_slice::<Metadata>(&body)
        .ok()
        .filter(|m| m.managed)
}

/// Why `wt` has local changes run would lose, if it has any: staged, unstaged or untracked
/// files, or ignored files other than the copies (unchanged) and links `axl worktree add`
/// made.
fn local_changes(wt: &Path, meta: Option<&Metadata>) -> Option<String> {
    let fields = match git_z(
        wt,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=normal",
        ],
        &[],
    ) {
        Ok(f) => f,
        Err(e) => return Some(format!("cannot read its status ({e})")),
    };
    let linked = |p: &str| {
        meta.is_some_and(|m| m.linked.iter().any(|l| l == p))
            && std::fs::symlink_metadata(wt.join(p)).is_ok_and(|m| m.file_type().is_symlink())
    };
    let copied_unchanged = |p: &str| {
        meta.is_some_and(|m| {
            m.copied.iter().any(|c| c == p)
                && matches!(
                    (std::fs::read(wt.join(p)), std::fs::read(m.source.join(p))),
                    (Ok(a), Ok(b)) if a == b
                )
        })
    };
    for f in &fields {
        let (xy, path) = (f.get(..2).unwrap_or(""), f.get(3..).unwrap_or(""));
        let bare = path.trim_end_matches('/');
        match xy {
            "??" if linked(bare) => {}
            "??" => return Some(format!("untracked file {path}")),
            "!!" if linked(bare) || copied_unchanged(path) => {}
            // A wholly ignored directory holding copies: judge its files one by one (only
            // then, so a large ignored tree like `target/` is not listed file by file).
            "!!" if path.ends_with('/')
                && meta.is_some_and(|m| m.copied.iter().any(|c| c.starts_with(path))) =>
            {
                let files = match git_z(
                    wt,
                    &[
                        "ls-files",
                        "-z",
                        "--others",
                        "--ignored",
                        "--exclude-standard",
                        "--",
                        path,
                    ],
                    &[],
                ) {
                    Ok(f) => f,
                    Err(e) => return Some(format!("cannot list {path} ({e})")),
                };
                if let Some(f) = files.iter().find(|f| !linked(f) && !copied_unchanged(f)) {
                    return Some(format!("local-only ignored file {f}"));
                }
            }
            "!!" => return Some(format!("local-only ignored file {path}")),
            _ => return Some(format!("uncommitted changes ({path})")),
        }
    }
    None
}

fn parse_time(s: &str) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
}

/// What happens to one worktree.
struct Decision {
    path: PathBuf,
    branch: Option<String>,
    task: Option<String>,
    remove: bool,
    reason: String,
    /// For a worktree to remove with a branch: the branch's OID to delete it at, or why not.
    branch_delete: Option<Result<String, String>>,
    meta: Option<Metadata>,
}

/// Everything a decision reads besides the worktree itself.
struct Context<'a> {
    host: &'a str,
    primary: &'a Path,
    current: &'a Path,
    default_branch: Option<&'a str>,
    idle_days: Option<u32>,
    now: time::OffsetDateTime,
    evidence: &'a Result<Evidence, String>,
}

fn decide(e: &Entry, cx: &Context<'_>) -> Decision {
    let mut d = Decision {
        path: e.path.clone(),
        branch: e.branch.clone(),
        task: None,
        remove: false,
        reason: String::new(),
        branch_delete: None,
        meta: None,
    };
    let keep = |mut d: Decision, why: String| {
        d.reason = why;
        d
    };
    if e.path == cx.primary || e.bare {
        return keep(d, "primary checkout".into());
    }
    if e.path == cx.current {
        return keep(d, "current worktree".into());
    }
    if e.locked {
        return keep(d, "locked (git worktree lock)".into());
    }
    if e.prunable || !e.path.is_dir() {
        return keep(
            d,
            "missing on disk; `git worktree prune` clears its record".into(),
        );
    }
    let Some(branch) = e.branch.clone() else {
        return keep(d, "detached HEAD".into());
    };
    if Some(branch.as_str()) == cx.default_branch || branch == "main" || branch == "master" {
        return keep(d, "default branch".into());
    }
    let meta = metadata(&e.path);
    d.meta = meta.clone();
    if let Some(m) = &meta {
        d.task = Some(m.short_id.clone());
        if m.branch != branch {
            return keep(
                d,
                format!("mismatch: on {branch}, but created on {}", m.branch),
            );
        }
        if m.path != e.path {
            return keep(d, format!("mismatch: created at {}", m.path.display()));
        }
    }
    let ev = match cx.evidence {
        Ok(ev) => ev,
        Err(why) => return keep(d, format!("no evidence ({why})")),
    };
    if ev.project.is_none() {
        return keep(
            d,
            "no evidence (no Axle project for this repository)".into(),
        );
    }
    let path = e.path.to_string_lossy();
    let exact = |t: &&EvidenceTask| {
        t.workspace.as_ref().is_some_and(|w| {
            w.host == cx.host && w.path == path && w.branch.as_deref() == Some(&branch)
        })
    };
    let task = match &meta {
        Some(m) => match ev.tasks.iter().find(|t| t.short_id == m.short_id) {
            Some(t) => t,
            None => return keep(d, format!("no evidence for task {}", m.short_id)),
        },
        None => {
            let found: Vec<_> = ev.tasks.iter().filter(exact).collect();
            match found[..] {
                [t] => t,
                [] => {
                    return keep(
                        d,
                        "unknown: not made by axl worktree add, and no task workspace names this host, path and branch".into(),
                    );
                }
                _ => {
                    return keep(
                        d,
                        format!(
                            "ambiguous: tasks {} all name this workspace",
                            found
                                .iter()
                                .map(|t| t.short_id.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    );
                }
            }
        }
    };
    d.task = Some(task.short_id.clone());
    let repo = ev.repository.as_deref();
    let pr_on_branch = |t: &EvidenceTask| {
        t.prs.iter().any(|p| {
            p.branch.as_deref() == Some(&branch)
                && repo.is_some_and(|r| p.repository.eq_ignore_ascii_case(r))
        })
    };
    // On this host the task's workspace must be this worktree, unless one of the task's own
    // PRs has this branch as its head (stacked branches, each in its own worktree); elsewhere
    // it is another machine's checkout and says nothing about this one.
    if let Some(w) = &task.workspace
        && w.host == cx.host
        && (w.path != path || w.branch.as_deref() != Some(&branch))
        && !pr_on_branch(task)
    {
        return keep(
            d,
            format!(
                "mismatch: task {} records {} on {}",
                task.short_id,
                w.path,
                w.branch.as_deref().unwrap_or("no branch")
            ),
        );
    }
    let others: Vec<&str> = ev
        .tasks
        .iter()
        .filter(|t| t.id != task.id)
        .filter(|t| {
            pr_on_branch(t)
                || t.workspace.as_ref().is_some_and(|w| {
                    w.host == cx.host && (w.path == path || w.branch.as_deref() == Some(&branch))
                })
        })
        .map(|t| t.short_id.as_str())
        .collect();
    if !others.is_empty() {
        return keep(
            d,
            format!(
                "ambiguous: task {} also names this worktree or branch",
                others.join(", ")
            ),
        );
    }
    if task.lease_live {
        return keep(
            d,
            format!("task {} is held with a live lease", task.short_id),
        );
    }
    let merged = task.prs.iter().any(|p| {
        p.merged
            && p.branch.as_deref() == Some(&branch)
            && repo.is_some_and(|r| p.repository.eq_ignore_ascii_case(r))
    });
    let why = if task.status == "done" {
        format!("task {} is done", task.short_id)
    } else if merged {
        format!("task {}'s PR for {branch} merged", task.short_id)
    } else {
        let Some(days) = cx.idle_days else {
            return keep(
                d,
                format!(
                    "task {} is {}; idle cleanup is off (worktree.cleanup.idle_days)",
                    task.short_id, task.status
                ),
            );
        };
        let head_time = git(&e.path, &["log", "-1", "--format=%cI"])
            .ok()
            .and_then(|s| parse_time(&s));
        let last = [
            parse_time(&task.last_activity_at),
            head_time,
            meta.as_ref().map(|m| m.created_at),
        ]
        .into_iter()
        .flatten()
        .max();
        let Some(last) = last else {
            return keep(d, "no activity time to measure idleness".into());
        };
        let idle = (cx.now - last).whole_days();
        if idle < i64::from(days) {
            return keep(
                d,
                format!(
                    "task {} is {}; idle {idle} of {days} days",
                    task.short_id, task.status
                ),
            );
        }
        format!(
            "task {} is {}, idle {idle} days (over {days})",
            task.short_id, task.status
        )
    };
    if let Some(change) = local_changes(&e.path, meta.as_ref()) {
        return keep(d, format!("{why}, but it has {change}"));
    }
    d.remove = true;
    d.reason = why;
    d.branch_delete = Some(branch_check(&e.path, &branch, task, repo, cx));
    d
}

/// The OID to delete `branch` at, or why it stays.
fn branch_check(
    wt: &Path,
    branch: &str,
    task: &EvidenceTask,
    repo: Option<&str>,
    cx: &Context<'_>,
) -> Result<String, String> {
    if Some(branch) == cx.default_branch {
        return Err("default branch".into());
    }
    let repo = repo.ok_or("the project names no repository")?;
    let oid = git(
        wt,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )
    .map_err(|_| "no such local branch".to_string())?;
    let merged: Vec<_> = task
        .prs
        .iter()
        .filter(|p| {
            p.merged
                && p.branch.as_deref() == Some(branch)
                && p.repository.eq_ignore_ascii_case(repo)
        })
        .collect();
    if merged.is_empty() {
        return Err(format!("no merged PR of {repo} has head branch {branch}"));
    }
    match merged
        .iter()
        .find(|p| p.head_sha.as_deref() == Some(oid.as_str()))
    {
        // As `delete_branch` will see it once this worktree is gone.
        Some(_) if oid.len() == 40 || oid.len() == 64 => {
            if branch_in_use(cx.primary, branch, Some(wt))? {
                return Err("checked out in another worktree".into());
            }
            Ok(oid)
        }
        _ => Err(format!(
            "its head {} is not the merged PR's head {}",
            &oid[..oid.len().min(12)],
            merged
                .iter()
                .filter_map(|p| p.head_sha.as_deref())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

async fn fetch(
    root: &Path,
    shorts: &[String],
    branches: &[String],
    paths: &[String],
) -> Result<Evidence, String> {
    let server = crate::cli::check_client::for_repo(root, Duration::from_secs(10))?;
    let mut url = url::Url::parse(&format!("{}/v1/worktree/evidence", server.url))
        .map_err(|e| format!("bad server URL: {e}"))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("host", &server.host);
        if let Some(p) = &server.project {
            q.append_pair("project_key", p);
        }
        if let Some(f) = &server.folder {
            q.append_pair("folder", f);
        }
        for s in shorts.iter().take(MAX_NAMES) {
            q.append_pair("short_id", s);
        }
        for b in branches.iter().take(MAX_NAMES) {
            q.append_pair("branch", b);
        }
        for p in paths.iter().take(MAX_NAMES) {
            q.append_pair("path", p);
        }
    }
    let res = server
        .client
        .get(url)
        .bearer_auth(&server.token)
        .send()
        .await
        .map_err(|e| format!("axle server unreachable: {}", e.without_url()))?;
    if !res.status().is_success() {
        return Err(format!("axle server answered {}", res.status()));
    }
    res.json()
        .await
        .map_err(|e| format!("bad reply: {}", e.without_url()))
}

fn fail(why: &str) -> ExitCode {
    eprintln!("axl worktree cleanup: {why}");
    ExitCode::FAILURE
}

pub(super) async fn run(apply: bool) -> ExitCode {
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => return fail(&format!("no working directory ({e})")),
    };
    let current = match crate::check::git::root(&cwd)
        .and_then(|r| std::fs::canonicalize(&r).map_err(|e| format!("{}: {e}", r.display())))
    {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let (config, _) = match super::load(&current) {
        Ok(c) => c,
        Err(errs) => return fail(&errs.join("; ")),
    };
    let entries = match list(&current) {
        Ok(l) => l,
        Err(e) => return fail(&e),
    };
    // git lists the main worktree first.
    let Some(primary) = entries.first().map(|e| e.path.clone()) else {
        return fail("git lists no worktrees");
    };
    let default_branch = crate::check::git::default_branch(&current)
        .ok()
        .map(|b| b.strip_prefix("origin/").unwrap_or(&b).to_string());
    let host = crate::client::host_from_process();

    let mut shorts = Vec::new();
    let mut branches = Vec::new();
    let mut paths = Vec::new();
    for e in entries.iter().skip(1).filter(|e| e.path != current) {
        paths.push(e.path.to_string_lossy().into_owned());
        if let Some(m) = metadata(&e.path) {
            shorts.push(m.short_id);
        }
        shorts.extend(short_ids_in(&e.path.to_string_lossy()));
        if let Some(b) = &e.branch {
            shorts.extend(short_ids_in(b));
            branches.push(b.clone());
        }
    }
    shorts.sort();
    shorts.dedup();
    let evidence = if paths.is_empty() {
        Ok(Evidence::default())
    } else {
        fetch(&current, &shorts, &branches, &paths).await
    };
    let cx = Context {
        host: &host,
        primary: &primary,
        current: &current,
        default_branch: default_branch.as_deref(),
        idle_days: config.cleanup.idle_days,
        now: time::OffsetDateTime::now_utc(),
        evidence: &evidence,
    };
    let decisions: Vec<Decision> = entries.iter().map(|e| decide(e, &cx)).collect();

    if !apply {
        println!("axl worktree cleanup preview: nothing is changed");
    }
    let mut failed = false;
    for d in &decisions {
        let label = format!(
            "{} [{}]{}",
            d.path.display(),
            d.branch.as_deref().unwrap_or("detached"),
            d.task.as_ref().map(|t| format!(" {t}")).unwrap_or_default()
        );
        if !d.remove {
            println!(
                "{} {label}: {}",
                if apply { "kept   " } else { "keep   " },
                d.reason
            );
            continue;
        }
        if !apply {
            println!("remove  {label}: {}", d.reason);
            if let (Some(b), Some(bd)) = (&d.branch, &d.branch_delete) {
                match bd {
                    Ok(oid) => println!("  branch {b}: would delete (merged PR head {oid})"),
                    Err(why) => println!("  branch {b}: keep ({why})"),
                }
            }
            continue;
        }
        match remove(&primary, d) {
            Ok(()) => println!("removed {label}: {}", d.reason),
            Err(why) => {
                failed = true;
                println!("kept    {label}: {}, but {why}", d.reason);
                continue;
            }
        }
        if let (Some(b), Some(bd)) = (&d.branch, &d.branch_delete) {
            match bd
                .clone()
                .and_then(|oid| delete_branch(&primary, b, &oid).map(|()| oid))
            {
                Ok(oid) => println!("  branch {b}: deleted (was {oid})"),
                Err(why) => println!("  branch {b}: kept ({why})"),
            }
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Unlinks the shared-dir links first (never following them), then `git worktree remove`
/// without `--force`; if git refuses, the links are put back.
fn remove(primary: &Path, d: &Decision) -> Result<(), String> {
    let mut unlinked = Vec::new();
    for l in d.meta.iter().flat_map(|m| &m.linked) {
        let p = d.path.join(l);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            let target = std::fs::read_link(&p).map_err(|e| format!("link {l}: {e}"))?;
            std::fs::remove_file(&p).map_err(|e| format!("unlink {l}: {e}"))?;
            unlinked.push((p, target));
        }
    }
    let path = d.path.to_string_lossy();
    git(primary, &["worktree", "remove", &path]).inspect_err(|_| {
        for (p, target) in &unlinked {
            let _ = std::os::unix::fs::symlink(target, p);
        }
    })?;
    Ok(())
}

/// Whether a worktree other than `except` has `branch` out, or is rebasing or bisecting it
/// (git lists those as detached). Rebase `--update-refs` targets are not seen.
fn branch_in_use(primary: &Path, branch: &str, except: Option<&Path>) -> Result<bool, String> {
    let full = format!("refs/heads/{branch}");
    let read = |p: PathBuf| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
    };
    Ok(list(primary)?
        .iter()
        .filter(|e| Some(e.path.as_path()) != except)
        .any(|e| {
            if e.branch.as_deref() == Some(branch) {
                return true;
            }
            if e.bare || e.prunable {
                return false;
            }
            let Ok(dir) = git(&e.path, &["rev-parse", "--absolute-git-dir"]) else {
                return false;
            };
            let dir = PathBuf::from(dir);
            ["rebase-merge/head-name", "rebase-apply/head-name"]
                .iter()
                .any(|f| read(dir.join(f)).as_deref() == Some(full.as_str()))
                || read(dir.join("BISECT_START")).as_deref() == Some(branch)
        }))
}

/// Deletes `refs/heads/<branch>` only while it is still `oid` and no worktree has it out.
fn delete_branch(primary: &Path, branch: &str, oid: &str) -> Result<(), String> {
    if branch_in_use(primary, branch, None)? {
        return Err("checked out in another worktree".into());
    }
    git(
        primary,
        &["update-ref", "-d", &format!("refs/heads/{branch}"), oid],
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    #[test]
    fn short_ids_are_found_whole() {
        assert_eq!(
            super::short_ids_in("feat/axl-1234abcd-x and axl-1234abcde and AXL-0"),
            vec!["axl-1234abcd"]
        );
    }
}
