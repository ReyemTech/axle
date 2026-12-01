use std::path::Path;
use std::sync::{Arc, Mutex};

use axle::bridge::opencode_api::{ApiError, OpencodeRequest};
use axle::cli::opencode::{new_session_id, prepare_session, refusal, tui_args};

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
            &["--model".into(), "openai/gpt".into(), "--".into(), "hello".into()]
        ),
        ["--session", "ses_axl1234", "--model", "openai/gpt", "--", "hello"]
    );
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
    assert!(stderr.contains("--session is managed by axl opencode"), "{stderr}");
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

    prepare_session(&request, "ses_axl1234", Path::new("/work/tree"), "Axle identity")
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
    assert!(prepare_session(&request, "ses_axl1234", Path::new("/work"), "Axle identity")
        .await
        .is_err());
    assert_eq!(*calls.lock().unwrap(), ["/api/session"]);
}
