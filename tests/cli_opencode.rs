use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axle::bridge::opencode_api::{ApiError, OpencodeRequest};
use axle::cli::opencode::{
    new_session_id, prepare_session, refusal, resolve_directory, resolve_server, tui_args,
};

use crate::common;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-cli-opencode-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn fake_opencode(&self, script: &str) -> PathBuf {
        common::fake_bin::fake_bin(&self.0, "opencode", &format!("#!/bin/sh\n{script}\n"))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn session_id_uses_axl_namespace_and_refuses_overrides() {
    let first = new_session_id().unwrap();
    let second = new_session_id().unwrap();
    assert!(first.starts_with("ses_axl"));
    assert_ne!(first, second);
    for args in [
        vec!["--session".into(), "ses_user".into()],
        vec!["--session=ses_user".into()],
        vec!["--continue".into()],
        vec!["--continue=true".into()],
        vec!["-c".into()],
    ] {
        assert!(refusal(&args).is_some());
    }
    assert_eq!(refusal(&["--model".into(), "openai/gpt".into()]), None);
    assert_eq!(refusal(&["--".into(), "--session".into()]), None);
    assert_eq!(
        tui_args(
            "ses_axl1234",
            None,
            false,
            &[
                "--model".into(),
                "openai/gpt".into(),
                "--".into(),
                "hello".into()
            ]
        ),
        [
            "--session",
            "ses_axl1234",
            "--model",
            "openai/gpt",
            "--",
            "hello"
        ]
    );
}

#[test]
fn selected_server_is_shared_with_the_tui_and_api() {
    let configured = Some("http://127.0.0.1:4096".to_string());
    let (server, user_selected) = resolve_server(&[], configured.clone()).unwrap();
    assert_eq!(server.as_deref(), Some("http://127.0.0.1:4096"));
    assert!(!user_selected);
    assert_eq!(
        tui_args("ses_axl1234", server.as_deref(), user_selected, &[]),
        [
            "--session",
            "ses_axl1234",
            "--server",
            "http://127.0.0.1:4096"
        ]
    );

    let args = ["--server".into(), "http://127.0.0.1:4096".into()];
    let (server, user_selected) = resolve_server(&args, configured).unwrap();
    assert_eq!(server.as_deref(), Some("http://127.0.0.1:4096"));
    assert!(user_selected);
    assert_eq!(
        tui_args("ses_axl1234", server.as_deref(), user_selected, &args),
        [
            "--session",
            "ses_axl1234",
            "--server",
            "http://127.0.0.1:4096"
        ]
    );
    assert!(resolve_server(&args, Some("http://127.0.0.1:4097".into())).is_err());
}

#[test]
fn requested_project_directory_is_used_and_removed_from_tui_args() {
    let root = TempDir::new();
    let current = root.0.join("current");
    let requested = root.0.join("requested");
    std::fs::create_dir_all(&current).unwrap();
    std::fs::create_dir_all(&requested).unwrap();

    let args = vec![
        "--prompt".into(),
        "do not interpret /tmp as a project".into(),
        "../requested".into(),
    ];
    let (directory, forwarded) = resolve_directory(&args, &current).unwrap();

    assert_eq!(directory, requested.canonicalize().unwrap());
    assert_eq!(
        forwarded,
        ["--prompt", "do not interpret /tmp as a project"]
    );
}

#[test]
fn project_directory_after_separator_is_resolved() {
    let root = TempDir::new();
    let current = root.0.join("current");
    let requested = root.0.join("requested");
    std::fs::create_dir_all(&current).unwrap();
    std::fs::create_dir_all(&requested).unwrap();

    let (directory, forwarded) = resolve_directory(
        &["--".into(), requested.to_string_lossy().into_owned()],
        &current,
    )
    .unwrap();

    assert_eq!(directory, requested.canonicalize().unwrap());
    assert!(forwarded.is_empty());
}

#[test]
fn project_directory_must_exist_and_be_unambiguous() {
    let root = TempDir::new();
    assert!(resolve_directory(&["missing".into()], &root.0).is_err());
    assert!(resolve_directory(&["one".into(), "two".into()], &root.0).is_err());
}

#[test]
fn clap_routes_session_override_to_axle_refusal() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_axl"))
        .args(["opencode", "--session", "ses_user"])
        .env_clear()
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--session is managed by axl opencode"),
        "{stderr}"
    );
}

#[test]
fn unsupported_opencode_version_does_not_call_api_routes() {
    let root = TempDir::new();
    let bin = root.fake_opencode(
        "if [ \"$1\" = --version ]; then echo 'OpenCode 1.16.0'; else echo called >> \"$AXL_TEST_LOG\"; fi",
    );
    let log = root.0.join("api.log");
    let output = Command::new(env!("CARGO_BIN_EXE_axl"))
        .arg("opencode")
        .env_clear()
        .env("AXL_OPENCODE_BIN", bin)
        .env("AXL_TEST_LOG", &log)
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        !log.exists(),
        "unsupported OpenCode must not receive API calls"
    );
}

#[test]
fn launcher_returns_the_tui_exit_code_after_preparing_the_session() {
    let root = TempDir::new();
    let bin = root.fake_opencode(
        "case \"$1\" in --version) echo 'OpenCode 2.1.0';; api) echo \"$*\" >> \"$AXL_TEST_LOG\"; echo '{}';; --session) echo \"$*\" >> \"$AXL_TEST_LOG\"; exit 7;; esac",
    );
    let log = root.0.join("api.log");
    let output = Command::new(env!("CARGO_BIN_EXE_axl"))
        .arg("opencode")
        .env_clear()
        .env("AXL_OPENCODE_BIN", bin)
        .env("AXL_OPENCODE_SERVER", "http://127.0.0.1:4096")
        .env("AXL_TEST_LOG", &log)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(7));
    let calls = std::fs::read_to_string(log).unwrap();
    let lines = calls.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("api --server http://127.0.0.1:4096 "));
    assert!(lines[2].starts_with("--session ses_axl"));
    assert!(lines[2].contains("--server http://127.0.0.1:4096"));
}

#[tokio::test]
async fn create_is_followed_by_non_resuming_identity_seed() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    let request: OpencodeRequest = Arc::new(move |method, path, body| {
        let observed = observed.clone();
        let path = path.to_string();
        Box::pin(async move {
            observed.lock().unwrap().push((method, path, body));
            Ok("{}".to_string())
        })
    });

    prepare_session(
        &request,
        "ses_axl1234",
        Path::new("/work/tree"),
        "Axle identity",
    )
    .await
    .unwrap();

    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, reqwest::Method::POST);
    assert_eq!(calls[0].1, "/api/session");
    let create: serde_json::Value = serde_json::from_str(calls[0].2.as_deref().unwrap()).unwrap();
    assert_eq!(create["id"], "ses_axl1234");
    assert_eq!(create["location"]["directory"], "/work/tree");
    assert_eq!(calls[1].1, "/api/session/ses_axl1234/synthetic");
    let seed: serde_json::Value = serde_json::from_str(calls[1].2.as_deref().unwrap()).unwrap();
    assert_eq!(seed["text"], "Axle identity");
    assert!(!seed["resume"].as_bool().unwrap());
}

#[tokio::test]
async fn failed_session_creation_does_not_seed_identity() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    let request: OpencodeRequest = Arc::new(move |_, path, _| {
        let observed = observed.clone();
        let path = path.to_string();
        Box::pin(async move {
            observed.lock().unwrap().push(path);
            Err(ApiError::Exit {
                code: Some(1),
                stderr: "API unavailable".into(),
            })
        })
    });
    assert!(
        prepare_session(&request, "ses_axl1234", Path::new("/work"), "Axle identity")
            .await
            .is_err()
    );
    assert_eq!(*calls.lock().unwrap(), ["/api/session"]);
}
