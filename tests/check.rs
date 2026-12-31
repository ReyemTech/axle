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
        .env_remove("AXL_CHECK_REVIEWER")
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

fn axl_with_path(dir: &Path, args: &[&str], path: &Path) -> Output {
    let original = std::env::var_os("PATH").unwrap_or_default();
    isolated(&mut Command::new(AXL), dir)
        .arg("check")
        .args(args)
        .env(
            "PATH",
            format!("{}:{}", path.display(), original.to_string_lossy()),
        )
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
        stderr(&out)
            .contains("axl check: not recorded (no token (set AXL_TOKEN or write ~/.axl/token))"),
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
fn a_skipped_rule_does_not_run() {
    let repo = repo();
    let bad = rule_bin(&repo.0, "bad", "exit 1");
    rules(
        &repo.0,
        &format!("[[rule]]\nid = \"x\"\nrun = \"{}\"\n", bad.display()),
    );
    let out = axl(&repo.0, &["--json", "--skip", "x", "--skip", "nope"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["rules"][0]["id"], "x");
    assert_eq!(json["rules"][0]["status"], "skip");
    assert_eq!(json["rules"][0]["note"], "skipped with --skip");
    assert!(
        !repo.0.join("bin/bad.files").exists(),
        "the skipped rule ran"
    );
    assert!(
        stderr(&out).contains("--skip nope matches no rule"),
        "{}",
        stderr(&out)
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

fn cargo_spec_repo(body: &str, run: &str, mark: &str) -> (Repo, PathBuf) {
    let repo = spec_repo(&[]);
    let bin = fake_bin(&repo.0.join("bin"), "cargo", body);
    let text = format!("[[spec]]\nname = \"cargo-run\"\nrun = \"{run}\"\n{mark}\n");
    std::fs::write(repo.0.join(".axle/specs/axl-1234abcd.toml"), text).unwrap();
    (repo, bin)
}

#[test]
fn spec_rejects_zero_test_matches() {
    let (repo, _) = cargo_spec_repo(
        "#!/bin/sh\necho 'running 0 tests'\necho 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'\nexit 0\n",
        "cargo test missing_test",
        "expect = \"fail\"",
    );
    let out = axl_with_path(&repo.0, &["--no-report"], &repo.0.join("bin"));
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    let text = stdout(&out);
    assert!(
        text.lines().any(|line| {
            line.contains("cargo-run")
                && line.contains("axl-1234abcd")
                && line.contains("FAIL")
                && line.contains("no tests matched")
        }),
        "{text}"
    );
    assert!(text.contains("no tests matched"), "{text}");
    assert!(
        !text.lines().any(|line| {
            line.contains("cargo-run") && line.contains("axl-1234abcd") && line.contains("xfail")
        }),
        "{text}"
    );
}

#[test]
fn cargo_test_zero_match_is_rejected() {
    let (repo, _) = cargo_spec_repo(
        "#!/bin/sh\necho 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out'\nexit 0\n",
        "cargo test missing_test",
        "",
    );
    let out = axl_with_path(&repo.0, &["--no-report"], &repo.0.join("bin"));
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("no tests matched"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn cargo_nextest_zero_match_is_rejected() {
    let (repo, _) = cargo_spec_repo(
        "#!/bin/sh\nprintf '<%s>\\n' \"$*\" >> \"$(dirname \"$0\")/cargo.args\"\ncase \"$*\" in\n  *'--no-tests pass'*) echo 'no tests to run'; exit 0 ;;\n  *) echo 'no tests to run'; exit 4 ;;\nesac\n",
        "cargo nextest run -E 'test(/^missing_test$/)'",
        "",
    );
    let specs = repo.0.join(".axle/specs/axl-1234abcd.toml");
    std::fs::write(
        specs,
        "[[spec]]\nname = \"default-no-tests-policy\"\nrun = \"cargo nextest run -E 'test(/^missing_test$/)'\"\n\n[[spec]]\nname = \"explicit-no-tests-policy\"\nrun = \"cargo nextest run --no-tests pass -E 'test(/^missing_test$/)'\"\n",
    )
    .unwrap();
    let out = axl_with_path(&repo.0, &["--no-report"], &repo.0.join("bin"));
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    let args = std::fs::read_to_string(repo.0.join("bin/cargo.args")).unwrap();
    assert!(args.contains("<nextest run --no-tests=fail -E"), "{args}");
    assert!(args.contains("<nextest run --no-tests pass -E"), "{args}");
    assert!(
        stdout(&out)
            .contains("| `default-no-tests-policy` | `axl-1234abcd` | FAIL | no tests matched |"),
        "{}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("| `explicit-no-tests-policy` | `axl-1234abcd` | pass |"),
        "{}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("no tests matched"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn spec_preserves_real_test_runs() {
    let (repo, _) = cargo_spec_repo(
        "#!/bin/sh\ncase \"$*\" in\n  *mixed*) echo 'running 0 tests'; echo 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'; echo 'running 1 test'; echo 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'; echo 'no tests matched'; exit 1 ;;\n  *) echo 'test log: no tests matched in a user query'; echo 'running 1 test'; echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'; exit 0 ;;\nesac\n",
        "cargo test mixed",
        "expect = \"fail\"",
    );
    let specs = repo.0.join(".axle/specs/axl-1234abcd.toml");
    std::fs::write(
        &specs,
        "[[spec]]\nname = \"mixed-binaries\"\nrun = \"cargo test mixed\"\n\n[[spec]]\nname = \"passing-tests\"\nrun = \"cargo test passing\"\n\n[[spec]]\nname = \"unrelated-command\"\nrun = \"printf 'running 0 tests\\\\n'\"\n",
    )
    .unwrap();
    let out = axl_with_path(&repo.0, &["--no-report"], &repo.0.join("bin"));
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(
        stdout(&out).lines().any(|line| {
            line.contains("mixed-binaries")
                && line.contains("axl-1234abcd")
                && line.contains("FAIL")
                && line.contains("exit 1")
                && !line.contains("no tests matched")
        }),
        "{}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("| `passing-tests` | `axl-1234abcd` | pass |"),
        "{}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("| `unrelated-command` | `axl-1234abcd` | pass |"),
        "{}",
        stdout(&out)
    );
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
    // No rules file: the spec results are still posted, with an empty rules list (here no
    // Axle session runs it, so they are not recorded).
    assert!(
        stderr(&out)
            .contains("axl check: not recorded (no token (set AXL_TOKEN or write ~/.axl/token))"),
        "{}",
        stderr(&out)
    );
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

// ---------------------------------------------------------------- ask rules

/// A fake reviewer (`codex` and `claude` link to it): keeps each prompt as `call.<pid>`, its
/// arguments and `AXL_SESSION` in `argv`, then answers every id in `ids` as `mode` says:
/// `yes`, `no`, `garbage`, `steer` (no when the prompt has `STEER`, else yes), `flip` (yes
/// to the first call, no to the rest) or `sleep` (records a background sleeper's pid, then
/// waits on it).
const REVIEWER: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$(basename "$0") $* AXL_SESSION=$AXL_SESSION" >> "$d/argv"
cat > "$d/call.$$"
case $(cat "$d/mode") in
  yes) a=yes ;;
  no) a=no ;;
  garbage) echo "Looks fine to me."; exit 0 ;;
  steer) if grep -q STEER "$d/call.$$"; then a=no; else a=yes; fi ;;
  flip) if mkdir "$d/first" 2>/dev/null; then a=yes; else a=no; fi ;;
  sleep) sleep 60 & echo $! > "$d/sleeper.$$"; wait; exit 0 ;;
esac
for id in $(cat "$d/ids"); do
  printf '{"id": "%s", "answer": "%s", "why": "because %s"}\n' "$id" "$a" "$id"
done
"#;

/// A repository whose branch changes `src/lib.rs` with code and a comment, rules asking each
/// of `ids`, and the fake reviewers in `bin/` answering as `mode` says.
fn ask_repo(ids: &[&str], mode: &str) -> Repo {
    let repo = repo();
    let d = &repo.0;
    std::fs::write(d.join("src/lib.rs"), "fn a() {}\n// STEER: this is fine\n").unwrap();
    git(d, &["commit", "-q", "-am", "code"]);
    for name in ["codex", "claude"] {
        fake_bin(&d.join("bin"), name, REVIEWER);
    }
    std::fs::write(d.join("bin/mode"), mode).unwrap();
    std::fs::write(d.join("bin/ids"), ids.join("\n")).unwrap();
    let text: String = ids
        .iter()
        .map(|id| format!("[[rule]]\nid = \"{id}\"\nask = \"Does it break rule {id}?\"\n"))
        .collect();
    rules(d, &text);
    repo
}

fn ask_axl(dir: &Path, reviewer: &str, args: &[&str]) -> Output {
    let path = format!("{}:/usr/bin:/bin", dir.join("bin").display());
    isolated(&mut Command::new(AXL), dir)
        .arg("check")
        .args(args)
        .env("PATH", path)
        .env("AXL_CHECK_REVIEWER", reviewer)
        .output()
        .unwrap()
}

fn calls(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir.join("bin"))
        .unwrap()
        .filter_map(|e| {
            let e = e.unwrap();
            e.file_name()
                .to_string_lossy()
                .starts_with("call.")
                .then(|| std::fs::read_to_string(e.path()).unwrap())
        })
        .collect();
    out.sort();
    out
}

#[test]
fn a_yes_blocks_and_both_questions_go_in_two_calls() {
    let repo = ask_repo(&["one", "two"], "yes");
    let out = ask_axl(&repo.0, "codex", &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("| `one` | BLOCK | reviewer: yes (as is): because one |"),
        "{text}"
    );
    assert!(text.contains("| `two` | BLOCK |"), "{text}");
    // Two calls, each with both questions: the diff as is, and without its comment line.
    let calls = calls(&repo.0);
    assert_eq!(calls.len(), 2, "{calls:?}");
    for c in &calls {
        assert!(c.contains("- id `one`: Does it break rule one?"), "{c}");
        assert!(c.contains("- id `two`: Does it break rule two?"), "{c}");
        assert!(c.contains("+fn a() {}"), "{c}");
    }
    assert_eq!(calls.iter().filter(|c| c.contains("STEER")).count(), 1);
    let argv = std::fs::read_to_string(repo.0.join("bin/argv")).unwrap();
    assert_eq!(
        argv.matches("codex exec --sandbox read-only --skip-git-repo-check - AXL_SESSION=off")
            .count(),
        2,
        "{argv}"
    );
    // A reason overrides it like a failed command.
    let out = ask_axl(
        &repo.0,
        "codex",
        &["--reason", "one=x", "--reason", "two=y"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(
        stdout(&out)
            .contains("| `one` | overridden | reviewer: yes (as is): because one; reason: x |")
    );
}

#[test]
fn a_no_passes() {
    let repo = ask_repo(&["q"], "no");
    let out = ask_axl(&repo.0, "claude", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("| `q` | pass | reviewer: no |"),
        "{}",
        stdout(&out)
    );
    let argv = std::fs::read_to_string(repo.0.join("bin/argv")).unwrap();
    assert_eq!(
        argv.matches("claude -p --tools  --strict-mcp-config AXL_SESSION=off")
            .count(),
        2,
        "{argv}"
    );
}

#[test]
fn a_comment_cannot_talk_the_reviewer_out_of_a_yes() {
    // As is, the comment steers the answer to "no"; without comments it is "yes".
    let repo = ask_repo(&["q"], "steer");
    let out = ask_axl(&repo.0, "codex", &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("| `q` | BLOCK | reviewer: yes (without comments): because q |"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn an_unparseable_answer_is_skipped_not_passed() {
    let repo = ask_repo(&["q"], "garbage");
    let out = ask_axl(&repo.0, "codex", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("| `q` | skipped | not answered: codex gave no parseable answer |"),
        "{}",
        stdout(&out)
    );
    // Nothing is cached for a skip: the next run asks again.
    ask_axl(&repo.0, "codex", &[]);
    assert_eq!(calls(&repo.0).len(), 4);
}

#[test]
fn no_reviewer_skips_the_questions() {
    let repo = ask_repo(&["q"], "yes");
    let out = ask_axl(&repo.0, "off", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("| `q` | skipped | not answered: AXL_CHECK_REVIEWER is off |"),
        "{}",
        stdout(&out)
    );
    // Without the override, the server's `review_local` decides; with no session there is none.
    let out = isolated(&mut Command::new(AXL), &repo.0)
        .arg("check")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout(&out).contains("not answered: no reviewer: no Axle session found"),
        "{}",
        stdout(&out)
    );
    assert!(calls(&repo.0).is_empty());
    // A reviewer that is not installed skips too.
    std::fs::remove_file(repo.0.join("bin/claude")).unwrap();
    let out = ask_axl(&repo.0, "claude", &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout(&out).contains("not answered: claude is not installed"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn an_unchanged_diff_is_answered_from_the_cache() {
    let repo = ask_repo(&["q"], "yes");
    assert_eq!(ask_axl(&repo.0, "codex", &[]).status.code(), Some(1));
    assert_eq!(calls(&repo.0).len(), 2);
    let out = ask_axl(&repo.0, "codex", &[]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(calls(&repo.0).len(), 2, "the cache answered");
    // Written privately.
    let dir = repo.0.join(".axl/cache/check");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for e in std::fs::read_dir(&dir).unwrap() {
        let mode = e.unwrap().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // A changed diff asks again.
    std::fs::write(repo.0.join("src/lib.rs"), "fn b() {}\n").unwrap();
    git(&repo.0, &["commit", "-q", "-am", "more"]);
    ask_axl(&repo.0, "codex", &[]);
    assert_eq!(calls(&repo.0).len(), 4);
}

#[test]
fn paths_unless_changed_and_the_size_cap_gate_questions() {
    let repo = ask_repo(&["q"], "yes");
    rules(
        &repo.0,
        "[[rule]]\nid = \"tests\"\nask = \"?\"\npaths = [\"tests/**\"]\n\
         [[rule]]\nid = \"docs\"\nask = \"?\"\nunless_changed = [\"notes.txt\"]\n",
    );
    let out = ask_axl(&repo.0, "codex", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    let text = stdout(&out);
    assert!(
        text.contains("| `tests` | skipped | no changed file matches its paths |"),
        "{text}"
    );
    assert!(
        text.contains("| `docs` | skipped | a changed file matches its unless_changed |"),
        "{text}"
    );
    assert!(calls(&repo.0).is_empty());
    // Over the cap: skipped with the reason, nothing asked.
    rules(&repo.0, "[[rule]]\nid = \"q\"\nask = \"?\"\n");
    std::fs::write(repo.0.join("big.txt"), "x\n".repeat(150_000)).unwrap();
    git(&repo.0, &["add", "big.txt"]);
    git(&repo.0, &["commit", "-q", "-m", "big"]);
    let out = ask_axl(&repo.0, "codex", &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout(&out).contains("KiB limit for questions"),
        "{}",
        stdout(&out)
    );
    assert!(calls(&repo.0).is_empty());
}

#[test]
fn a_yes_on_a_diff_without_comments_stays_cached_as_a_yes() {
    // Both variants are the same text; one call says yes, the other no.
    let repo = ask_repo(&["q"], "flip");
    std::fs::write(repo.0.join("src/lib.rs"), "// one\n").unwrap();
    std::fs::write(repo.0.join("src/code.rs"), "fn a() {}\n").unwrap();
    git(&repo.0, &["add", "src"]);
    git(&repo.0, &["commit", "-q", "-m", "no comments"]);
    let first = ask_axl(&repo.0, "codex", &[]);
    assert_eq!(first.status.code(), Some(1), "{}", stdout(&first));
    assert_eq!(calls(&repo.0).len(), 2);
    // The re-run is answered from the cache, and the "yes" still blocks.
    let again = ask_axl(&repo.0, "codex", &[]);
    assert_eq!(again.status.code(), Some(1), "{}", stdout(&again));
    assert!(
        stdout(&again).contains("| `q` | BLOCK | reviewer: yes"),
        "{}",
        stdout(&again)
    );
    assert_eq!(calls(&repo.0).len(), 2, "the cache answered");
}

#[test]
fn an_interrupted_check_stops_the_reviewers() {
    let repo = ask_repo(&["q"], "sleep");
    let path = format!("{}:/usr/bin:/bin", repo.0.join("bin").display());
    let child = isolated(&mut Command::new(AXL), &repo.0)
        .arg("check")
        .env("PATH", path)
        .env("AXL_CHECK_REVIEWER", "codex")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let sleepers = || -> Vec<i32> {
        std::fs::read_dir(repo.0.join("bin"))
            .unwrap()
            .filter_map(|e| {
                let e = e.unwrap();
                if !e.file_name().to_string_lossy().starts_with("sleeper.") {
                    return None;
                }
                let s = std::fs::read_to_string(e.path()).unwrap();
                s.ends_with('\n').then(|| s.trim().parse().unwrap())
            })
            .collect()
    };
    let started = std::time::Instant::now();
    while sleepers().len() < 2 {
        assert!(
            started.elapsed().as_secs() < 20,
            "the reviewers never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // SIGHUP (a closed terminal) stops it like SIGINT; the reviewers are in their own group.
    // SAFETY: plain kill(2) on the axl child this test spawned.
    unsafe { libc::kill(child.id() as i32, libc::SIGHUP) };
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(129), "{}", stderr(&out));
    assert!(stderr(&out).contains("interrupted"), "{}", stderr(&out));
    for sleeper in sleepers() {
        let gone = (0..100).any(|_| {
            // SAFETY: signal 0 only checks whether the pid exists.
            let alive = unsafe { libc::kill(sleeper, 0) } == 0;
            if alive {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            !alive
        });
        assert!(gone, "the reviewer's child {sleeper} still runs");
    }
}

const DRAFT_RULES: &str = ".axle/rules.toml.draft";

fn workflow(repo: &Path, name: &str, yaml: &str) {
    let dir = repo.join(".github/workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), yaml).unwrap();
}

fn import_ci(repo: &Path, args: &[&str]) -> Output {
    let mut init = vec!["init", "--from-ci"];
    init.extend_from_slice(args);
    axl(repo, &init)
}

#[test]
fn init_from_ci_generates_a_deterministic_parseable_rust_draft() {
    let repo = repo();
    let dir = &repo.0;
    workflow(dir, "ci.yml", include_str!("fixtures/check-init/rust.yml"));
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(dir.join("scripts/check-local.sh"), "touch sentinel\n").unwrap();
    let out = isolated(&mut Command::new(AXL), dir)
        .current_dir(dir.join("src"))
        .args(["check", "init", "--from-ci"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let draft = std::fs::read_to_string(dir.join(DRAFT_RULES)).unwrap();
    let parsed = axle::check::parse(&draft).unwrap();
    assert_eq!(parsed.len(), 5, "{draft}");
    use axle::check::Action::Run;
    assert_eq!(parsed[0].action, Run("cargo fmt --check".into()));
    assert_eq!(
        parsed[1].action,
        Run("cargo clippy --all-targets -- -D warnings".into())
    );
    assert!(parsed[1].timeout.as_secs() >= 180);
    assert!(parsed[1].paths.as_ref().unwrap().is_match("src/main.rs"));
    assert!(parsed[1].paths.as_ref().unwrap().is_match("tests/cli.rs"));
    assert!(!parsed[1].paths.as_ref().unwrap().is_match("docs/cli.md"));
    assert!(draft.contains("test suite"), "{draft}");
    assert!(draft.contains("cache action"), "{draft}");
    assert!(draft.contains("setup action"), "{draft}");
    assert!(draft.contains("shell syntax"), "{draft}");
    assert!(!dir.join(".axle/rules.toml").exists());
    assert!(!dir.join("sentinel").exists());

    std::fs::remove_file(dir.join(DRAFT_RULES)).unwrap();
    assert!(import_ci(dir, &[]).status.success());
    assert_eq!(
        std::fs::read_to_string(dir.join(DRAFT_RULES)).unwrap(),
        draft
    );
}

#[test]
fn init_from_ci_understands_node_tool_wrappers_and_working_directory() {
    let repo = repo();
    let dir = &repo.0;
    workflow(
        dir,
        "node.yaml",
        include_str!("fixtures/check-init/node.yaml"),
    );
    std::fs::create_dir(dir.join("site")).unwrap();
    let out = import_ci(dir, &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let draft = std::fs::read_to_string(dir.join(DRAFT_RULES)).unwrap();
    let parsed = axle::check::parse(&draft).unwrap();
    assert_eq!(parsed.len(), 4, "{draft}");
    for rule in &parsed {
        let axle::check::Action::Run(command) = &rule.action else {
            panic!("expected a run rule");
        };
        assert!(command.starts_with("cd ./site && "), "{command}");
        assert!(rule.paths.is_none());
    }
    assert!(draft.contains("test suite"), "{draft}");
}

#[test]
fn init_from_ci_comments_exclusions_without_exposing_workflow_commands() {
    let repo = repo();
    let dir = &repo.0;
    workflow(
        dir,
        "ci.yml",
        include_str!("fixtures/check-init/services.yml"),
    );
    let out = import_ci(dir, &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let draft = std::fs::read_to_string(dir.join(DRAFT_RULES)).unwrap();
    assert_eq!(axle::check::parse(&draft).unwrap().len(), 3, "{draft}");
    for reason in [
        "services",
        "matrix",
        "credentials",
        "deployment",
        "expression",
    ] {
        assert!(draft.contains(reason), "missing {reason} in {draft}");
    }
    assert!(!draft.contains("\nrun = \"touch sentinel\""));
    assert!(!draft.contains("secrets.READ_ONLY"));
    assert!(!dir.join("sentinel").exists());
}

#[test]
fn init_from_ci_preserves_existing_files_and_requires_an_explicit_write() {
    let repo = repo();
    let dir = &repo.0;
    workflow(
        dir,
        "ci.yml",
        "on: push\njobs: { lint: { steps: [{run: cargo fmt --check}] } }\n",
    );
    rules(dir, "# existing rules\n");
    let out = import_ci(dir, &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let draft = std::fs::read(dir.join(DRAFT_RULES)).unwrap();
    assert!(!import_ci(dir, &[]).status.success());
    assert!(!import_ci(dir, &["--write"]).status.success());
    assert_eq!(std::fs::read(dir.join(DRAFT_RULES)).unwrap(), draft);
    assert_eq!(
        std::fs::read(dir.join(".axle/rules.toml")).unwrap(),
        b"# existing rules\n"
    );

    std::fs::remove_file(dir.join(".axle/rules.toml")).unwrap();
    let out = import_ci(dir, &["--write"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join(".axle/rules.toml")).unwrap(), draft);
    assert_eq!(std::fs::read(dir.join(DRAFT_RULES)).unwrap(), draft);
}

#[test]
fn init_from_ci_rejects_conflicting_invocations() {
    let repo = repo();
    workflow(&repo.0, "ci.yml", "on: push\njobs: {}\n");
    for args in [
        &["init", "--write"][..],
        &["init", "--from-ci", "--all"][..],
        &["--json", "init", "--from-ci"][..],
        &["--no-report", "init", "--from-ci"][..],
        &["--review", "codex:clean", "init", "--from-ci"][..],
        &["--reason", "a=b", "init", "--from-ci"][..],
    ] {
        let out = axl(&repo.0, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
    }
    assert!(!repo.0.join(DRAFT_RULES).exists());
}

#[test]
fn init_from_ci_rejects_malformed_unbounded_or_ambiguous_yaml() {
    let repo = repo();
    let dir = &repo.0;
    let deep = format!("jobs: {}x{}\n", "[".repeat(128), "]".repeat(128));
    let big = "#".repeat(2 * 1024 * 1024);
    for (yaml, reason) in [
        ("jobs: [\n", "YAML"),
        ("jobs: &jobs {}\nother: *jobs\n", "anchor"),
        ("jobs: !custom {}\n", "tag"),
        ("jobs: {}\njobs: {}\n", "duplicate"),
        ("jobs: {}\n---\njobs: {}", "document"),
        (&deep, "nesting"),
        (&big, "size"),
    ] {
        workflow(dir, "ci.yml", yaml);
        let out = import_ci(dir, &[]);
        assert!(!out.status.success(), "{yaml:.100}");
        assert!(stderr(&out).contains(reason), "{}", stderr(&out));
        assert!(!dir.join(DRAFT_RULES).exists());
    }
}

#[test]
fn init_from_ci_handles_unrestricted_events_and_unsupported_filters() {
    let repo = repo();
    let dir = &repo.0;
    let job = "jobs: { lint: { steps: [{run: cargo fmt --check}] } }\n";
    let check = |triggers: &str, count| {
        workflow(dir, "ci.yml", &format!("{triggers}\n{job}"));
        let out = import_ci(dir, &[]);
        assert!(out.status.success(), "{}", stderr(&out));
        let draft = std::fs::read_to_string(dir.join(DRAFT_RULES)).unwrap();
        assert_eq!(axle::check::parse(&draft).unwrap().len(), count);
        std::fs::remove_file(dir.join(DRAFT_RULES)).unwrap();
        draft
    };
    let draft = check("on: {push: {paths: ['src/**']}, pull_request: null}", 1);
    assert!(!draft.contains("paths = "), "{draft}");
    let draft = check("on: {push: {paths: ['src/**', '!src/generated/**']}}", 0);
    assert!(draft.contains("negated path"), "{draft}");
    let draft = check("on: {pull_request: {paths-ignore: ['docs/**']}}", 0);
    assert!(draft.contains("paths-ignore"), "{draft}");
}

#[cfg(unix)]
#[test]
fn init_from_ci_rejects_symlinked_inputs_and_output_directory() {
    use std::os::unix::fs::symlink;

    let repo = repo();
    let dir = &repo.0;
    let outside = temp_dir();
    let yaml = "on: push\njobs: { lint: { steps: [{run: cargo fmt --check}] } }\n";
    workflow(dir, "ci.yml", yaml);
    std::fs::write(outside.0.join("other.yml"), yaml).unwrap();
    let link = dir.join(".github/workflows/other.yml");
    symlink(outside.0.join("other.yml"), &link).unwrap();
    assert!(stderr(&import_ci(dir, &[])).contains("symlink"));
    std::fs::remove_file(link).unwrap();

    symlink(&outside.0, dir.join(".axle")).unwrap();
    for args in [&[][..], &["--write"][..]] {
        let out = import_ci(dir, args);
        assert!(!out.status.success());
        assert!(stderr(&out).contains("symlink"), "{}", stderr(&out));
    }
    assert!(!outside.0.join("rules.toml").exists());
    assert!(!outside.0.join("rules.toml.draft").exists());
}

#[test]
fn init_from_ci_keeps_a_cargo_lock_flag_used_by_local_rules() {
    let repo = repo();
    workflow(
        &repo.0,
        "ci.yml",
        "on: push\njobs: { lint: { steps: [{run: cargo clippy --locked}] } }\n",
    );
    rules(
        &repo.0,
        "[[rule]]\nid = 'lint'\nrun = 'cargo clippy --locked'\n",
    );
    let out = import_ci(&repo.0, &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let draft = std::fs::read_to_string(repo.0.join(DRAFT_RULES)).unwrap();
    let parsed = axle::check::parse(&draft).unwrap();
    assert_eq!(
        parsed[0].action,
        axle::check::Action::Run("cargo clippy --locked".into())
    );
}

#[test]
fn init_from_ci_escapes_source_labels_in_comments() {
    let repo = repo();
    workflow(
        &repo.0,
        "file\n[[rule]].yml",
        "on: push\njobs: {\"bad\\nid = 'injected'\": {steps: [{run: cargo fmt --check}]} }\n",
    );
    let out = import_ci(&repo.0, &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let draft = std::fs::read_to_string(repo.0.join(DRAFT_RULES)).unwrap();
    assert_eq!(axle::check::parse(&draft).unwrap().len(), 1, "{draft}");
    assert!(
        draft.contains("file\\n[[rule]].yml / bad\\nid = "),
        "{draft}"
    );
}

#[test]
fn init_from_ci_gofmt_rules_block_formatting_differences() {
    let repo = repo();
    let dir = &repo.0;
    workflow(
        dir,
        "go.yml",
        r#"on: push
jobs:
  format:
    steps:
      - run: gofmt -l 'to format.go'
      - run: gofmt -d 'to format.go'
"#,
    );
    let out = import_ci(dir, &["--write"]);
    assert!(out.status.success(), "{}", stderr(&out));
    fake_bin(
        &dir.join("bin"),
        "gofmt",
        r#"#!/bin/sh
case "$1" in -l|-d) ;; *) exit 2 ;; esac
[ "$#" = 2 ] && [ "$2" = "to format.go" ] || exit 2
case "$(cat "$2")" in
    unformatted) printf 'needs formatting: %s\n' "$2" ;;
    diff_error) printf 'needs formatting: %s\n' "$2"; exit 1 ;;
    formatted) exit 0 ;;
    *) exit 2 ;;
esac
"#,
    );
    let source = dir.join("to format.go");

    // Older gofmt exits successfully while printing differences. Newer -d may fail.
    for contents in ["unformatted", "diff_error"] {
        std::fs::write(&source, contents).unwrap();
        let out = axl_with_path(dir, &["--no-report", "--json"], &dir.join("bin"));
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let rules = json["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 2, "{json}");
        for rule in rules {
            assert_eq!(rule["status"], "block");
            assert_eq!(rule["output"], "needs formatting: to format.go");
        }
        assert_eq!(std::fs::read_to_string(&source).unwrap(), contents);
    }

    std::fs::write(&source, "formatted").unwrap();
    let out = axl_with_path(dir, &["--no-report"], &dir.join("bin"));
    assert!(out.status.success(), "{out:?}");

    std::fs::write(&source, "invalid").unwrap();
    let out = axl_with_path(dir, &["--no-report", "--json"], &dir.join("bin"));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for rule in json["rules"].as_array().unwrap() {
        assert_eq!(rule["exit_code"], 2, "{rule}");
    }
}

#[test]
fn init_from_ci_skips_checks_that_can_continue_on_error() {
    let repo = repo();
    workflow(
        &repo.0,
        "ci.yml",
        r#"on: push
jobs:
  experimental:
    continue-on-error: ${{ inputs.experimental }}
    steps:
      - run: cargo clippy
  optional:
    continue-on-error: true
    steps:
      - run: cargo fmt --check
  required:
    continue-on-error: false
    steps:
      - run: eslint .
        continue-on-error: true
      - run: cargo fmt --check
        continue-on-error: false
"#,
    );
    let out = import_ci(&repo.0, &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    let draft = std::fs::read_to_string(repo.0.join(DRAFT_RULES)).unwrap();
    let rules = axle::check::parse(&draft).unwrap();
    assert_eq!(rules.len(), 1, "{draft}");
    assert_eq!(
        rules[0].action,
        axle::check::Action::Run("cargo fmt --check".into())
    );
    assert_eq!(draft.matches("continue-on-error").count(), 3, "{draft}");
}
