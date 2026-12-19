//! `axl check`: the repository's guardrail rules (`.axle/rules.toml`), run on the diff
//! against the merge-base with the default branch (docs/guardrails.md).
//!
//! Each `[[rule]]` is a shell command. Exit 0 passes; anything else (a timeout included)
//! blocks, unless the caller gives that rule a reason. [`Report`] is serializable so the
//! server can record it later.

pub mod git;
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
    run: String,
    #[serde(default)]
    paths: Vec<String>,
    timeout: Option<u64>,
}

/// One parsed rule.
#[derive(Debug)]
pub struct Rule {
    pub id: String,
    pub run: String,
    /// `None` when the rule runs on every diff.
    pub paths: Option<GlobSet>,
    pub timeout: Duration,
}

impl Rule {
    /// Whether the rule applies to this diff: always without `paths`, else when a changed
    /// file matches one of them.
    pub fn applies(&self, changed: &[String]) -> bool {
        self.paths
            .as_ref()
            .is_none_or(|set| changed.iter().any(|f| set.is_match(f)))
    }
}

/// Parses a rules file's text. Ids must be non-empty and unique, and every glob valid.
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
            let paths = if spec.paths.is_empty() {
                None
            } else {
                let mut set = GlobSetBuilder::new();
                for p in &spec.paths {
                    set.add(Glob::new(p).map_err(|e| format!("rule `{id}`: {e}"))?);
                }
                Some(set.build().map_err(|e| format!("rule `{id}`: {e}"))?)
            };
            Ok(Rule {
                id,
                run: spec.run,
                paths,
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
    /// The command failed or timed out, and no reason was given: the check fails.
    Block,
    /// The command failed or timed out, and the caller gave a reason.
    Override,
    /// No changed file matches the rule's `paths`; it did not run.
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
    /// The end of the command's stdout and stderr, for a rule that did not pass.
    pub output: String,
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

/// Runs `rules` in order on `diff` in `root`. `reasons` maps rule id to its reason.
pub async fn check(
    root: &Path,
    diff: git::Diff,
    rules: &[Rule],
    reasons: &BTreeMap<String, String>,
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
    for rule in rules {
        if !rule.applies(&diff.changed_files) {
            results.push(RuleResult {
                id: rule.id.clone(),
                status: Status::Skip,
                exit_code: None,
                timed_out: false,
                duration_ms: 0,
                reason: None,
                output: String::new(),
            });
            continue;
        }
        let ran = run::run(root, rule, &changed, files.as_deref(), &mut stop).await;
        let reason = reasons.get(&rule.id).cloned();
        let status = match (ran.passed(), &reason) {
            (true, _) => Status::Pass,
            (false, Some(_)) => Status::Override,
            (false, None) => Status::Block,
        };
        results.push(RuleResult {
            id: rule.id.clone(),
            status,
            exit_code: ran.exit_code,
            timed_out: ran.timed_out,
            duration_ms: ran.duration.as_millis().try_into().unwrap_or(u64::MAX),
            reason: if status == Status::Override {
                reason
            } else {
                None
            },
            output: if status == Status::Pass {
                String::new()
            } else {
                ran.output
            },
        });
    }
    if let Some(files) = &files {
        let _ = std::fs::remove_file(files);
    }
    Report {
        head: diff.head,
        base: diff.base,
        base_ref: diff.base_ref,
        changed_files: diff.changed_files,
        rules: results,
    }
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
        assert!(rules[0].applies(&[]));
        assert_eq!(rules[1].timeout, Duration::from_secs(5));
        assert!(rules[1].applies(&["migrations/sqlite/x.sql".into()]));
        assert!(!rules[1].applies(&["src/main.rs".into()]));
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
