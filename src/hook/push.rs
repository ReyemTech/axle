//! The push report (PR follow-ups claimable by any agent, step 1): when a PostToolUse shell
//! call ran `git push`, the hook reads the pushed workspace and sends `POST /v1/push` with
//! its branch, the head its remote-tracking ref holds now, and whether anything was left
//! unpushed (commits ahead of that ref, or a dirty tree). The server records it on the tasks
//! the session holds on that branch (`Store::record_push`). Fail-open: anything unreadable
//! sends nothing.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::bridge::workspace::GIT_TIMEOUT;

/// The folder a PostToolUse payload's shell call pushed from, when its command runs
/// `git push`: the payload's `cwd`, moved by a `cd <dir>` before the push or by
/// `git -C <dir>`. `None` for any other tool or command. A Codex argv command
/// (`["bash", "-lc", "<script>"]`) reads its script.
pub fn push_dir(stdin: &str) -> Option<PathBuf> {
    let input: Value = serde_json::from_str(stdin).ok()?;
    let command = match input.pointer("/tool_input/command")? {
        Value::String(s) => s.clone(),
        Value::Array(a) => {
            let argv: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
            match argv.as_slice() {
                [_, flag, script] if flag.starts_with('-') && flag.ends_with('c') => {
                    script.to_string()
                }
                // Already words: quote each so `segments` keeps them whole.
                words => words
                    .iter()
                    .map(|w| format!("'{}'", w.replace('\'', r"'\''")))
                    .collect::<Vec<_>>()
                    .join(" "),
            }
        }
        _ => return None,
    };
    let mut dir = PathBuf::from(input.get("cwd").and_then(Value::as_str).unwrap_or(""));
    for words in segments(&command) {
        if words.first().map(String::as_str) == Some("cd") {
            if let Some(to) = words.get(1) {
                dir = dir.join(to);
            }
            continue;
        }
        // `git` leads the segment, after any `VAR=value` and the `rtk` proxy.
        let mut rest = words
            .iter()
            .map(String::as_str)
            .skip_while(|w| w.contains('=') || *w == "rtk");
        if rest.next() != Some("git") {
            continue;
        }
        let mut at = dir.clone();
        while let Some(w) = rest.next() {
            match w {
                "-C" => at = at.join(rest.next()?),
                "-c" => {
                    rest.next();
                }
                // A dry run pushes nothing.
                "push" if rest.any(|w| w == "--dry-run" || w == "-n") => break,
                "push" => return at.is_absolute().then_some(at),
                w if w.starts_with('-') => {}
                _ => break,
            }
        }
    }
    None
}

/// `command` as simple shell commands (split at `;`, `&`, `|` and newlines), each as its
/// words: single and double quotes and backslash escapes are honoured, nothing is expanded.
fn segments(command: &str) -> Vec<Vec<String>> {
    let mut out = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut chars = command.chars();
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => {
                if let Some(n) = chars.next() {
                    word.get_or_insert_default().push(n);
                }
            }
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() || matches!(c, ';' | '&' | '|') => {
                if let Some(w) = word.take() {
                    out.last_mut().expect("never empty").push(w);
                }
                if !c.is_whitespace() || c == '\n' {
                    out.push(Vec::new());
                }
            }
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    if let Some(w) = word {
        out.last_mut().expect("never empty").push(w);
    }
    out
}

/// What `git status --porcelain=v2 --branch` says: the branch (`None` when detached), its
/// upstream, and whether the tree has any change (untracked files included).
#[derive(Debug, PartialEq, Eq)]
pub struct Status {
    /// The checked-out commit; `None` before the first commit.
    pub oid: Option<String>,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub dirty: bool,
}

pub fn parse_status(out: &str) -> Status {
    let mut s = Status {
        oid: None,
        branch: None,
        upstream: None,
        dirty: false,
    };
    for line in out.lines() {
        if let Some(o) = line.strip_prefix("# branch.oid ") {
            s.oid = (o != "(initial)").then(|| o.to_string());
        } else if let Some(b) = line.strip_prefix("# branch.head ") {
            s.branch = (b != "(detached)").then(|| b.to_string());
        } else if let Some(u) = line.strip_prefix("# branch.upstream ") {
            s.upstream = Some(u.to_string());
        } else if !line.starts_with('#') && !line.is_empty() {
            s.dirty = true;
        }
    }
    s
}

/// One git call in `dir`, its trimmed stdout; `None` on failure or past `GIT_TIMEOUT`.
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let run = tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(GIT_TIMEOUT, run).await.ok()?.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The `POST /v1/push` body (without the session) for the workspace at `dir`, or `None`
/// outside git, on a detached head, or with no remote-tracking ref for the branch. The ref
/// is the branch's same-named upstream, else `origin/<branch>` (a push without `-u` still
/// updates it).
/// `path` is the worktree root, so the server matches the task working there.
pub async fn body(dir: &Path) -> Option<Value> {
    let path = crate::bridge::workspace::detect(dir).await.worktree?;
    let status = parse_status(&git(dir, &["status", "--porcelain=v2", "--branch"]).await?);
    let branch = status.branch?;
    // The upstream only when it is the same-named branch: a worktree made from
    // `origin/main` tracks it until a `push -u`, though its pushes go to `origin/<branch>`.
    let remote = match status.upstream {
        Some(u) if u.ends_with(&format!("/{branch}")) => format!("refs/remotes/{u}"),
        _ => format!("refs/remotes/origin/{branch}"),
    };
    let head = git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{remote}^{{commit}}"),
        ],
    )
    .await?;
    // Anything but HEAD at the pushed head (commits ahead, a reset, a rebase) is unpushed.
    let moved = status.oid.as_deref() != Some(head.as_str());
    Some(json!({
        "path": path,
        "branch": branch,
        "head": head,
        "unpushed": moved || status.dirty,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(command: &str) -> String {
        json!({
            "cwd": "/w/repo",
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": command},
        })
        .to_string()
    }

    #[test]
    fn finds_the_folder_a_push_ran_in() {
        let dir = |c: &str| push_dir(&post(c));
        assert_eq!(dir("git push"), Some("/w/repo".into()));
        assert_eq!(
            dir("git push --force-with-lease origin feat/x"),
            Some("/w/repo".into())
        );
        assert_eq!(
            dir(
                "cd /w/repo/.worktrees/a && git add -A && git commit -m x && git push -u origin HEAD"
            ),
            Some("/w/repo/.worktrees/a".into())
        );
        assert_eq!(dir("cd sub; git push"), Some("/w/repo/sub".into()));
        assert_eq!(
            dir("git -C '/w/other' -c push.default=current push"),
            Some("/w/other".into())
        );
        assert_eq!(dir("AXL_SESSION=off rtk git push"), Some("/w/repo".into()));
        assert_eq!(
            dir("cd '/w/my repo' && git push"),
            Some("/w/my repo".into())
        );
        assert_eq!(dir(r#"git -C "/w/a b" push"#), Some("/w/a b".into()));
        assert_eq!(dir(r"cd /w/c\ d; git push"), Some("/w/c d".into()));
        assert_eq!(
            dir("gh stack rebase && git push --force-with-lease"),
            Some("/w/repo".into())
        );
    }

    #[test]
    fn ignores_everything_that_is_not_a_push() {
        let dir = |c: &str| push_dir(&post(c));
        assert_eq!(dir("git status"), None);
        assert_eq!(dir("git log --grep push"), None);
        assert_eq!(
            dir("echo git push"),
            None,
            "echo's argument is not a git call"
        );
        assert_eq!(dir("git commit -m 'push it'"), None);
        assert_eq!(dir("cargo test"), None);
        assert_eq!(dir("git push --dry-run origin feat/x"), None);
        assert_eq!(dir("git push -n"), None);
        assert_eq!(
            push_dir(r#"{"tool_name":"Edit","tool_input":{"file_path":"/a"}}"#),
            None
        );
        assert_eq!(push_dir("not json"), None);
        // No folder to resolve a relative push against.
        assert_eq!(
            push_dir(r#"{"tool_name":"Bash","tool_input":{"command":"git push"}}"#),
            None
        );
    }

    #[test]
    fn codex_array_commands_are_read_too() {
        let argv =
            |a: Value| push_dir(&json!({"cwd": "/w", "tool_input": {"command": a}}).to_string());
        assert_eq!(argv(json!(["git", "push"])), Some("/w".into()));
        assert_eq!(
            argv(json!(["git", "-C", "/w/a b", "push"])),
            Some("/w/a b".into())
        );
        assert_eq!(
            argv(json!(["bash", "-lc", "cd sub && git push"])),
            Some("/w/sub".into())
        );
        assert_eq!(argv(json!(["bash", "-lc", "git status"])), None);
    }

    #[test]
    fn status_reads_branch_upstream_and_dirt() {
        let clean = "# branch.oid abc\n# branch.head feat/x\n# branch.upstream origin/feat/x\n# branch.ab +0 -0\n";
        assert_eq!(
            parse_status(clean),
            Status {
                oid: Some("abc".into()),
                branch: Some("feat/x".into()),
                upstream: Some("origin/feat/x".into()),
                dirty: false
            }
        );
        let s = parse_status("# branch.oid abc\n# branch.head (detached)\n? new.txt\n");
        assert_eq!(s.branch, None);
        assert_eq!(s.upstream, None);
        assert_eq!(parse_status("# branch.oid (initial)\n").oid, None);
        assert!(s.dirty);
    }
}
