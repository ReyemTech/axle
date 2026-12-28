//! `axl install --git-guard` and its undo: the git pre-commit and pre-push guards for the
//! repository the command runs in (see `install::git_guard`). Writes go through
//! `install::apply`, so an existing hook is backed up (`pre-commit.axl-backup-<stamp>`) before it changes, and every
//! hook is recorded in the install manifest for `axl uninstall`.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::client::{AxlDir, ClientError};
use crate::install::{EditError, GitGuardEntry, Manifest, Plan, apply, git_guard, render_diff};

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

const AUTO_CHECK_SCRIPT: &str = "trap 'if [ \"$(cat \"$2\" 2>/dev/null)\" = \"$$\" ]; then rm -f \"$2\"; fi' EXIT; echo $$ > \"$2\"; \"$1\" check";

/// Starts a detached, fail-open `axl check` when this push contains the local HEAD of a
/// branch with its matching acceptance spec. A later push replaces the prior check process.
pub fn auto_check_after_push(home: &Path, cwd: &Path, axl: &Path, input: &str) {
    if std::env::var("AXL_NO_AUTO_CHECK").as_deref() == Ok("1") {
        return;
    }
    let Ok(root) = crate::check::git::root(cwd) else {
        return;
    };
    let Ok(branch) = crate::check::git::branch(&root).ok_or(()) else {
        return;
    };
    let Some(short) = check_task_short_id(&branch) else {
        return;
    };
    if !root
        .join(crate::check::specs::SPECS_DIR)
        .join(format!("axl-{short}.toml"))
        .is_file()
    {
        return;
    }
    let Ok(head_output) = std::process::Command::new("git")
        .arg("rev-parse")
        .arg("HEAD")
        .current_dir(&root)
        .output()
    else {
        return;
    };
    if !head_output.status.success() {
        return;
    }
    let head = String::from_utf8_lossy(&head_output.stdout)
        .trim()
        .to_ascii_lowercase();
    let pushed = input
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _local_ref = fields.next()?;
            let local_sha = fields.next()?;
            let remote_ref = fields.next()?;
            (remote_ref == format!("refs/heads/{branch}")).then_some(local_sha.to_ascii_lowercase())
        })
        .any(|sha| sha == head);
    if !pushed || head.is_empty() {
        return;
    }
    let log_dir = home.join(".axl/logs");
    if std::fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    let pid_path = check_pid_path(home, &root, &branch);
    let marker = pid_path
        .file_stem()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("check-"));
    if let (Some(marker), Some(pid)) = (
        marker,
        std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok()),
    ) {
        // Stop the prior process group, including a `cargo test` child launched by axl.
        // Confirm the PID still belongs to our detached launcher before signaling: after an
        // unclean shutdown, the kernel may reuse a stale PID for an unrelated process group.
        if process_command(pid).is_some_and(|args| process_args_match_check(&args, marker)) {
            let _ = unsafe { libc::kill(-pid, libc::SIGTERM) };
        }
    }
    let Ok(log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("check.log"))
    else {
        return;
    };
    let Ok(err) = log.try_clone() else {
        return;
    };
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(AUTO_CHECK_SCRIPT)
        .arg(format!("axl-auto-check-{}", marker.unwrap_or_default()))
        .arg(axl)
        .arg(&pid_path)
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err))
        .process_group(0);
    let _ = command.spawn();
}

fn process_command(pid: i32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn process_args_match_check(args: &str, marker: &str) -> bool {
    let expected = format!("axl-auto-check-{marker}");
    args.split_once(AUTO_CHECK_SCRIPT)
        .is_some_and(|(prefix, suffix)| {
            prefix.ends_with(" -c ")
                && suffix.strip_prefix(' ').is_some_and(|argv0| {
                    argv0.starts_with(&expected) && argv0[expected.len()..].starts_with(' ')
                })
        })
}

/// The process to replace is shared only by checks for this worktree and branch.
fn check_pid_path(home: &Path, root: &Path, branch: &str) -> std::path::PathBuf {
    let key = format!("{}\n{branch}", root.to_string_lossy());
    let digest = Sha256::digest(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("");
    home.join(".axl/logs").join(format!("check-{digest}.pid"))
}

/// Finds a task short id at a branch-name boundary, allowing a descriptive suffix.
fn check_task_short_id(branch: &str) -> Option<&str> {
    branch.match_indices("axl-").find_map(|(offset, _)| {
        let before = branch[..offset].chars().next_back();
        if before.is_some_and(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let rest = branch.get(offset + 4..)?;
        let id = rest.get(..8)?;
        let boundary = rest.get(8..).and_then(|tail| tail.chars().next());
        (id.bytes().all(|b| b.is_ascii_hexdigit())
            && boundary.is_none_or(|c| matches!(c, '-' | '_' | '.' | '/')))
        .then_some(id)
    })
}

/// Installs (or refreshes) the guard in the repository `cwd` is in, pointing at `axl`. With
/// `dry_run`, prints the diff and writes nothing.
pub fn install_git_guard(
    home: &Path,
    cwd: &Path,
    axl: &Path,
    dry_run: bool,
    now: OffsetDateTime,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    // Never save over a manifest that could not be read: it is the only record.
    let mut manifest = Manifest::load(&dir).map_err(|e| usage(e.to_string()))?;
    let hooks = git_guard::hooks_dir(cwd).map_err(usage)?;
    // Both hooks are planned before anything is written: one that cannot take its block
    // leaves the other untouched too.
    let mut planned = Vec::new();
    for name in git_guard::HOOKS {
        let hook = hooks.join(name);
        let (edit, created) = git_guard::plan_install(&hook, axl).map_err(|e| match e {
            EditError::NeedsManual { .. } => usage(e.to_string()),
            EditError::Io(e) => ClientError::Io(e),
        })?;
        planned.push((hook, edit, created));
    }
    if dry_run {
        let plan = Plan {
            edits: planned.iter().map(|(_, e, _)| e.clone()).collect(),
            links: Vec::new(),
            notes: Vec::new(),
        };
        let _ = write!(out, "{}", render_diff(&plan));
        let _ = writeln!(out, "dry run: nothing written");
        return Ok(());
    }
    for (hook, edit, created) in planned {
        let changed = edit.before != edit.after;
        let chained = edit.before.is_some() && !created;
        apply(
            &Plan {
                edits: vec![edit],
                links: Vec::new(),
                notes: Vec::new(),
            },
            now,
        )?;
        if created {
            // A new file is written 0644; git only runs an executable hook.
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        }
        // A guard already recorded keeps its first record (whether the guard created the file).
        manifest.record_git_guard(GitGuardEntry {
            hook: hook.clone(),
            created,
        });
        manifest.save(&dir)?;
        let what = match (changed, chained) {
            (false, _) => "already installed",
            (true, true) => "installed, chained before the existing hook",
            (true, false) => "installed",
        };
        let _ = writeln!(out, "Git guard: {what} ({})", hook.display());
    }
    let _ = writeln!(
        out,
        "It warns when staged files are reserved by other live work, or when another agent's \
         follow-up is fixing the branch's PR, and never blocks a commit or push."
    );
    Ok(())
}

/// Removes every recorded guard: takes the block out of each hook (deleting a hook the guard
/// created), backing up a hook it changes, and drops the record. Returns a line per hook; a
/// hook that could not be changed keeps its record and is reported as the error.
pub fn uninstall_git_guards(
    home: &Path,
    now: OffsetDateTime,
    out: &mut dyn Write,
) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let mut manifest = Manifest::load(&dir).map_err(|e| usage(e.to_string()))?;
    let mut first_problem = None;
    for g in manifest.git_guards.clone() {
        let result = git_guard::plan_uninstall(&g.hook, g.created).and_then(|edit| {
            let Some(edit) = edit else {
                return Ok(false);
            };
            if edit.after.is_none() {
                // Axle's own file, holding nothing else: deleted outright, no backup.
                match std::fs::remove_file(&edit.path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                return Ok(true);
            }
            apply(
                &Plan {
                    edits: vec![edit],
                    links: Vec::new(),
                    notes: Vec::new(),
                },
                now,
            )?;
            Ok(true)
        });
        match result {
            Ok(changed) => {
                manifest.git_guards.retain(|x| x.hook != g.hook);
                manifest.persist(&dir)?;
                let _ = writeln!(
                    out,
                    "Git guard: {} ({})",
                    if changed {
                        "removed"
                    } else {
                        "nothing to remove"
                    },
                    g.hook.display()
                );
            }
            Err(e) => {
                let msg = format!("Git guard ({}): {e}", g.hook.display());
                let _ = writeln!(out, "needs manual step: {msg}");
                first_problem.get_or_insert(msg);
            }
        }
    }
    match first_problem {
        None => Ok(()),
        Some(m) => Err(usage(m)),
    }
}

#[cfg(test)]
mod auto_check_tests {
    use super::{check_pid_path, process_args_match_check};
    use std::path::Path;

    #[test]
    fn check_pid_path_is_shared_only_by_the_same_worktree_and_branch() {
        let home = Path::new("/home/agent");
        let repo = Path::new("/work/repo");
        let pid = check_pid_path(home, repo, "fix/axl-12345678-check");

        assert_eq!(pid, check_pid_path(home, repo, "fix/axl-12345678-check"));
        assert_ne!(pid, check_pid_path(home, repo, "fix/axl-87654321-check"));
        assert_ne!(
            pid,
            check_pid_path(home, Path::new("/work/other"), "fix/axl-12345678-check")
        );
    }

    #[test]
    fn only_signals_a_process_with_the_expected_check_marker() {
        let marker = "a1b2c3d4";

        assert!(process_args_match_check(
            "/bin/sh -c trap 'if [ \"$(cat \"$2\" 2>/dev/null)\" = \"$$\" ]; then rm -f \"$2\"; fi' EXIT; echo $$ > \"$2\"; \"$1\" check axl-auto-check-a1b2c3d4 /axl /logs/check-a1b2c3d4.pid",
            marker
        ));
        assert!(!process_args_match_check(
            "/usr/bin/unrelated-worker axl-auto-check-a1b2c3d4",
            marker
        ));
        assert!(!process_args_match_check(
            "/bin/sh -c trap /axl /logs/check-deadbeef.pid axl-auto-check-deadbeef",
            marker
        ));
    }
}
