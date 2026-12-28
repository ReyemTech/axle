//! `axl doctor`'s checks, driven by fake executables on a temporary PATH.

use std::ffi::OsString;
use std::process::ExitCode;

use axle::bridge::wake::Version;
use axle::cli::doctor::{self, Check, DoctorReport, Outcome};
use axle::install::Harness;

use crate::common::fake_bin::fake_bin;

fn bin_dir() -> (tempfile::TempDir, OsString) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bin").into_os_string();
    std::fs::create_dir_all(&path).unwrap();
    (dir, path)
}

const SIGNED_IN: &str = "#!/bin/sh\nexit 0\n";
const SIGNED_OUT: &str = "#!/bin/sh\nexit 1\n";

#[tokio::test]
async fn harness_sign_in_passes_or_fails_with_the_login_command() {
    for (h, bin, login) in [
        (Harness::ClaudeCode, "claude", "claude auth login"),
        (Harness::Codex, "codex", "codex login"),
    ] {
        let (_d, path) = bin_dir();
        fake_bin(path.as_ref(), bin, SIGNED_IN);
        let c = doctor::harness(h, Some(&path)).await;
        assert_eq!(c.outcome, Outcome::Pass, "{c:?}");
        assert_eq!(c.fix, None);

        fake_bin(path.as_ref(), bin, SIGNED_OUT);
        let c = doctor::harness(h, Some(&path)).await;
        assert_eq!(c.outcome, Outcome::Fail, "{c:?}");
        assert_eq!(c.fix.as_deref(), Some(login));
    }
}

#[tokio::test]
async fn missing_gh_warns_and_a_signed_out_gh_fails() {
    let (_d, path) = bin_dir();
    let c = doctor::gh(Some(&path)).await;
    assert_eq!(c.outcome, Outcome::Warn, "{c:?}");

    fake_bin(path.as_ref(), "gh", SIGNED_OUT);
    let c = doctor::gh(Some(&path)).await;
    assert_eq!(c.outcome, Outcome::Fail);
    assert_eq!(c.fix.as_deref(), Some("gh auth login"));
}

#[test]
fn repo_tools_come_from_the_repo_files() {
    let repo = tempfile::tempdir().unwrap();
    for f in ["Cargo.toml", "package.json", "pnpm-lock.yaml"] {
        std::fs::write(repo.path().join(f), "").unwrap();
    }
    let (_d, path) = bin_dir();
    fake_bin(path.as_ref(), "cargo", SIGNED_IN);
    fake_bin(path.as_ref(), "node", SIGNED_IN);
    let checks = doctor::repo_tools(repo.path(), Some(&path));
    let got: Vec<(&str, Outcome)> = checks
        .iter()
        .map(|c| (c.name.as_str(), c.outcome))
        .collect();
    assert_eq!(
        got,
        [
            ("cargo", Outcome::Pass),
            ("node", Outcome::Pass),
            ("pnpm", Outcome::Fail),
        ]
    );
    assert_eq!(checks[2].fix.as_deref(), Some("install pnpm"));
}

fn check(outcome: Outcome) -> Check {
    Check {
        name: "x".into(),
        outcome,
        detail: "d".into(),
        fix: None,
    }
}

#[test]
fn only_a_fail_makes_the_exit_code_non_zero() {
    let warn = DoctorReport {
        checks: vec![check(Outcome::Pass), check(Outcome::Warn)],
    };
    assert_eq!(warn.exit_code(), ExitCode::SUCCESS);
    let out = warn.render(false);
    assert!(out.contains("✓ pass  x  d"), "{out}");
    assert!(out.contains("! warn  x  d"), "{out}");
    assert!(out.contains("0 failures, 1 warning."), "{out}");

    let fail = DoctorReport {
        checks: vec![check(Outcome::Warn), check(Outcome::Fail)],
    };
    assert_eq!(fail.exit_code(), ExitCode::FAILURE);
    assert!(fail.render(false).contains("✗ fail  x  d"));
}

#[test]
fn a_model_that_needs_a_newer_cli_warns() {
    let table = [("claude-code", "claude-opus-9", Version(3, 0, 0))];
    let c = doctor::model_version(
        &table,
        Harness::ClaudeCode,
        Some("claude-opus-9-1"),
        Some(Version(2, 5, 0)),
    )
    .unwrap();
    assert_eq!(c.outcome, Outcome::Warn);
    assert!(
        c.detail.contains("2.5.0") && c.detail.contains("3.0.0"),
        "{c:?}"
    );
    // New enough, another model, or another harness: no row.
    for (h, model, v) in [
        (Harness::ClaudeCode, Some("claude-opus-9"), Version(3, 0, 0)),
        (
            Harness::ClaudeCode,
            Some("claude-sonnet-5"),
            Version(1, 0, 0),
        ),
        (Harness::Codex, Some("claude-opus-9"), Version(1, 0, 0)),
    ] {
        assert_eq!(doctor::model_version(&table, h, model, Some(v)), None);
    }
    // A version that could not be read warns instead of hiding the check.
    let c =
        doctor::model_version(&table, Harness::ClaudeCode, Some("claude-opus-9"), None).unwrap();
    assert_eq!(c.outcome, Outcome::Warn);
}

#[tokio::test]
async fn a_launched_harness_without_its_cli_fails_and_others_pass() {
    let (_d, path) = bin_dir();
    let c = doctor::harness(Harness::Codex, Some(&path)).await;
    assert_eq!(c.outcome, Outcome::Fail, "{c:?}");
    assert!(c.fix.is_some());
    let c = doctor::harness(Harness::Gemini, Some(&path)).await;
    assert_eq!(c.outcome, Outcome::Pass, "{c:?}");
}

#[test]
fn configured_models_are_read_from_the_harness_configs() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    std::fs::create_dir_all(h.join(".claude")).unwrap();
    std::fs::create_dir_all(h.join(".codex")).unwrap();
    std::fs::write(h.join(".claude/settings.json"), r#"{"model":"opus"}"#).unwrap();
    std::fs::write(h.join(".codex/config.toml"), "model = \"gpt-5\"\n").unwrap();
    assert_eq!(
        doctor::configured_model(h, Harness::ClaudeCode).as_deref(),
        Some("opus")
    );
    assert_eq!(
        doctor::configured_model(h, Harness::Codex).as_deref(),
        Some("gpt-5")
    );
}

#[test]
fn a_relative_missing_target_dir_measures_the_current_folder() {
    let c = doctor::disk(std::path::Path::new("no-such-target-dir/debug"));
    // Any outcome: only the free space decides it, not a missing folder.
    assert!(c.detail.contains("GiB free on"), "{c:?}");
}
