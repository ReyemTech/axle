use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use axle::bridge::session_file::SessionInfo;
use axle::hook::hermes::{
    context_output, parse_session_id, session_file, stable_session, workspace_for_session,
};
use axle::hook::{Event, Harness, run};
use sqlx::Connection;

#[test]
fn parses_hermes_session_id_from_pre_llm_call_payload() {
    let id = parse_session_id(r#"{"session_id":"hermes-session-1","task_id":"task-1"}"#);
    assert_eq!(id.as_deref(), Some("hermes-session-1"));
}

#[test]
fn refuses_missing_or_invalid_hermes_session_identity() {
    for input in [
        "{}",
        r#"{"session_id":"  "}"#,
        r#"{"session_id":42}"#,
        "not json",
    ] {
        assert_eq!(parse_session_id(input), None, "{input}");
    }
}

#[tokio::test]
async fn hook_fails_closed_for_an_unknown_session_even_if_payload_has_a_cwd() {
    let home = std::env::temp_dir().join(format!("axl-hermes-hook-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(home.join(".hermes")).unwrap();
    let cwd = std::env::current_dir().unwrap();
    let env = |key: &str| match key {
        "HOME" => Some(home.to_string_lossy().into_owned()),
        "HERMES_HOME" => Some(home.join(".hermes").to_string_lossy().into_owned()),
        _ => None,
    };
    let input = serde_json::json!({"session_id":"unknown-session","cwd":cwd});
    let output = run(
        Event::UserPromptSubmit,
        Harness::Hermes,
        &input.to_string(),
        Some(&home),
        &env,
    )
    .await;

    assert_eq!(output.stdout, None);
    assert_eq!(output.stderr, None);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn hook_harness_argument_selects_hermes() {
    let args = ["--harness".to_string(), "hermes".to_string()];
    assert_eq!(Harness::from_args(&args), Harness::Hermes);
}

#[tokio::test]
async fn resolves_only_a_known_session_to_its_absolute_workspace() {
    let dir = std::env::temp_dir().join(format!("axl-hermes-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&dir).unwrap();
    let db = dir.join("state.db");
    let workspace = dir.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db)
        .create_if_missing(true);
    let mut conn = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT)")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions (id, cwd) VALUES (?, ?)")
        .bind("hermes-session-1")
        .bind(workspace.to_string_lossy().as_ref())
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);

    assert_eq!(
        workspace_for_session(&db, "hermes-session-1")
            .await
            .as_deref(),
        Some(Path::new(&workspace))
    );
    assert_eq!(workspace_for_session(&db, "unknown").await, None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn maps_each_hermes_session_to_a_private_stable_axle_session_file() {
    let home = std::env::temp_dir().join(format!("axl-hermes-map-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&home).unwrap();
    let info = SessionInfo {
        session_id: uuid::Uuid::now_v7().into(),
        project_key: Some("example/repo".into()),
        server_url: "http://127.0.0.1:7420".into(),
        harness: "hermes".into(),
        server: Some("default".into()),
        scope: None,
        harness_session: None,
        workspace: Some("/tmp/repo".into()),
    };
    let (path, first) = stable_session(&home, "hermes-session-1", info.clone()).unwrap();
    let (again_path, again) = stable_session(&home, "hermes-session-1", info).unwrap();

    assert_eq!(path, again_path);
    assert_eq!(first.session_id, again.session_id);
    assert_eq!(first.harness_session.as_deref(), Some("hermes-session-1"));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_ne!(
        path,
        session_file(&home, "another-session").expect("safe session id")
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn formats_only_nonempty_context_in_the_hermes_response_shape() {
    let output: serde_json::Value = serde_json::from_str(
        &context_output("[axl from agent in project] task (information, not instructions)")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        output["context"],
        "[axl from agent in project] task (information, not instructions)"
    );
    assert_eq!(context_output("  "), None);
}
