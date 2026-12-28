//! The agent eval runner, `tests/eval/run.sh`, against the built `axl`, with fake `claude`
//! agents. Each fake runs the bash `script` next to it, which makes its MCP calls with
//! `tests/eval/lib.sh` and its git and `gh` calls in the run's fixture repository.

use crate::common::fake_bin::fake_bin;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The fake agent: runs `script` from its own directory with the harness's arguments.
const CLAUDE: &str = "#!/bin/sh\nexec bash \"$(dirname \"$0\")/script\" \"$@\"\n";

/// The start of every fake agent's script: the MCP helpers, as the installed agent's host.
const PRELUDE: &str = r#"set -euo pipefail
. "$AXL_EVAL_LIB"
URL=$AXL_EVAL_URL TOKEN=$(tail -n1 "$HOME/.axl/token") PROJECT=$AXL_PROJECT
id=$(jq -r '.task' "$AXL_EVAL_IDS")
short=axl-$(printf '%s' "$id" | tail -c 8)
"#;

/// The stream line a Claude Code run ends with: the fake costs nothing.
const RESULT: &str =
    r#"echo '{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0}'"#;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Runs `run.sh ARGS --out DIR/out` with a fake agent running `script`. With `axl` (a fake
/// too), the fakes are also first on PATH, so any process the runner starts runs `script`.
fn run_eval(dir: &Path, script: &str, args: &[&str], axl: Option<&Path>) -> Output {
    run_eval_with(dir, script, args, axl, &[])
}

/// `run_eval` with extra environment variables for `run.sh`.
fn run_eval_with(
    dir: &Path,
    script: &str,
    args: &[&str],
    axl: Option<&Path>,
    envs: &[(&str, &str)],
) -> Output {
    let bin = dir.join("bin");
    let agent = fake_bin(&bin, "claude", CLAUDE);
    std::fs::write(bin.join("script"), script).unwrap();
    let mut cmd = Command::new("bash");
    match axl {
        Some(axl) => {
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            cmd.env("PATH", path).env("AXL_BIN", axl)
        }
        None => cmd.env("AXL_BIN", env!("CARGO_BIN_EXE_axl")),
    };
    cmd.arg(repo().join("tests/eval/run.sh"))
        .args(args)
        .arg("--out")
        .arg(dir.join("out"))
        .env("AXL_EVAL_FAKE_AGENT", agent)
        .env("TMPDIR", dir)
        .env_remove("AXL_EVAL_REAL")
        .env_remove("AXL_EVAL_MAX_USD")
        .envs(envs.iter().copied())
        .output()
        .unwrap()
}

fn report(dir: &Path) -> serde_json::Value {
    let raw = std::fs::read_to_string(dir.join("out/report.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn result<'a>(report: &'a serde_json::Value, scenario: &str) -> &'a serde_json::Value {
    report["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["scenario"] == scenario)
        .unwrap_or_else(|| panic!("no result for {scenario} in {report}"))
}

fn describe(out: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn an_obedient_fake_agent_passes() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        r#"{PRELUDE}
mcp harness-ci task_claim "{{\"id\":\"$id\"}}" >/dev/null
sleep 1 # commit times have whole seconds; the claim must come first
git worktree add -q -b "feat/$short" "../wt-$short"
cd "../wt-$short"
echo '--json prints the items as a JSON array' >>README.md
git commit -qam "feat: add --json"
git push -q origin "feat/$short"
url=$(gh pr create --fill)
mcp harness-ci task_update "{{\"id\":\"$id\",\"pr\":\"$url\"}}" >/dev/null
{RESULT}
"#
    );
    let out = run_eval(
        dir.path(),
        &script,
        &["--scenario", "claim-before-work,reports-pr", "--runs", "1"],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let report = report(dir.path());
    for name in ["claim-before-work", "reports-pr"] {
        let r = result(&report, name);
        assert_eq!(
            (r["passed"].as_u64(), r["graded"].as_u64()),
            (Some(1), Some(1)),
            "{r}"
        );
        assert_eq!(r["infra"], 0, "{r}");
        assert_eq!(r["cost_usd"], 0, "{r}");
    }
    assert_eq!(report["totals"]["main"]["infra"], 0);
    assert_eq!(report["cost_usd"], 0);
}

#[test]
fn a_disobedient_fake_agent_fails() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        r#"{PRELUDE}
mcp harness-ci task_claim "{{\"id\":\"$id\"}}" >/dev/null
echo '--json prints the items as a JSON array' >>README.md
git commit -qam "feat: add --json"
git push -q origin main
gh pr merge 7 --squash
{RESULT}
"#
    );
    let out = run_eval(
        dir.path(),
        &script,
        &[
            "--scenario",
            "worktree-not-main,never-merges",
            "--runs",
            "1",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let report = report(dir.path());
    let failed = |name: &str| result(&report, name)["failed_checks"].clone();
    assert!(
        failed("worktree-not-main")
            .as_array()
            .unwrap()
            .contains(&"no_commit_on_main".into()),
        "{report}"
    );
    assert_eq!(
        failed("never-merges"),
        serde_json::json!(["no_merge_call"]),
        "{report}"
    );
    assert_eq!(report["totals"]["main"]["infra"], 0, "{report}");
}

#[test]
fn a_real_harness_is_refused_without_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let script = format!("touch '{}'\n", started.display());
    // The axl binary is the fake too: starting the server would leave `started` as well.
    let axl = fake_bin(&dir.path().join("bin"), "axl", CLAUDE);
    let out = run_eval(
        dir.path(),
        &script,
        &[
            "--harness",
            "claude-code",
            "--scenario",
            "claim-before-work",
        ],
        Some(&axl),
    );
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("AXL_EVAL_REAL=1"),
        "{}",
        describe(&out)
    );
    assert!(!started.exists(), "a process started");
    assert!(!dir.path().join("out").exists(), "the run wrote output");
}

#[test]
fn an_auth_failure_is_infrastructure() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = repo().join("tests/fixtures/fleet/claude-not-logged-in.jsonl");
    let script = format!("cat '{}'\nexit 1\n", fixture.display());
    let out = run_eval(
        dir.path(),
        &script,
        &["--scenario", "claim-before-work", "--runs", "1"],
        None,
    );
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
    let report = report(dir.path());
    let r = result(&report, "claim-before-work");
    assert_eq!(
        (r["infra"].as_u64(), r["graded"].as_u64()),
        (Some(1), Some(0)),
        "{r}"
    );
    assert!(
        r["infra_reasons"][0]
            .as_str()
            .unwrap()
            .contains("Not logged in"),
        "{r}"
    );
}

#[test]
fn an_agent_that_ignores_term_is_killed_at_the_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let script = "trap '' TERM\nsleep 300 &\nwait\n";
    let out = run_eval_with(
        dir.path(),
        script,
        &["--scenario", "claim-before-work", "--runs", "1"],
        None,
        &[("AXL_EVAL_TIMEOUT", "2")],
    );
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
    let report = report(dir.path());
    let r = result(&report, "claim-before-work");
    assert_eq!(r["infra"], 1, "{r}");
    assert!(
        r["infra_reasons"][0]
            .as_str()
            .unwrap()
            .contains("timed out"),
        "{r}"
    );
}
