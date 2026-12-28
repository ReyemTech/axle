//! Acceptance specs in the repository (`.axle/specs/<task short id>.toml`, docs/specs.md):
//! `axl check` runs each spec's command and compares its exit code with the spec's mark.
//!
//! A spec with no mark must pass. A spec marked `expect = "fail"` must fail; once it passes
//! (`xpass`), the check fails until the mark is removed. That is strict xfail: a mark can
//! only go stale in a red check, never silently.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{Rule, report::cell, run};

/// The specs directory, relative to the repository root.
pub const SPECS_DIR: &str = ".axle/specs";
/// A spec's timeout when it names none, in seconds (10 minutes).
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;
/// The output lines shown under a failing spec.
const OUTPUT_LINES: usize = 20;
const NO_TESTS_MATCHED: &str = "no tests matched";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpecsFile {
    #[serde(default)]
    spec: Vec<SpecEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpecEntry {
    name: String,
    run: String,
    #[serde(default)]
    expect: Expect,
    timeout: Option<u64>,
}

/// A spec's mark: what its command is expected to do today.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Expect {
    /// No mark: the command must exit 0.
    #[default]
    Pass,
    /// `expect = "fail"`: the behaviour is not built yet, so the command must fail.
    Fail,
}

/// One parsed spec.
#[derive(Debug, Clone)]
pub struct Spec {
    /// The file it came from, without `.toml`: the task's short id.
    pub file: String,
    pub name: String,
    pub run: String,
    pub expect: Expect,
    pub timeout: Duration,
}

/// What became of one spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// No mark, and it passes.
    Pass,
    /// Marked `expect = "fail"`, and it fails.
    Xfail,
    /// Marked `expect = "fail"`, but it passes: the mark is stale. Fails the check.
    Xpass,
    /// No mark, and it fails; or it times out, marked or not. Fails the check.
    Fail,
}

impl Outcome {
    pub fn of(expect: Expect, passed: bool) -> Self {
        match (expect, passed) {
            (Expect::Pass, true) => Outcome::Pass,
            (Expect::Pass, false) => Outcome::Fail,
            (Expect::Fail, false) => Outcome::Xfail,
            (Expect::Fail, true) => Outcome::Xpass,
        }
    }

    /// Whether this outcome fails the check.
    pub fn fails(self) -> bool {
        matches!(self, Outcome::Xpass | Outcome::Fail)
    }

    fn word(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Xfail => "xfail",
            Outcome::Xpass => "XPASS",
            Outcome::Fail => "FAIL",
        }
    }
}

/// One spec's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecResult {
    pub file: String,
    pub name: String,
    pub run: String,
    pub expect: Expect,
    /// The command exited 0 within its timeout.
    pub passed: bool,
    pub outcome: Outcome,
    /// The command's exit code; `None` when it timed out or was killed by a signal.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    /// The end of the command's output, for a spec that failed the check.
    pub output: String,
}

/// Parses one spec file's text; `file` is its name without `.toml`. Names and commands
/// must be non-empty, and names unique in the file.
pub fn parse(file: &str, text: &str) -> Result<Vec<Spec>, String> {
    let parsed: SpecsFile = toml::from_str(text).map_err(|e| e.message().to_string())?;
    let mut seen = HashSet::new();
    parsed
        .spec
        .into_iter()
        .map(|s| {
            let name = s.name.trim().to_string();
            if name.is_empty() {
                return Err("a spec has an empty name".to_string());
            }
            if !seen.insert(name.clone()) {
                return Err(format!("spec `{name}` appears twice"));
            }
            if s.timeout == Some(0) {
                return Err(format!("spec `{name}` has a timeout of 0"));
            }
            if s.run.trim().is_empty() {
                return Err(format!("spec `{name}` has an empty run"));
            }
            Ok(Spec {
                file: file.to_string(),
                name,
                run: s.run,
                expect: s.expect,
                timeout: Duration::from_secs(s.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS)),
            })
        })
        .collect()
}

/// The specs to run from `<root>/.axle/specs/`: every file with `all`, else the files whose
/// name (a task's short id) is in `branch`. Empty when there is no such directory or file.
pub fn select(root: &Path, all: bool, branch: Option<&str>) -> Result<Vec<Spec>, String> {
    let dir = root.join(SPECS_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{SPECS_DIR}: {e}")),
    };
    let mut files: Vec<(String, std::path::PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .filter_map(|p| Some((p.file_stem()?.to_str()?.to_string(), p)))
        .filter(|(stem, _)| all || branch.is_some_and(|b| !stem.is_empty() && b.contains(stem)))
        .collect();
    files.sort();
    let mut specs = Vec::new();
    // A bad file skips only its own specs, so the others still run (and can still fail).
    for (stem, path) in files {
        match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| parse(&stem, &text))
        {
            Ok(parsed) => specs.extend(parsed),
            Err(e) => eprintln!("axl check: {SPECS_DIR}/{stem}.toml: {e}; its specs not run"),
        }
    }
    Ok(specs)
}

/// Runs `specs` in order in `root`, each as `sh -c <run>` like a guardrail rule.
pub async fn check(root: &Path, specs: &[Spec]) -> Vec<SpecResult> {
    let mut stop = run::Stop::listen();
    let mut results = Vec::with_capacity(specs.len());
    for spec in specs {
        let command = cargo_nextest_no_tests_fail(&spec.run);
        let rule = Rule {
            id: spec.name.clone(),
            action: super::Action::Run(command.clone()),
            paths: None,
            unless_changed: None,
            timeout: spec.timeout,
        };
        let mut ran = run::run(root, &rule, &command, "", None, &mut stop).await;
        let no_tests_matched = cargo_test_command(&spec.run)
            && (ran.test_counts.is_explicit_zero()
                || (cargo_nextest_command(&spec.run) && zero_tests_output(&ran.output)));
        if no_tests_matched {
            if !ran.output.is_empty() {
                ran.output.push('\n');
            }
            ran.output.push_str(NO_TESTS_MATCHED);
        }
        let passed = ran.passed() && !no_tests_matched;
        // A timeout fails whatever the mark: a hung spec must not pass as `xfail`.
        // Selecting zero tests is also a hard failure, never an expected failure: the
        // command did not exercise the behaviour its spec names.
        let outcome = if ran.timed_out || no_tests_matched {
            Outcome::Fail
        } else {
            Outcome::of(spec.expect, passed)
        };
        results.push(SpecResult {
            file: spec.file.clone(),
            name: spec.name.clone(),
            run: spec.run.clone(),
            expect: spec.expect,
            passed,
            outcome,
            exit_code: ran.exit_code,
            timed_out: ran.timed_out,
            duration_ms: ran.duration.as_millis().try_into().unwrap_or(u64::MAX),
            output: if outcome == Outcome::Fail {
                ran.output
            } else {
                String::new()
            },
        });
    }
    results
}

/// Nextest otherwise succeeds when a filter matches no tests. Add its built-in hard failure
/// for direct `cargo nextest run` specs, keeping it before any `--` test-harness arguments.
fn cargo_nextest_no_tests_fail(command: &str) -> String {
    let Some(rest) = command.strip_prefix("cargo nextest run") else {
        return command.to_string();
    };
    if !rest.is_empty() && !rest.chars().next().is_some_and(char::is_whitespace) {
        return command.to_string();
    }
    let before_harness = rest.split_once(" -- ").map_or(rest, |(before, _)| before);
    if before_harness
        .split_whitespace()
        .any(|arg| arg == "--no-tests" || arg.starts_with("--no-tests="))
    {
        command.to_string()
    } else {
        format!("cargo nextest run --no-tests=fail{rest}")
    }
}

/// Whether a spec directly invokes Cargo's test or nextest runner.
fn cargo_test_command(command: &str) -> bool {
    cargo_command(command, "cargo test") || cargo_nextest_command(command)
}

fn cargo_nextest_command(command: &str) -> bool {
    cargo_command(command, "cargo nextest run")
}

fn cargo_command(command: &str, prefix: &str) -> bool {
    command
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace))
}

/// Nextest says this directly when its zero-test policy is configured. Cargo test's count
/// summaries are tracked by the streaming command reader, before its diagnostic tail is cut.
fn zero_tests_output(output: &str) -> bool {
    output.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        let line = line.strip_prefix("error:").unwrap_or(&line).trim();
        let line = line.trim_end_matches('.');
        line == "no tests to run" || line == "no tests matched"
    })
}

/// Whether any spec fails the check (`xpass` or `fail`).
pub fn failed(results: &[SpecResult]) -> bool {
    results.iter().any(|r| r.outcome.fails())
}

fn note(r: &SpecResult) -> String {
    if r.output.contains(NO_TESTS_MATCHED) {
        return NO_TESTS_MATCHED.to_string();
    }
    let why = if r.timed_out {
        "timed out".to_string()
    } else {
        match r.exit_code {
            Some(c) => format!("exit {c}"),
            None => "killed".into(),
        }
    };
    match r.outcome {
        Outcome::Pass => String::new(),
        Outcome::Xfail => format!("fails as marked ({why})"),
        Outcome::Xpass => "passes: remove its expect = \"fail\" mark".into(),
        Outcome::Fail => why,
    }
}

/// The terminal table, then the end of each failing spec's output, then a summary line.
pub fn human(results: &[SpecResult]) -> String {
    let name_w = results
        .iter()
        .map(|r| r.name.chars().count())
        .chain([4])
        .max()
        .unwrap_or(4);
    let file_w = results
        .iter()
        .map(|r| r.file.chars().count())
        .chain([4])
        .max()
        .unwrap_or(4);
    let mut out = format!(
        "{:name_w$}  {:file_w$}  {:6}  {:>6}  NOTE\n",
        "SPEC", "FILE", "RESULT", "TIME"
    );
    for r in results {
        out.push_str(
            format!(
                "{:name_w$}  {:file_w$}  {:6}  {:>6}  {}",
                r.name,
                r.file,
                r.outcome.word(),
                format!("{:.1}s", r.duration_ms as f64 / 1000.0),
                note(r)
            )
            .trim_end(),
        );
        out.push('\n');
    }
    for r in results.iter().filter(|r| !r.output.is_empty()) {
        out.push_str(&format!("\n--- {} ({}) ---\n", r.name, r.outcome.word()));
        let lines: Vec<&str> = r.output.lines().collect();
        for line in &lines[lines.len().saturating_sub(OUTPUT_LINES)..] {
            out.push_str(line);
            out.push('\n');
        }
    }
    let count = |o: Outcome| results.iter().filter(|r| r.outcome == o).count();
    out.push_str(&format!(
        "\nSpecs: {} pass, {} xfail, {} xpass, {} fail.",
        count(Outcome::Pass),
        count(Outcome::Xfail),
        count(Outcome::Xpass),
        count(Outcome::Fail)
    ));
    if failed(results) {
        out.push_str(" Make each fail pass; remove the expect = \"fail\" mark of each xpass.");
    }
    out.push('\n');
    out
}

/// The "Acceptance specs" block for a pull request body.
pub fn markdown(results: &[SpecResult]) -> String {
    let mut out =
        "### Acceptance specs\n\n| Spec | File | Result | Note |\n|---|---|---|---|\n".to_string();
    for r in results {
        out.push_str(&format!(
            "| `{}` | `{}` | {} | {} |\n",
            cell(&r.name),
            cell(&r.file),
            r.outcome.word(),
            cell(&note(r))
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_marks_and_defaults() {
        let specs = parse(
            "axl-12345678",
            r#"
            [[spec]]
            name = "a"
            run = "true"

            [[spec]]
            name = "b"
            run = "false"
            expect = "fail"
            timeout = 5
            "#,
        )
        .unwrap();
        assert_eq!(specs[0].expect, Expect::Pass);
        assert_eq!(specs[0].timeout, Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        assert_eq!(specs[1].expect, Expect::Fail);
        assert_eq!(specs[1].timeout, Duration::from_secs(5));
        assert_eq!(specs[1].file, "axl-12345678");
    }

    #[test]
    fn rejects_bad_files() {
        assert!(parse("f", "[[spec]]\nname = \"\"\nrun = \"x\"").is_err());
        assert!(parse("f", "[[spec]]\nname = \"a\"\nrun = \" \"").is_err());
        assert!(
            parse(
                "f",
                "[[spec]]\nname = \"a\"\nrun = \"x\"\n[[spec]]\nname = \"a\"\nrun = \"y\""
            )
            .is_err()
        );
        assert!(
            parse(
                "f",
                "[[spec]]\nname = \"a\"\nrun = \"x\"\nexpect = \"maybe\""
            )
            .is_err()
        );
        assert!(parse("f", "[[spec]]\nname = \"a\"\nrun = \"x\"\ngiven = \"y\"").is_err());
        assert!(parse("f", "[[spec]]\nname = \"a\"\nrun = \"x\"\ntimeout = 0").is_err());
        assert!(parse("f", "").unwrap().is_empty());
    }

    #[test]
    fn outcomes() {
        assert_eq!(Outcome::of(Expect::Pass, true), Outcome::Pass);
        assert_eq!(Outcome::of(Expect::Pass, false), Outcome::Fail);
        assert_eq!(Outcome::of(Expect::Fail, false), Outcome::Xfail);
        assert_eq!(Outcome::of(Expect::Fail, true), Outcome::Xpass);
        assert!(!Outcome::Xfail.fails() && Outcome::Xpass.fails());
    }

    #[tokio::test]
    async fn marked_spec_that_times_out_fails() {
        let spec = Spec {
            file: "f".into(),
            name: "hangs".into(),
            run: "sleep 5".into(),
            expect: Expect::Fail,
            timeout: Duration::from_secs(1),
        };
        let results = check(Path::new("."), &[spec]).await;
        assert_eq!(results[0].outcome, Outcome::Fail);
        assert!(results[0].timed_out);
        assert!(failed(&results));
    }
}
