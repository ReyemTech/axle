//! `ask` rules: yes/no questions a model reviewer answers about the branch's diff
//! (docs/guardrails.md#questions).
//!
//! Every question that applies goes into one prompt, asked twice: on the diff as it is, and
//! on the diff with comment-only lines removed ([`strip_comments`]), so a comment cannot talk
//! the reviewer out of a "yes". A "yes" in either answer blocks; "no" in both passes; anything
//! else (no reviewer, a failed call, an answer that does not parse) skips the question.
//! Answers are cached per question and diff, so an unchanged diff is never asked twice.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub use crate::shared::review::Reviewer;

/// The largest diff questions are asked on, in bytes.
pub const MAX_DIFF_BYTES: usize = 200 * 1024;
/// How long one reviewer call may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(300);
/// Overrides the server's `review_local` (`codex`, `claude` or `off`), e.g. for CI.
pub const REVIEWER_ENV: &str = "AXL_CHECK_REVIEWER";
/// Bumped when the prompt changes, so old cached answers are not reused.
const PROMPT_VERSION: &str = "1";
/// The most reviewer output kept.
const OUTPUT_KEEP: usize = 64 * 1024;

/// One question's answer in one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", content = "why", rename_all = "snake_case")]
pub enum Answer {
    Yes(String),
    No(String),
    /// No usable answer, and why.
    Skipped(String),
}

/// The two variants of the diff a question is asked on.
pub const VARIANTS: [&str; 2] = ["as is", "without comments"];

/// Asks each `(id, question)` on the diff `patch` with `reviewer` (an `Err` is the reason
/// there is none), twice; answers come back per id, one per [`VARIANTS`]. `cache` is the
/// directory for cached answers.
pub async fn ask(
    root: &Path,
    patch: &str,
    questions: &[(&str, &str)],
    reviewer: Result<Reviewer, String>,
    cache: Option<&Path>,
    stop: &mut super::run::Stop,
) -> BTreeMap<String, [Answer; 2]> {
    let all = |why: String| skip_all(questions, &why);
    if patch.len() > MAX_DIFF_BYTES {
        return all(format!(
            "the diff is {} KiB, over the {} KiB limit for questions",
            patch.len().div_ceil(1024),
            MAX_DIFF_BYTES / 1024
        ));
    }
    let reviewer = match reviewer {
        Ok(r) => r,
        Err(why) => return all(why),
    };
    let stripped = strip_comments(patch);
    let diffs = [patch, stripped.as_str()];
    // The variant is in the key: with no comments to strip both diffs are the same text, and
    // one call's "no" must not overwrite the other's "yes".
    let key = |q: &(&str, &str), v: usize| {
        cache.map(|dir| {
            let mut h = Sha256::new();
            for part in [
                PROMPT_VERSION,
                reviewer_name(reviewer),
                VARIANTS[v],
                q.0,
                q.1,
                diffs[v],
            ] {
                h.update(part.as_bytes());
                h.update([0u8]);
            }
            let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
            dir.join(format!("{hex}.json"))
        })
    };
    // Cached answers first; each variant asks only what is left.
    let mut answers: BTreeMap<String, [Option<Answer>; 2]> = BTreeMap::new();
    let mut pending: [Vec<(&str, &str)>; 2] = [vec![], vec![]];
    for q in questions {
        let slot = answers.entry(q.0.to_string()).or_default();
        for v in 0..diffs.len() {
            slot[v] = key(q, v).and_then(|p| read_cached(&p));
            if slot[v].is_none() {
                pending[v].push(*q);
            }
        }
    }
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let calls = async {
        tokio::join!(
            call(root, reviewer, &pending[0], diffs[0], cancelled.clone()),
            call(root, reviewer, &pending[1], diffs[1], cancelled.clone()),
        )
    };
    tokio::pin!(calls);
    let interrupted = tokio::select! {
        r = &mut calls => Ok(r),
        code = stop.recv() => Err(code),
    };
    let (a, b) = match interrupted {
        Ok(r) => r,
        Err(code) => {
            // Each call kills its reviewer's group and reaps it before it returns.
            let _ = cancel.send(true);
            let _ = calls.await;
            eprintln!("axl check: interrupted; the reviewer stopped");
            std::process::exit(code);
        }
    };
    for (v, got) in [a, b].into_iter().enumerate() {
        for q in &pending[v] {
            let answer = match &got {
                Ok(parsed) => parsed.get(q.0).cloned().unwrap_or_else(|| {
                    Answer::Skipped(format!(
                        "{} gave no parseable answer",
                        reviewer_name(reviewer)
                    ))
                }),
                Err(why) => Answer::Skipped(why.clone()),
            };
            if !matches!(answer, Answer::Skipped(_))
                && let Some(path) = key(q, v)
            {
                write_cached(&path, &answer);
            }
            if let Some(slot) = answers.get_mut(q.0) {
                slot[v] = Some(answer);
            }
        }
    }
    answers
        .into_iter()
        .map(|(id, [a, b])| {
            let missing = || Answer::Skipped("not asked".into());
            (id, [a.unwrap_or_else(missing), b.unwrap_or_else(missing)])
        })
        .collect()
}

/// Every question skipped, for `why`.
pub fn skip_all(questions: &[(&str, &str)], why: &str) -> BTreeMap<String, [Answer; 2]> {
    questions
        .iter()
        .map(|(id, _)| {
            let a = Answer::Skipped(why.to_string());
            (id.to_string(), [a.clone(), a])
        })
        .collect()
}

/// A question's result from its two answers: "yes" in either blocks, "no" in both passes,
/// anything else skips. The note says why.
pub fn verdict(pair: &[Answer; 2]) -> (super::Status, String) {
    use super::Status;
    if let Some((v, why)) = pair.iter().zip(VARIANTS).find_map(|(a, v)| match a {
        Answer::Yes(why) => Some((v, why)),
        _ => None,
    }) {
        let note = if why.is_empty() {
            format!("reviewer: yes ({v})")
        } else {
            format!("reviewer: yes ({v}): {why}")
        };
        return (Status::Block, note);
    }
    if let Some(why) = pair.iter().find_map(|a| match a {
        Answer::Skipped(why) => Some(why),
        _ => None,
    }) {
        return (Status::Skip, format!("not answered: {why}"));
    }
    (Status::Pass, "reviewer: no".into())
}

/// One answer in a line.
pub fn describe(a: &Answer) -> String {
    let (word, why) = match a {
        Answer::Yes(w) => ("yes", w),
        Answer::No(w) => ("no", w),
        Answer::Skipped(w) => ("skipped", w),
    };
    if why.is_empty() {
        word.into()
    } else {
        format!("{word}: {why}")
    }
}

fn reviewer_name(r: Reviewer) -> &'static str {
    match r {
        Reviewer::Codex => "codex",
        Reviewer::Claude => "claude",
    }
}

/// The prompt for `questions` on `diff`.
pub fn prompt(questions: &[(&str, &str)], diff: &str) -> String {
    let mut out = String::from(
        "You check a code change against a repository's rules. Answer each question below \
         about the diff at the end, \"yes\" or \"no\". Use only the diff; do not run commands \
         or edit files.\n\nReply with one JSON object per question, one per line, and nothing \
         else:\n{\"id\": \"<question id>\", \"answer\": \"yes\" or \"no\", \"why\": \"<one \
         short sentence>\"}\n\nQuestions:\n",
    );
    for (id, q) in questions {
        out.push_str(&format!("- id `{id}`: {q}\n"));
    }
    out.push_str("\nDiff:\n");
    out.push_str(diff);
    out.push('\n');
    out
}

/// Longest reviewer `why` a note shows, in characters.
const WHY_CHARS: usize = 300;

/// Parses the reviewer's reply: each line that is a JSON object with `id`, `answer` (`yes` or
/// `no`, any case) and optionally `why`. Other lines are ignored; the first answer per id wins.
pub fn parse(reply: &str) -> BTreeMap<String, Answer> {
    #[derive(Deserialize)]
    struct Line {
        id: String,
        answer: String,
        #[serde(default)]
        why: String,
    }
    let mut out = BTreeMap::new();
    for line in reply.lines() {
        let line = line.trim().trim_start_matches(['-', '*', ' ']).trim();
        let Ok(l) = serde_json::from_str::<Line>(line) else {
            continue;
        };
        // A reviewer model's words: one line, defused and cut, like any peer fragment.
        let why = crate::shared::untrusted::fragment(&l.why, WHY_CHARS);
        let answer = match l.answer.trim().to_ascii_lowercase().as_str() {
            "yes" => Answer::Yes(why),
            "no" => Answer::No(why),
            _ => continue,
        };
        out.entry(l.id.trim().trim_matches('`').to_string())
            .or_insert(answer);
    }
    out
}

/// One reviewer call for `questions` on `diff`; `Ok` with the parsed answers, or why not.
async fn call(
    root: &Path,
    reviewer: Reviewer,
    questions: &[(&str, &str)],
    diff: &str,
    mut cancelled: tokio::sync::watch::Receiver<bool>,
) -> Result<BTreeMap<String, Answer>, String> {
    if questions.is_empty() {
        return Ok(BTreeMap::new());
    }
    let name = reviewer_name(reviewer);
    let mut cmd = tokio::process::Command::new(name);
    match reviewer {
        Reviewer::Codex => cmd.args([
            "exec",
            "--sandbox",
            "read-only",
            "--skip-git-repo-check",
            "-",
        ]),
        // No tools and no MCP servers: the diff is untrusted text, and the answer needs none.
        Reviewer::Claude => cmd.args(["-p", "--tools", "", "--strict-mcp-config"]),
    };
    let mut child = cmd
        .current_dir(root)
        // The reviewer is not an Axle agent: no session, no hooks talking to the server.
        .env("AXL_SESSION", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Its own group, so a timeout or an interrupt stops what it started too.
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("{name} is not installed"),
            _ => format!("could not start {name}: {e}"),
        })?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let text = prompt(questions, diff);
    let pid = child.id().and_then(|p| i32::try_from(p).ok());
    let run = async {
        // A reviewer that exits without reading all of it closes the pipe: not an error here.
        let write = async {
            let _ = stdin.write_all(text.as_bytes()).await;
            drop(stdin);
        };
        let read = async {
            // Reads to the end, so a chatty reviewer never blocks on a full pipe; keeps the
            // first OUTPUT_KEEP bytes.
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            while let Ok(n) = stdout.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let room = OUTPUT_KEEP.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
            buf
        };
        let ((), buf) = tokio::join!(write, read);
        (child.wait().await, buf)
    };
    let done = tokio::select! {
        r = tokio::time::timeout(CALL_TIMEOUT, run) => r.map_err(|_| {
            format!("{name} timed out after {} s", CALL_TIMEOUT.as_secs())
        }),
        _ = cancelled.wait_for(|c| *c) => Err(format!("{name} was interrupted")),
    };
    let (status, buf) = match done {
        Ok(r) => r,
        Err(why) => {
            super::run::kill_group(pid);
            let _ = child.wait().await;
            return Err(why);
        }
    };
    match status {
        Ok(s) if s.success() => Ok(parse(&String::from_utf8_lossy(&buf))),
        Ok(s) => Err(match s.code() {
            Some(c) => format!("{name} exited {c}"),
            None => format!("{name} was killed"),
        }),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

/// `~/.axl/cache/check`, created private; `None` when it cannot be.
pub fn cache_dir(home: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = crate::client::AxlDir::new(home)
        .root
        .join("cache")
        .join("check");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .ok()?;
    Some(dir)
}

fn read_cached(path: &Path) -> Option<Answer> {
    let a: Answer = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (!matches!(a, Answer::Skipped(_))).then_some(a)
}

/// Writes the answer readable by this user only. The name is the content's hash, so an
/// existing file already holds it.
fn write_cached(path: &Path, answer: &Answer) {
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(json) = serde_json::to_vec(answer) else {
        return;
    };
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, &json));
    if written.is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
    let _ = std::fs::remove_file(&tmp);
}

/// How a file's comments start, by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Syntax {
    /// `//` lines and `/* … */` blocks.
    Slash,
    /// `#` lines.
    Hash,
    /// `--` lines.
    Dash,
    /// `<!-- … -->` on one line.
    Markup,
    None,
}

fn syntax(path: &str) -> Syntax {
    let name = path.rsplit('/').next().unwrap_or(path);
    if matches!(name, "Makefile" | "Dockerfile" | "Justfile" | "justfile") {
        return Syntax::Hash;
    }
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    match ext {
        "rs" | "c" | "h" | "cc" | "cpp" | "hpp" | "go" | "java" | "kt" | "swift" | "scala"
        | "cs" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "css" | "scss" | "proto" => {
            Syntax::Slash
        }
        "py" | "sh" | "bash" | "zsh" | "rb" | "pl" | "toml" | "yaml" | "yml" | "conf" | "r"
        | "tf" => Syntax::Hash,
        "sql" | "lua" | "hs" => Syntax::Dash,
        "html" | "xml" | "svg" | "md" | "askama" | "jinja" => Syntax::Markup,
        _ => Syntax::None,
    }
}

/// `diff` (a unified git diff) without its comment-only lines: added, removed and context
/// lines whose text, by the file's extension, is only a comment. Headers and every other line
/// stay. Block comments are followed within a hunk only, so a hunk that starts inside one
/// keeps those lines (conservative: when unsure, a line stays).
pub fn strip_comments(diff: &str) -> String {
    let mut out = String::with_capacity(diff.len());
    let mut syn = Syntax::None;
    let mut in_block = false;
    for line in diff.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            // `a/<path> b/<path>`: the new name decides.
            syn = rest
                .trim_end()
                .rsplit_once(" b/")
                .map_or(Syntax::None, |(_, p)| syntax(p));
            in_block = false;
            out.push_str(line);
            continue;
        }
        if line.starts_with("@@") {
            in_block = false;
            out.push_str(line);
            continue;
        }
        let body = match line.as_bytes().first() {
            Some(b'+' | b'-' | b' ') if !line.starts_with("+++ ") && !line.starts_with("--- ") => {
                &line[1..]
            }
            _ => {
                out.push_str(line);
                continue;
            }
        };
        let t = body.trim();
        let comment = match syn {
            Syntax::Slash => {
                if in_block {
                    if t.contains("*/") {
                        in_block = false;
                    }
                    true
                } else if t.starts_with("//") {
                    true
                } else if t.starts_with("/*") {
                    in_block = !t.contains("*/");
                    true
                } else {
                    false
                }
            }
            Syntax::Hash => t.starts_with('#'),
            Syntax::Dash => t.starts_with("--"),
            Syntax::Markup => t.starts_with("<!--") && t.ends_with("-->"),
            Syntax::None => false,
        };
        if !comment {
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(path: &str, lines: &[&str]) -> String {
        format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,3 +1,4 @@\n{}\n",
            lines.join("\n")
        )
    }

    #[test]
    fn strips_slash_comments_and_blocks() {
        let d = diff(
            "src/x.rs",
            &[
                "+// a line comment",
                "+    /// a doc comment",
                "+let a = 1; // trailing stays",
                "+/* one-line block */",
                "+/*",
                "+ * inside",
                "+ */",
                "-//! removed comment",
                " fn b() {}",
                "+let c = a * 2;",
            ],
        );
        let s = strip_comments(&d);
        assert!(
            s.contains("--- a/src/x.rs\n+++ b/src/x.rs\n@@ -1,3 +1,4 @@\n"),
            "{s}"
        );
        assert!(s.contains("+let a = 1; // trailing stays\n"), "{s}");
        assert!(s.contains(" fn b() {}\n"), "{s}");
        assert!(s.contains("+let c = a * 2;\n"), "{s}");
        for gone in [
            "a line comment",
            "doc comment",
            "one-line block",
            "inside",
            "removed comment",
        ] {
            assert!(!s.contains(gone), "{gone}: {s}");
        }
        assert!(!s.contains("+ */"), "{s}");
    }

    #[test]
    fn a_hunk_header_ends_a_block_and_by_extension() {
        // A block left open at a hunk's end does not swallow the next hunk.
        let d = "diff --git a/a.ts b/a.ts\n@@ -1 +1 @@\n+/* open\n@@ -9 +9 @@\n+code();\n";
        assert!(strip_comments(d).contains("+code();"));
        // `#` is a comment in Python and TOML, not in Rust (an attribute).
        let py = diff("tool.py", &["+# note", "+x = 1"]);
        assert!(!strip_comments(&py).contains("note"));
        let rs = diff("lib.rs", &["+#[derive(Debug)]"]);
        assert!(strip_comments(&rs).contains("#[derive(Debug)]"));
        let sql = diff("migrations/x.sql", &["+-- why", "+SELECT 1;"]);
        assert_eq!(
            strip_comments(&sql),
            diff("migrations/x.sql", &["+SELECT 1;"])
        );
        let md = diff("docs/a.md", &["+<!-- hidden -->", "+# Heading", "+text"]);
        let s = strip_comments(&md);
        assert!(!s.contains("hidden") && s.contains("+# Heading"), "{s}");
        // An unknown extension keeps everything.
        let other = diff("data.bin", &["+// not code we know"]);
        assert_eq!(strip_comments(&other), other);
        assert_eq!(syntax("Makefile"), Syntax::Hash);
    }

    #[test]
    fn parses_answer_lines_and_ignores_the_rest() {
        let reply = "Here you go:\n```json\n{\"id\": \"a\", \"answer\": \"YES\", \"why\": \"w\"}\n\
                     - {\"id\": \"`b`\", \"answer\": \"no\"}\n{\"id\": \"c\", \"answer\": \"maybe\"}\n\
                     {\"id\": \"a\", \"answer\": \"no\"}\nnot json\n```\n";
        let got = parse(reply);
        assert_eq!(got.get("a"), Some(&Answer::Yes("w".into())));
        assert_eq!(got.get("b"), Some(&Answer::No(String::new())));
        assert_eq!(got.get("c"), None);
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn the_prompt_names_each_question() {
        let p = prompt(&[("docs", "Is it undocumented?")], "+x\n");
        assert!(p.contains("- id `docs`: Is it undocumented?\n"), "{p}");
        assert!(p.ends_with("Diff:\n+x\n\n"), "{p}");
    }
}
