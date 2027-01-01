//! `axl check`: the repository's guardrail rules (`.axle/rules.toml`), run on the diff
//! against the merge-base with the default branch (docs/guardrails.md).
//!
//! Each `[[rule]]` is a shell command (`run`) or a yes/no question for a model reviewer
//! (`ask`, see [`ask`]). A command that exits 0 passes; anything else (a timeout included)
//! blocks, unless the caller gives that rule a reason. A question answered "yes" blocks the
//! same way. [`Report`] is serializable so the server can record it.

pub mod ask;
pub mod git;
pub mod init;
pub mod report;
pub mod run;
pub mod specs;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::Duration;

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

/// The rules file, relative to the repository root.
pub const RULES_FILE: &str = ".axle/rules.toml";
/// The note of a rule the caller skipped with `axl check --skip`.
pub const SKIPPED_NOTE: &str = "skipped with --skip";
/// A rule's timeout when it names none, in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// The environment variable that carries the changed files to each rule, one per line.
/// It is not set when the list is over 64 KiB; [`CHANGED_FILES_FILE_ENV`] always is.
pub const CHANGED_FILES_ENV: &str = "AXL_CHANGED_FILES";
/// The environment variable naming a file with the changed files, one per line.
pub const CHANGED_FILES_FILE_ENV: &str = "AXL_CHANGED_FILES_FILE";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default)]
    rule: Vec<RuleSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSpec {
    id: String,
    run: Option<String>,
    ask: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    unless_changed: Vec<String>,
    timeout: Option<u64>,
}

/// What a rule does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// A shell command; exit 0 passes.
    Run(String),
    /// A yes/no question for the reviewer; "yes" blocks.
    Ask(String),
}

/// One parsed rule.
#[derive(Debug)]
pub struct Rule {
    pub id: String,
    pub action: Action,
    /// `None` when the rule runs on every diff.
    pub paths: Option<GlobSet>,
    /// The rule does not run when a changed file matches one of these.
    pub unless_changed: Option<GlobSet>,
    pub timeout: Duration,
}

impl Rule {
    /// Why the rule does not apply to this diff, or `None` when it does: it applies when it
    /// has no `paths` or a changed file matches one, and no changed file matches
    /// `unless_changed`.
    pub fn skip_reason(&self, changed: &[String]) -> Option<&'static str> {
        let any = |set: &GlobSet| changed.iter().any(|f| set.is_match(f));
        if !self.paths.as_ref().is_none_or(any) {
            return Some("no changed file matches its paths");
        }
        if self.unless_changed.as_ref().is_some_and(any) {
            return Some("a changed file matches its unless_changed");
        }
        None
    }
}

fn globs(id: &str, list: &[String]) -> Result<Option<GlobSet>, String> {
    if list.is_empty() {
        return Ok(None);
    }
    let mut set = GlobSetBuilder::new();
    for p in list {
        set.add(Glob::new(p).map_err(|e| format!("rule `{id}`: {e}"))?);
    }
    set.build()
        .map(Some)
        .map_err(|e| format!("rule `{id}`: {e}"))
}

/// Parses a rules file's text. Ids must be non-empty and unique, every glob valid, and each
/// rule must have exactly one of `run` and `ask`.
pub fn parse(text: &str) -> Result<Vec<Rule>, String> {
    let file: RulesFile = toml::from_str(text).map_err(|e| e.message().to_string())?;
    let mut seen = HashSet::new();
    file.rule
        .into_iter()
        .map(|spec| {
            let id = spec.id.trim().to_string();
            if id.is_empty() {
                return Err("a rule has an empty id".to_string());
            }
            if !seen.insert(id.clone()) {
                return Err(format!("rule id `{id}` appears twice"));
            }
            let action = match (spec.run, spec.ask) {
                (Some(run), None) => Action::Run(run),
                (None, Some(ask)) if !ask.trim().is_empty() => Action::Ask(ask.trim().into()),
                (None, Some(_)) => return Err(format!("rule `{id}`: `ask` is empty")),
                _ => return Err(format!("rule `{id}` needs exactly one of `run` and `ask`")),
            };
            Ok(Rule {
                paths: globs(&id, &spec.paths)?,
                unless_changed: globs(&id, &spec.unless_changed)?,
                id,
                action,
                timeout: Duration::from_secs(spec.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS)),
            })
        })
        .collect()
}

/// Reads and parses `<root>/.axle/rules.toml`; `Ok(None)` when there is no such file.
pub fn load(root: &Path) -> Result<Option<Vec<Rule>>, String> {
    match std::fs::read_to_string(root.join(RULES_FILE)) {
        Ok(text) => parse(&text)
            .map(Some)
            .map_err(|e| format!("{RULES_FILE}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{RULES_FILE}: {e}")),
    }
}

/// What became of one rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The command exited 0.
    Pass,
    /// The command failed or timed out (or the reviewer answered "yes"), and no reason was
    /// given: the check fails.
    Block,
    /// It would block, and the caller gave a reason.
    Override,
    /// It did not run (its `paths` or `unless_changed`, or `--skip`), or its question got no answer: neither
    /// passed nor blocking. `note` says why.
    Skip,
}

/// One rule's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleResult {
    pub id: String,
    pub status: Status,
    /// The command's exit code; `None` when it was skipped, timed out or killed by a signal.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    /// The reason given with `--reason`, for an overridden rule.
    pub reason: Option<String>,
    /// The end of the command's stdout and stderr, for a rule that did not pass; for a
    /// question, the reviewer's answers.
    pub output: String,
    /// Why it was skipped, or for a question what the reviewer said. Absent from older
    /// reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A whole `axl check` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The commit checked (`HEAD`); the working tree's changes are included.
    pub head: String,
    /// The merge-base the diff starts from.
    pub base: String,
    /// The ref `base` was taken against, e.g. `origin/main`.
    pub base_ref: String,
    pub changed_files: Vec<String>,
    pub rules: Vec<RuleResult>,
}

impl Report {
    /// Whether any rule blocks (failed with no reason).
    pub fn blocked(&self) -> bool {
        self.rules.iter().any(|r| r.status == Status::Block)
    }
}

/// Runs `rules` in order on `diff` in `root`. `reasons` maps rule id to its reason; a rule
/// whose id is in `skips` does not run and is skipped.
/// `questions` is what the `ask` rules need: the diff's patch, the reviewer (an `Err` says
/// why there is none) and the answer cache. Without it every `ask` rule is skipped.
pub async fn check(
    root: &Path,
    diff: git::Diff,
    rules: &[Rule],
    reasons: &BTreeMap<String, String>,
    skips: &HashSet<String>,
    questions: Option<Questions>,
) -> Report {
    let changed = diff.changed_files.join("\n");
    let path = std::env::temp_dir().join(format!("axl-check-{}.txt", uuid::Uuid::now_v7()));
    let files = match write_private(&path, &changed) {
        Ok(()) => Some(path),
        Err(e) => {
            eprintln!("axl check: {}: {e}", path.display());
            None
        }
    };
    let mut stop = run::Stop::listen();
    let mut results = Vec::with_capacity(rules.len());
    let mut asked = Vec::new();
    for rule in rules {
        let mut result = RuleResult {
            id: rule.id.clone(),
            status: Status::Skip,
            exit_code: None,
            timed_out: false,
            duration_ms: 0,
            reason: None,
            output: String::new(),
            note: None,
        };
        let why = if skips.contains(&rule.id) {
            Some(SKIPPED_NOTE)
        } else {
            rule.skip_reason(&diff.changed_files)
        };
        if let Some(why) = why {
            result.note = Some(why.into());
            results.push(result);
            continue;
        }
        let cmd_line = match &rule.action {
            Action::Run(c) => c,
            Action::Ask(q) => {
                asked.push((results.len(), rule.id.as_str(), q.as_str()));
                results.push(result);
                continue;
            }
        };
        let ran = run::run(root, rule, cmd_line, &changed, files.as_deref(), &mut stop).await;
        result.status = if ran.passed() {
            Status::Pass
        } else {
            Status::Block
        };
        result.exit_code = ran.exit_code;
        result.timed_out = ran.timed_out;
        result.duration_ms = ran.duration.as_millis().try_into().unwrap_or(u64::MAX);
        if result.status == Status::Block {
            result.output = ran.output;
        }
        results.push(result);
    }
    if let Some(files) = &files {
        let _ = std::fs::remove_file(files);
    }
    if !asked.is_empty() {
        let started = std::time::Instant::now();
        let pairs: Vec<(&str, &str)> = asked.iter().map(|(_, id, q)| (*id, *q)).collect();
        let answers = match questions {
            Some(q) => match q.patch {
                Ok(patch) => {
                    ask::ask(
                        root,
                        &patch,
                        &pairs,
                        q.reviewer,
                        q.cache.as_deref(),
                        &mut stop,
                    )
                    .await
                }
                Err(why) => ask::skip_all(&pairs, &why),
            },
            None => ask::skip_all(&pairs, "questions are not asked here"),
        };
        let ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        for (i, id, _) in &asked {
            let Some(pair) = answers.get(*id) else {
                continue;
            };
            let r = &mut results[*i];
            r.duration_ms = ms;
            let (status, note) = ask::verdict(pair);
            r.status = status;
            r.note = Some(note);
            // Two skips with the same reason say nothing the note does not.
            if pair.iter().all(|a| matches!(a, ask::Answer::Skipped(_))) {
                continue;
            }
            r.output = ask::VARIANTS
                .iter()
                .zip(pair)
                .map(|(v, a)| format!("{v}: {}", ask::describe(a)))
                .collect::<Vec<_>>()
                .join("\n");
        }
    }
    // A reason turns a blocking rule, of either kind, into an overridden one.
    for r in &mut results {
        if r.status == Status::Block
            && let Some(reason) = reasons.get(&r.id)
        {
            r.status = Status::Override;
            r.reason = Some(reason.clone());
        }
    }
    Report {
        head: diff.head,
        base: diff.base,
        base_ref: diff.base_ref,
        changed_files: diff.changed_files,
        rules: results,
    }
}

/// What `ask` rules need from the caller.
pub struct Questions {
    /// The diff's patch, or why it could not be read.
    pub patch: Result<String, String>,
    /// The reviewer, or why there is none.
    pub reviewer: Result<ask::Reviewer, String>,
    /// The answer cache's directory.
    pub cache: Option<std::path::PathBuf>,
}

/// Writes the file list readable by this user only, refusing an existing file, with a
/// trailing newline so `while read` sees the last line.
fn write_private(path: &Path, changed: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    if !changed.is_empty() {
        f.write_all(changed.as_bytes())?;
        f.write_all(b"\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rules_and_defaults() {
        let rules = parse(
            r#"
            [[rule]]
            id = "a"
            run = "true"

            [[rule]]
            id = "b"
            run = "false"
            paths = ["migrations/**"]
            timeout = 5
            "#,
        )
        .unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].timeout, Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        assert_eq!(rules[0].skip_reason(&[]), None);
        assert_eq!(rules[1].timeout, Duration::from_secs(5));
        assert_eq!(
            rules[1].skip_reason(&["migrations/sqlite/x.sql".into()]),
            None
        );
        assert!(rules[1].skip_reason(&["src/main.rs".into()]).is_some());
    }

    #[test]
    fn ask_rules_and_unless_changed() {
        let rules = parse(
            r#"
            [[rule]]
            id = "docs"
            ask = " Is a user-visible change undocumented? "
            unless_changed = ["docs/**"]
            "#,
        )
        .unwrap();
        assert_eq!(
            rules[0].action,
            Action::Ask("Is a user-visible change undocumented?".into())
        );
        assert_eq!(rules[0].skip_reason(&["src/a.rs".into()]), None);
        assert_eq!(
            rules[0].skip_reason(&["src/a.rs".into(), "docs/cli.md".into()]),
            Some("a changed file matches its unless_changed")
        );
        // Exactly one of `run` and `ask`, and a question that says something.
        assert!(parse("[[rule]]\nid = \"a\"").is_err());
        assert!(parse("[[rule]]\nid = \"a\"\nrun = \"x\"\nask = \"y\"").is_err());
        assert!(parse("[[rule]]\nid = \"a\"\nask = \" \"").is_err());
    }

    #[test]
    fn rejects_bad_files() {
        assert!(parse("[[rule]]\nid = \"\"\nrun = \"x\"").is_err());
        assert!(
            parse("[[rule]]\nid = \"a\"\nrun = \"x\"\n[[rule]]\nid = \"a\"\nrun = \"y\"").is_err()
        );
        assert!(parse("[[rule]]\nid = \"a\"\nrun = \"x\"\npaths = [\"a/{\"]").is_err());
        assert!(parse("[[rule]]\nid = \"a\"\nrun = \"x\"\nwhen = 1").is_err());
        assert!(parse("").unwrap().is_empty());
    }
}
