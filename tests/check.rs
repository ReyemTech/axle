//! `axl check` end to end: the binary in a temp git repository with `.axle/rules.toml` and
//! `.axle/specs/`, rule and spec commands as fake executables (`fake_bin`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::common::fake_bin::fake_bin;

const AXL: &str = env!("CARGO_BIN_EXE_axl");

struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Git and axl without the user's or the system's git config (hooks, signing, templates),
/// and with a HOME of no Axle sessions, so `axl check` never posts to a real server.
fn isolated<'a>(cmd: &'a mut Command, dir: &Path) -> &'a mut Command {
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env_remove("AXL_TOKEN")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
}

fn git(dir: &Path, args: &[&str]) {
    let out = isolated(&mut Command::new("git"), dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn temp_dir() -> Repo {
    let dir = std::env::temp_dir().join(format!("axl-check-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    Repo(dir.canonicalize().unwrap())
}

/// A repository on `main` with one commit, then a branch `feature` that changes
/// `src/lib.rs` (committed) and adds `notes.txt` (untracked).
fn repo() -> Repo {
    let repo = temp_dir();
    let d = &repo.0;
    git(d, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::write(d.join("src/lib.rs"), "// one\n").unwrap();
    std::fs::write(d.join("README.md"), "readme\n").unwrap();
    git(d, &["add", "."]);
    git(d, &["commit", "-q", "-m", "init"]);
    git(d, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(d.join("src/lib.rs"), "// two\n").unwrap();
    git(d, &["commit", "-q", "-am", "change"]);
    std::fs::write(d.join("notes.txt"), "n\n").unwrap();
    repo
}

/// Writes `.axle/rules.toml` (untracked, so it is in the diff too).
fn rules(dir: &Path, text: &str) {
    std::fs::create_dir_all(dir.join(".axle")).unwrap();
    std::fs::write(dir.join(".axle/rules.toml"), text).unwrap();
}

/// A fake rule command in `<dir>/bin`: records `AXL_CHANGED_FILES` next to itself, then
/// runs `then`.
fn rule_bin(dir: &Path, name: &str, then: &str) -> PathBuf {
    fake_bin(
        &dir.join("bin"),
        name,
        &format!(
            "#!/bin/sh\nprintf '%s' \"$AXL_CHANGED_FILES\" > \"$(dirname \"$0\")/$(basename \"$0\").files\"\n{then}\n"
        ),
    )
}

fn axl(dir: &Path, args: &[&str]) -> Output {
    isolated(&mut Command::new(AXL), dir)
        .arg("check")
        .args(args)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_passing_rule_gets_the_changed_files_and_exits_0() {
    let repo = repo();
    let bin = rule_bin(&repo.0, "ok", "exit 0");
    rules(
        &repo.0,
        &format!("[[rule]]\nid = \"ok\"\nrun = \"{}\"\n", bin.display()),
    );
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("no rule blocks"), "{text}");
    assert!(text.contains("### Guardrails"), "{text}");
    assert!(text.contains("| `ok` | pass |"), "{text}");
    // No Axle session runs it: the result is not recorded, and that changes nothing.
    assert!(
        stderr(&out).contains("axl check: not recorded (no Axle session found)"),
        "{}",
        stderr(&out)
    );
    // Committed and untracked changes since the merge-base with main; README.md is unchanged.
    // `bin/` is the fake's own directory, untracked too.
    let files = std::fs::read_to_string(repo.0.join("bin/ok.files")).unwrap();
    let files: Vec<&str> = files.lines().collect();
    assert!(files.contains(&"src/lib.rs"), "{files:?}");
    assert!(files.contains(&"notes.txt"), "{files:?}");
    assert!(files.contains(&".axle/rules.toml"), "{files:?}");
    assert!(!files.contains(&"README.md"), "{files:?}");
}

#[test]
fn a_failing_rule_blocks_with_exit_1_and_its_output() {
    let repo = repo();
    let ok = rule_bin(&repo.0, "ok", "exit 0");
    let bad = rule_bin(
        &repo.0,
        "bad",
        "echo 'metered.rs misses task_push' >&2\nexit 3",
    );
    rules(
        &repo.0,
        &format!(
            "[[rule]]\nid = \"ok\"\nrun = \"{}\"\n\n[[rule]]\nid = \"metered\"\nrun = \"{}\"\n",
            ok.display(),
            bad.display()
        ),
    );
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("1 rule(s) block"), "{text}");
    assert!(text.contains("metered.rs misses task_push"), "{text}");
    assert!(text.contains("| `metered` | BLOCK | exit 3 |"), "{text}");

    let out = axl(&repo.0, &["--json"]);
    assert_eq!(out.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let rules = json["rules"].as_array().unwrap();
    assert_eq!(rules[0]["status"], "pass");
    assert_eq!(rules[1]["status"], "block");
    assert_eq!(rules[1]["exit_code"], 3);
    assert_eq!(json["base_ref"], "main");
}

#[test]
fn a_reason_overrides_a_blocking_rule() {
    let repo = repo();
    let bad = rule_bin(&repo.0, "bad", "exit 1");
    rules(
        &repo.0,
        &format!("[[rule]]\nid = \"docs\"\nrun = \"{}\"\n", bad.display()),
    );
    let out = axl(
        &repo.0,
        &[
            "--reason",
            "docs=no user-visible change",
            "--reason",
            "nope=x",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("| `docs` | overridden | exit 1; reason: no user-visible change |"),
        "{text}"
    );
    assert!(stderr(&out).contains("no rule `nope`"), "{}", stderr(&out));
}

#[test]
fn a_rule_whose_paths_match_nothing_is_skipped() {
    let repo = repo();
    let bad = rule_bin(&repo.0, "bad", "exit 1");
    let ok = rule_bin(&repo.0, "ok", "exit 0");
    rules(
        &repo.0,
        &format!(
            "[[rule]]\nid = \"migrations\"\nrun = \"{}\"\npaths = [\"migrations/**\"]\n\n\
             [[rule]]\nid = \"src\"\nrun = \"{}\"\npaths = [\"src/**/*.rs\"]\n",
            bad.display(),
            ok.display()
        ),
    );
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("| `migrations` | skipped |"), "{text}");
    assert!(text.contains("| `src` | pass |"), "{text}");
    assert!(
        !repo.0.join("bin/bad.files").exists(),
        "the skipped rule ran"
    );
}

#[test]
fn a_rule_that_times_out_blocks() {
    let repo = repo();
    let slow = rule_bin(&repo.0, "slow", "sleep 30");
    rules(
        &repo.0,
        &format!(
            "[[rule]]\nid = \"slow\"\nrun = \"{}\"\ntimeout = 1\n",
            slow.display()
        ),
    );
    let started = std::time::Instant::now();
    let out = axl(&repo.0, &[]);
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("| `slow` | BLOCK | timed out |"), "{text}");
    assert!(text.contains("timed out after 1 s"), "{text}");
}

#[test]
fn no_rules_file_fails_open() {
    let repo = repo();
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert_eq!(
        stderr(&out),
        "axl check: no rules in .axle/rules.toml; nothing checked\n"
    );
}

#[test]
fn a_bad_rules_file_fails_open() {
    let repo = repo();
    rules(&repo.0, "[[rule]]\nid = \"x\"\n");
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stderr(&out).contains(".axle/rules.toml"),
        "{}",
        stderr(&out)
    );
    assert_eq!(stderr(&out).lines().count(), 1, "{}", stderr(&out));
}

#[test]
fn outside_a_git_repository_fails_open() {
    let dir = temp_dir();
    let bad = rule_bin(&dir.0, "bad", "exit 1");
    rules(
        &dir.0,
        &format!("[[rule]]\nid = \"x\"\nrun = \"{}\"\n", bad.display()),
    );
    let out = axl(&dir.0, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        stderr(&out),
        "axl check: not in a git repository; nothing checked\n"
    );
    assert!(!dir.0.join("bin/bad.files").exists(), "the rule ran");
}

#[test]
fn a_large_diff_passes_the_list_in_a_file() {
    let repo = repo();
    let many = repo.0.join("many");
    std::fs::create_dir_all(&many).unwrap();
    // About 74 KB of names: over the 64 KiB cap on AXL_CHANGED_FILES.
    for i in 0..2000 {
        std::fs::write(many.join(format!("file-with-a-long-name-{i:05}.txt")), "").unwrap();
    }
    let bin = rule_bin(
        &repo.0,
        "big",
        "test -z \"$AXL_CHANGED_FILES\" && n=0 && while read -r f; do n=$((n+1)); last=$f; done < \"$AXL_CHANGED_FILES_FILE\" && test \"$n\" -gt 2000 && test \"$last\" = src/lib.rs",
    );
    rules(
        &repo.0,
        &format!("[[rule]]\nid = \"big\"\nrun = \"{}\"\n", bin.display()),
    );
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
}

#[test]
fn an_interrupted_check_stops_the_rule_and_does_not_pass() {
    let repo = repo();
    // The rule records its background child's pid, then waits.
    let slow = rule_bin(
        &repo.0,
        "slow",
        "sleep 60 &\necho $! > \"$(dirname \"$0\")/child.pid\"\nwait",
    );
    rules(
        &repo.0,
        &format!("[[rule]]\nid = \"slow\"\nrun = \"{}\"\n", slow.display()),
    );
    let child = isolated(&mut Command::new(AXL), &repo.0)
        .arg("check")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid_file = repo.0.join("bin/child.pid");
    let started = std::time::Instant::now();
    while std::fs::read_to_string(&pid_file).map_or(true, |s| !s.ends_with('\n')) {
        assert!(started.elapsed().as_secs() < 20, "the rule never started");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let sleeper: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: plain kill(2) on the axl child this test spawned.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    assert!(stderr(&out).contains("interrupted"), "{}", stderr(&out));
    // The rule's background child is gone (killed with its group, and reaped by init).
    let gone = (0..100).any(|_| {
        // SAFETY: signal 0 only checks whether the pid exists.
        let alive = unsafe { libc::kill(sleeper, 0) } == 0;
        if alive {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        !alive
    });
    assert!(gone, "the rule's child {sleeper} still runs");
}

/// [`repo`] on a branch named for task `axl-1234abcd`, with `.axle/specs/<file>.toml`.
fn spec_repo(files: &[(&str, &str)]) -> Repo {
    let repo = repo();
    git(
        &repo.0,
        &["checkout", "-q", "-b", "feat/axl-1234abcd-specs"],
    );
    std::fs::create_dir_all(repo.0.join(".axle/specs")).unwrap();
    for (file, text) in files {
        std::fs::write(repo.0.join(format!(".axle/specs/{file}.toml")), text).unwrap();
    }
    repo
}

fn spec(name: &str, bin: &Path, mark: &str) -> String {
    format!(
        "[[spec]]\nname = \"{name}\"\nrun = \"{}\"\n{mark}\n",
        bin.display()
    )
}

#[test]
fn specs_have_four_outcomes_and_xpass_or_fail_exits_1() {
    let dir = temp_dir();
    let ok = rule_bin(&dir.0, "ok", "exit 0");
    let bad = rule_bin(&dir.0, "bad", "echo 'expected 429, got 200'\nexit 2");
    let text = [
        spec("passes", &ok, ""),
        spec("not-built", &bad, "expect = \"fail\""),
        spec("stale-mark", &ok, "expect = \"fail\""),
        spec("broken", &bad, ""),
    ]
    .join("\n");
    let repo = spec_repo(&[("axl-1234abcd", &text)]);
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("### Acceptance specs"), "{text}");
    assert!(
        text.contains("| `passes` | `axl-1234abcd` | pass |  |"),
        "{text}"
    );
    assert!(
        text.contains("| `not-built` | `axl-1234abcd` | xfail | fails as marked (exit 2) |"),
        "{text}"
    );
    assert!(
        text.contains(
            "| `stale-mark` | `axl-1234abcd` | XPASS | passes: remove its expect = \"fail\" mark |"
        ),
        "{text}"
    );
    assert!(
        text.contains("| `broken` | `axl-1234abcd` | FAIL | exit 2 |"),
        "{text}"
    );
    assert!(
        text.contains("Specs: 1 pass, 1 xfail, 1 xpass, 1 fail."),
        "{text}"
    );
    // Only the failing spec's output is shown.
    assert_eq!(text.matches("expected 429, got 200").count(), 1, "{text}");

    let out = axl(&repo.0, &["--json"]);
    assert_eq!(out.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let outcomes: Vec<&str> = json["specs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["pass", "xfail", "xpass", "fail"]);
    assert_eq!(json["specs"][1]["expect"], "fail");
    assert_eq!(json["specs"][1]["passed"], false);
    assert!(json.get("rules").is_none(), "{json}");
}

#[test]
fn pass_and_xfail_exit_0() {
    let dir = temp_dir();
    let ok = rule_bin(&dir.0, "ok", "exit 0");
    let bad = rule_bin(&dir.0, "bad", "exit 1");
    let text = format!(
        "{}\n{}",
        spec("a", &ok, ""),
        spec("b", &bad, "expect = \"fail\"")
    );
    let repo = spec_repo(&[("axl-1234abcd", &text)]);
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(stdout(&out).contains("Specs: 1 pass, 1 xfail, 0 xpass, 0 fail."));
    // No rules ran, so nothing is posted.
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
}

#[test]
fn a_spec_that_times_out_fails() {
    let dir = temp_dir();
    let slow = rule_bin(&dir.0, "slow", "sleep 30");
    let text = format!("{}timeout = 1\n", spec("slow", &slow, ""));
    let repo = spec_repo(&[("axl-1234abcd", &text)]);
    let started = std::time::Instant::now();
    let out = axl(&repo.0, &[]);
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("| `slow` | `axl-1234abcd` | FAIL | timed out |"),
        "{text}"
    );
    assert!(text.contains("timed out after 1 s"), "{text}");
}

#[test]
fn by_default_only_the_branch_task_spec_file_runs() {
    let dir = temp_dir();
    let ok = rule_bin(&dir.0, "ok", "exit 0");
    let bad = rule_bin(&dir.0, "bad", "exit 1");
    let mine = spec("mine", &ok, "");
    let other = spec("other", &bad, "");
    let repo = spec_repo(&[("axl-1234abcd", &mine), ("axl-99999999", &other)]);
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(!stdout(&out).contains("other"), "{}", stdout(&out));

    let out = axl(&repo.0, &["--all"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stdout(&out).contains("| `other` | `axl-99999999` | FAIL | exit 1 |"),
        "{}",
        stdout(&out)
    );

    // A branch with no spec file and no rules: nothing to check.
    git(&repo.0, &["checkout", "-q", "-b", "elsewhere"]);
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
}

#[test]
fn rules_and_specs_run_together_and_no_report_posts_nothing() {
    let dir = temp_dir();
    let ok = rule_bin(&dir.0, "ok", "exit 0");
    let bad = rule_bin(&dir.0, "bad", "exit 1");
    let repo = spec_repo(&[("axl-1234abcd", &spec("broken", &bad, ""))]);
    rules(
        &repo.0,
        &format!("[[rule]]\nid = \"ok\"\nrun = \"{}\"\n", ok.display()),
    );
    let out = axl(&repo.0, &["--no-report"]);
    // The rule passes; the failing spec alone fails the check.
    assert_eq!(out.status.code(), Some(1));
    let text = stdout(&out);
    assert!(text.contains("| `ok` | pass |"), "{text}");
    assert!(
        text.contains("| `broken` | `axl-1234abcd` | FAIL |"),
        "{text}"
    );
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
}

#[test]
fn a_bad_spec_file_skips_only_its_own_specs() {
    let dir = temp_dir();
    let bad = rule_bin(&dir.0, "bad", "exit 1");
    let repo = spec_repo(&[
        ("axl-1234abcd", "[[spec]]\nname = \"x\"\n"),
        ("axl-99999999", &spec("broken", &bad, "")),
    ]);
    let out = axl(&repo.0, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stderr(&out).contains(".axle/specs/axl-1234abcd.toml"),
        "{}",
        stderr(&out)
    );
    // With --all the other file's failing spec still runs and fails the check.
    let out = axl(&repo.0, &["--all"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stdout(&out).contains("| `broken` |"), "{}", stdout(&out));
}
