//! The push report (PR follow-ups claimable by any agent, step 1): when a PostToolUse shell
//! call ran `git push`, the hook reads the pushed workspace and sends `POST /v1/push` with
//! its branch, the head its remote-tracking ref holds now, and whether anything was left
//! unpushed (commits ahead of that ref, or a dirty tree). The server records it on the tasks
//! the session holds on that branch (`Store::record_push`). Fail-open: anything unreadable
//! sends nothing.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::bridge::workspace::GIT_TIMEOUT;

/// A `git push` a shell call ran: the folder it ran in and its positional arguments (the
/// remote and refspecs, options left out).
#[derive(Debug, PartialEq, Eq)]
pub struct Push {
    pub dir: PathBuf,
    pub args: Vec<String>,
}

impl Push {
    /// Whether this push sent the checked-out `branch` to `origin` and nothing else: no
    /// arguments (the caller checks `bare_push_is_origin_branch`), `origin`, or `origin`
    /// with refspecs that each name that branch (`HEAD`, `<branch>`, `HEAD:<branch>`,
    /// `<branch>:<branch>`, a leading `+` and `refs/heads/` allowed). Anything else is not
    /// reported: the head read would be another ref's.
    pub fn sends_branch(&self, branch: &str) -> bool {
        let Some((remote, refs)) = self.args.split_first() else {
            return true;
        };
        let names = |r: &str| {
            let r = r.strip_prefix("refs/heads/").unwrap_or(r);
            r == branch
        };
        remote == "origin"
            && refs.iter().all(|r| {
                let r = r.strip_prefix('+').unwrap_or(r);
                match r.split_once(':') {
                    Some((src, dst)) => (src == "HEAD" || names(src)) && names(dst),
                    None => r == "HEAD" || names(r),
                }
            })
    }
}

/// The `git push` a PostToolUse payload's shell call ran (`Push`): its folder is the
/// payload's `cwd`, moved by a `cd <dir>` before the push or by `git -C <dir>`. `None` for
/// any other tool or command. A Codex argv command (`["bash", "-lc", "<script>"]`) reads
/// its script. A push that failed or never ran is still read: Claude Code runs PostToolUse
/// only for a command that exited 0, and the report is the worktree's state, not the push's.
pub fn push_dir(stdin: &str) -> Option<Push> {
    pushes(stdin).into_iter().next()
}

/// Every `git push` the shell call ran, in order (`push_dir` is the first).
pub fn pushes(stdin: &str) -> Vec<Push> {
    let mut found = Vec::new();
    let Some(command) = command_of(stdin) else {
        return found;
    };
    let input: Value = serde_json::from_str(stdin).unwrap_or(Value::Null);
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
                "-C" => match rest.next() {
                    Some(d) => at = at.join(d),
                    None => break,
                },
                "-c" => {
                    rest.next();
                }
                // A dry run pushes nothing.
                "push" => {
                    let rest: Vec<&str> = rest.collect();
                    // A dry run pushes nothing; these push other refs, never just the branch.
                    if rest.iter().any(|w| {
                        matches!(
                            *w,
                            "--dry-run"
                                | "-n"
                                | "--tags"
                                | "--all"
                                | "--mirror"
                                | "--delete"
                                | "-d"
                                | "--prune"
                        )
                    }) {
                        break;
                    }
                    let args = rest
                        .iter()
                        .filter(|w| !w.starts_with('-'))
                        .map(|w| w.to_string())
                        .collect();
                    if at.is_absolute() {
                        found.push(Push { dir: at, args });
                    }
                    break;
                }
                w if w.starts_with('-') => {}
                _ => break,
            }
        }
    }
    found
}

/// The shell command a PostToolUse payload ran: its `tool_input.command`, a string or a
/// Codex argv (`["bash", "-lc", "<script>"]` reads its script).
fn command_of(stdin: &str) -> Option<String> {
    let input: Value = serde_json::from_str(stdin).ok()?;
    Some(match input.pointer("/tool_input/command")? {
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
    })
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
/// and whether the tree has any change (untracked files included).
#[derive(Debug, PartialEq, Eq)]
pub struct Status {
    /// The checked-out commit; `None` before the first commit.
    pub oid: Option<String>,
    pub branch: Option<String>,
    pub dirty: bool,
}

pub fn parse_status(out: &str) -> Status {
    let mut s = Status {
        oid: None,
        branch: None,
        dirty: false,
    };
    for line in out.lines() {
        if let Some(o) = line.strip_prefix("# branch.oid ") {
            s.oid = (o != "(initial)").then(|| o.to_string());
        } else if let Some(b) = line.strip_prefix("# branch.head ") {
            s.branch = (b != "(detached)").then(|| b.to_string());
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

/// Whether a `git push` with no refspec sends `branch` to `origin` under its own name:
/// the push remote (named in the command, `named_origin`; else `branch.<b>.pushRemote`,
/// else `remote.pushDefault`, else the upstream's remote, else `origin`) is `origin`, no `remote.origin.push` refspec
/// redirects it, and `push.default` is not `upstream`/`tracking` (which push to the
/// upstream's name) or `nothing`.
pub async fn bare_push_is_origin_branch(dir: &Path, branch: &str, named_origin: bool) -> bool {
    let get = |key: String| async move {
        git(dir, &["config", "--get", &key])
            .await
            .filter(|v| !v.is_empty())
    };
    // `git push origin` names the remote; its refspec still comes from the config.
    let mut remote = named_origin.then(|| "origin".to_string());
    for key in [
        format!("branch.{branch}.pushRemote"),
        "remote.pushDefault".to_string(),
        format!("branch.{branch}.remote"),
    ] {
        if remote.is_some() {
            break;
        }
        remote = get(key).await;
    }
    remote.as_deref().unwrap_or("origin") == "origin"
        && get("remote.origin.push".into()).await.is_none()
        && !matches!(
            get("push.default".into()).await.as_deref(),
            Some("upstream" | "tracking" | "nothing")
        )
}

/// Now, as the `observed_at` a report carries: when the hook read the worktree.
pub fn observed_now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// The `POST /v1/push` body (without the session) for the workspace at `dir`, or `None`
/// outside git, on a detached head, or with no `origin/<branch>` ref. The head is always
/// origin's, the remote the task's PR lives on, whichever remote the branch tracks.
/// `path` is the worktree root, so the server matches the task working there.
pub async fn body(dir: &Path) -> Option<Value> {
    let path = crate::bridge::workspace::detect(dir).await.worktree?;
    let status = parse_status(
        &git(
            dir,
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "--untracked-files=all",
            ],
        )
        .await?,
    );
    let branch = status.branch?;
    let remote = format!("refs/remotes/origin/{branch}");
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
    let observed_at = observed_now();
    Some(json!({
        "path": path,
        "branch": branch,
        "head": head,
        "unpushed": moved || status.dirty,
        "observed_at": observed_at,
    }))
}

/// The most reading one push's hunks may take; less when the hook's budget runs short.
pub const HUNKS_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);
/// Below this much time to spare, hunks are not read at all.
pub const HUNKS_MIN: std::time::Duration = std::time::Duration::from_millis(300);
/// Rust files whose content at the merge base is read for widening, at most (the rest
/// widen by `hunks::PAD`).
const MAX_CONTENT_FILES: usize = 64;
/// A file larger than this at the merge base is not read for widening.
const MAX_CONTENT_BYTES: usize = 1 << 20;
/// The diff is cut at a file boundary past this many bytes (the set is then truncated).
const MAX_DIFF_BYTES: usize = 8 << 20;

/// The `hunks` of a push report: the changed hunks of `head` against its merge base with
/// origin's default branch (`origin/HEAD`, else `origin/main` or `origin/master`), as a
/// `delivery::hunks::HunkSet`. Read for at most `spare` (capped at `HUNKS_TIMEOUT`; nothing
/// is read under `HUNKS_MIN`) on a task of its own, so a failure, a timeout or even a panic
/// only leaves them out: the report is sent without them (fail-open).
pub async fn hunks(dir: &Path, head: &str, spare: std::time::Duration) -> Option<Value> {
    let limit = spare.min(HUNKS_TIMEOUT);
    if limit < HUNKS_MIN {
        return None;
    }
    let (dir, head) = (dir.to_path_buf(), head.to_string());
    let mut task = tokio::spawn(async move { read_hunks(&dir, &head).await });
    let set = match tokio::time::timeout(limit, &mut task).await {
        Ok(Ok(set)) => set?,
        // A panic in the read: no hunks.
        Ok(Err(_)) => return None,
        Err(_) => {
            // Its git children are killed as the task drops.
            task.abort();
            return None;
        }
    };
    serde_json::to_value(set).ok()
}

/// Origin's default branch as a ref: `origin/HEAD`'s target, else the first of
/// `origin/main` and `origin/master` that exists.
async fn default_ref(dir: &Path) -> Option<String> {
    if let Some(r) = git(
        dir,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .await
    .filter(|r| !r.is_empty())
    {
        return Some(r);
    }
    for b in ["main", "master"] {
        let r = format!("refs/remotes/origin/{b}");
        if git(
            dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{r}^{{commit}}"),
            ],
        )
        .await
        .is_some()
        {
            return Some(r);
        }
    }
    None
}

async fn read_hunks(dir: &Path, head: &str) -> Option<crate::delivery::hunks::HunkSet> {
    use crate::delivery::hunks;
    let default = default_ref(dir).await?;
    let base = git(dir, &["merge-base", &default, head]).await?;
    let mut diff = git(
        dir,
        &[
            "-c",
            "core.quotePath=false",
            "diff",
            "--unified=0",
            "--no-color",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--no-relative",
            "--no-textconv",
            "-M",
            &base,
            head,
        ],
    )
    .await?;
    let mut truncated = false;
    if diff.len() > MAX_DIFF_BYTES {
        let mut cut = MAX_DIFF_BYTES;
        while !diff.is_char_boundary(cut) {
            cut -= 1;
        }
        cut = diff[..cut].rfind("\ndiff --git ").unwrap_or(0);
        diff.truncate(cut);
        truncated = true;
    }
    let files = hunks::parse_diff(&diff);
    // The base content of the Rust files that change base lines, for widening.
    let wanted: Vec<String> = files
        .iter()
        .filter(|f| !f.binary && f.status != "added" && hunks::is_rust(&f.path))
        .map(|f| f.old_path.clone().unwrap_or_else(|| f.path.clone()))
        .take(MAX_CONTENT_FILES)
        .collect();
    let mut contents = blobs(dir, &base, &wanted).await.unwrap_or_default();
    Some(hunks::build(
        Some(base),
        files,
        |f| contents.remove(f.old_path.as_deref().unwrap_or(&f.path)),
        truncated,
    ))
}

/// The text of each of `paths` at `rev` (one `git cat-file --batch`), by path. A missing,
/// non-UTF-8 or too large (`MAX_CONTENT_BYTES`) file is left out.
async fn blobs(
    dir: &Path,
    rev: &str,
    paths: &[String],
) -> Option<std::collections::HashMap<String, String>> {
    use tokio::io::AsyncWriteExt;
    if paths.is_empty() {
        return Some(Default::default());
    }
    let mut child = tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["cat-file", "--batch"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let input: String = paths
        .iter()
        .filter(|p| !p.contains('\n'))
        .map(|p| format!("{rev}:{p}\n"))
        .collect();
    // Written while the output is read, so a full pipe never stalls either side.
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
    });
    let out = child.wait_with_output().await.ok()?;
    let _ = writer.await;
    let mut found = std::collections::HashMap::new();
    let mut rest: &[u8] = &out.stdout;
    for p in paths.iter().filter(|p| !p.contains('\n')) {
        let nl = rest.iter().position(|&b| b == b'\n')?;
        let header = std::str::from_utf8(&rest[..nl]).ok()?;
        rest = &rest[nl + 1..];
        // `<oid> <type> <size>`, or `<object> missing` (no content follows).
        let mut parts = header.rsplitn(3, ' ');
        let (Some(size), Some(kind)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(size) = size.parse::<usize>() else {
            continue;
        };
        let body = rest.get(..size)?;
        rest = rest.get(size + 1..).unwrap_or_default();
        if kind == "blob"
            && size <= MAX_CONTENT_BYTES
            && let Ok(text) = std::str::from_utf8(body)
        {
            found.insert(p.clone(), text.to_string());
        }
    }
    Some(found)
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
        let dir = |c: &str| push_dir(&post(c)).map(|p| p.dir);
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
        let dir = |c: &str| push_dir(&post(c)).map(|p| p.dir);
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
    fn only_a_push_of_the_checked_out_branch_to_origin_is_reported() {
        let sends = |c: &str| push_dir(&post(c)).is_some_and(|p| p.sends_branch("feat/a"));
        for yes in [
            "git push",
            "git push -u origin",
            "git push --force-with-lease origin feat/a",
            "git push origin HEAD",
            "git push origin HEAD:feat/a +feat/a:refs/heads/feat/a",
        ] {
            assert!(sends(yes), "{yes}");
        }
        for no in [
            "git push origin other",
            "git push origin feat/a other",
            "git push fork feat/a",
            "git push origin HEAD:other",
            "git push origin --tags v1",
            "git push origin --tags",
            "git push origin --delete other",
        ] {
            assert!(!sends(no), "{no}");
        }
    }

    #[test]
    fn every_push_in_one_command_is_found() {
        let found = pushes(&post(
            "git -C /w/a push origin feat/a && cd /w/b && git push && git push --tags",
        ));
        let dirs: Vec<PathBuf> = found.into_iter().map(|p| p.dir).collect();
        assert_eq!(dirs, vec![PathBuf::from("/w/a"), PathBuf::from("/w/b")]);
    }

    #[test]
    fn codex_array_commands_are_read_too() {
        let argv = |a: Value| {
            push_dir(&json!({"cwd": "/w", "tool_input": {"command": a}}).to_string()).map(|p| p.dir)
        };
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
    fn status_reads_head_branch_and_dirt() {
        let clean = "# branch.oid abc\n# branch.head feat/x\n# branch.upstream origin/feat/x\n# branch.ab +0 -0\n";
        assert_eq!(
            parse_status(clean),
            Status {
                oid: Some("abc".into()),
                branch: Some("feat/x".into()),
                dirty: false
            }
        );
        let s = parse_status("# branch.oid abc\n# branch.head (detached)\n? new.txt\n");
        assert_eq!(s.branch, None);
        assert_eq!(parse_status("# branch.oid (initial)\n").oid, None);
        assert!(s.dirty);
    }
}
