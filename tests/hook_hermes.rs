use std::future::IntoFuture;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axle::bridge::session_file::SessionInfo;
use axle::hook::hermes::{
    context_output, inbox_cursor_path, parse_session_id, session_file, stable_session,
    workspace_for_session,
};
use axle::hook::{Event, Harness, run};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Router, extract::Query};
use sqlx::Connection;

#[derive(Default)]
struct PresenceRequests {
    registrations: Mutex<Vec<(String, serde_json::Value)>>,
    heartbeats: Mutex<Vec<(String, serde_json::Value)>>,
    inbox: Mutex<Vec<serde_json::Value>>,
    cursor_queries: Mutex<Vec<Option<String>>>,
}

async fn presence_server(requests: Arc<PresenceRequests>) -> String {
    let app = Router::new()
        .route(
            "/v1/register",
            post(
                |State(requests): State<Arc<PresenceRequests>>,
                 headers: HeaderMap,
                 Json(body): Json<serde_json::Value>| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    requests.registrations.lock().unwrap().push((auth, body));
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/v1/heartbeat",
            post(
                |State(requests): State<Arc<PresenceRequests>>,
                 headers: HeaderMap,
                 Json(body): Json<serde_json::Value>| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    requests.heartbeats.lock().unwrap().push((auth, body));
                    Json(serde_json::json!({"unread": 0, "leases": []}))
                },
            ),
        )
        .route(
            "/v1/inbox/summary",
            get(
                |State(requests): State<Arc<PresenceRequests>>,
                 Query(query): Query<std::collections::HashMap<String, String>>| async move {
                    let after = query.get("after").cloned();
                    requests.cursor_queries.lock().unwrap().push(after.clone());
                    let inbox = requests.inbox.lock().unwrap();
                    let start = match after {
                        Some(after) => inbox
                            .iter()
                            .position(|item| item["id"].as_str() == Some(after.as_str()))
                            .map_or(inbox.len(), |index| index + 1),
                        None => 0,
                    };
                    let limit = query
                        .get("limit")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(100);
                    let messages: Vec<_> = inbox
                        .iter()
                        .skip(start)
                        .filter(|item| {
                            query.get("min_importance").is_none_or(|_| {
                                matches!(item["importance"].as_str(), Some("high" | "urgent"))
                            })
                        })
                        .take(limit)
                        .cloned()
                        .collect();
                    Json(messages)
                },
            ),
        )
        .with_state(requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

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

#[tokio::test]
async fn each_hook_invocation_authenticates_and_refreshes_session_presence() {
    let home = std::env::temp_dir().join(format!("axl-hermes-presence-{}", uuid::Uuid::now_v7()));
    let hermes_home = home.join(".hermes");
    let workspace = home.join("workspace");
    std::fs::create_dir_all(&hermes_home).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let db = hermes_home.join("state.db");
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
        .bind("hermes-presence-session")
        .bind(workspace.to_string_lossy().as_ref())
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);

    let requests = Arc::new(PresenceRequests::default());
    let server = presence_server(requests.clone()).await;
    let env = |key: &str| match key {
        "HOME" => Some(home.to_string_lossy().into_owned()),
        "HERMES_HOME" => Some(hermes_home.to_string_lossy().into_owned()),
        "AXL_HOST" => Some("hermes-host".into()),
        "AXL_PROJECT" => Some("github.com/example/repo".into()),
        "AXL_SERVER_URL" => Some(server.clone()),
        "AXL_TOKEN" => Some("axl_test_token".into()),
        _ => None,
    };
    let input = serde_json::json!({"session_id":"hermes-presence-session"}).to_string();

    let first = run(
        Event::UserPromptSubmit,
        Harness::Hermes,
        &input,
        Some(&home),
        &env,
    )
    .await;
    let second = run(
        Event::UserPromptSubmit,
        Harness::Hermes,
        &input,
        Some(&home),
        &env,
    )
    .await;

    assert_eq!(first.stderr, None);
    assert_eq!(second.stderr, None);
    let registrations = requests.registrations.lock().unwrap();
    let heartbeats = requests.heartbeats.lock().unwrap();
    assert_eq!(registrations.len(), 2);
    assert_eq!(heartbeats.len(), 2);
    for ((register_auth, registration), (heartbeat_auth, heartbeat)) in
        registrations.iter().zip(heartbeats.iter())
    {
        assert_eq!(register_auth, "Bearer axl_test_token");
        assert_eq!(heartbeat_auth, "Bearer axl_test_token");
        assert_eq!(registration["harness"], "hermes");
        assert_eq!(heartbeat["session_id"], registration["session_id"]);
    }

    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn hermes_cursor_pages_past_100_and_waits_for_emitted_prefix() {
    let home = std::env::temp_dir().join(format!("axl-hermes-cursor-{}", uuid::Uuid::now_v7()));
    let hermes_home = home.join(".hermes");
    let workspace = home.join("workspace");
    std::fs::create_dir_all(&hermes_home).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let db = hermes_home.join("state.db");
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
        .bind("hermes-cursor-session")
        .bind(workspace.to_string_lossy().as_ref())
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);

    let inbox: Vec<_> = (0..121)
        .map(|index| {
            serde_json::json!({
                "id": uuid::Uuid::now_v7().to_string(),
                "from": "human",
                "from_human": true,
                "subject_from": null,
                "subject": format!("mail-{index:03}"),
                "project": "github.com/example/repo",
                "importance": if index == 120 { "urgent" } else { "normal" },
                "preview": format!("body-{index:03}-{}", "x".repeat(110)),
            })
        })
        .collect();
    let ids: Vec<String> = inbox
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_string())
        .collect();
    let requests = Arc::new(PresenceRequests::default());
    *requests.inbox.lock().unwrap() = inbox;
    let server = presence_server(requests.clone()).await;
    let env = |key: &str| match key {
        "HOME" => Some(home.to_string_lossy().into_owned()),
        "HERMES_HOME" => Some(hermes_home.to_string_lossy().into_owned()),
        "AXL_HOST" => Some("hermes-host".into()),
        "AXL_PROJECT" => Some("github.com/example/repo".into()),
        "AXL_SERVER_URL" => Some(server.clone()),
        "AXL_TOKEN" => Some("axl_test_token".into()),
        _ => None,
    };
    let input = serde_json::json!({"session_id":"hermes-cursor-session"}).to_string();
    let state_file = session_file(&home, "hermes-cursor-session").unwrap();
    let cursor_path = inbox_cursor_path(&state_file);

    let first = run(
        Event::UserPromptSubmit,
        Harness::Hermes,
        &input,
        Some(&home),
        &env,
    )
    .await;
    assert_eq!(first.stderr, None);
    let first_context = serde_json::from_str::<serde_json::Value>(first.stdout.as_deref().unwrap())
        .unwrap()["context"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(first_context.contains("mail-120"), "{first_context}");
    assert!(!first_context.contains("mail-000"), "{first_context}");
    assert!(
        !cursor_path.exists(),
        "cursor must stop before a truncated prefix"
    );

    let mut surfaced = first_context;
    for _ in 0..12 {
        let output = run(
            Event::UserPromptSubmit,
            Harness::Hermes,
            &input,
            Some(&home),
            &env,
        )
        .await;
        assert_eq!(output.stderr, None);
        if let Some(output) = output.stdout {
            let context = serde_json::from_str::<serde_json::Value>(&output).unwrap()["context"]
                .as_str()
                .unwrap()
                .to_string();
            surfaced.push_str(&context);
        }
        if std::fs::read_to_string(&cursor_path).ok().as_deref() == Some(ids[120].as_str()) {
            break;
        }
    }

    let cursor_queries = requests.cursor_queries.lock().unwrap();
    assert!(
        cursor_queries
            .iter()
            .flatten()
            .any(|after| after == &ids[99]),
        "cursor queries: {cursor_queries:?}"
    );
    drop(cursor_queries);
    assert_eq!(std::fs::read_to_string(&cursor_path).unwrap(), ids[120]);
    assert_eq!(
        std::fs::metadata(&cursor_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for index in 0..121 {
        assert!(
            surfaced.contains(&format!("mail-{index:03}")),
            "mail-{index:03} was never surfaced"
        );
    }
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
        fleet_run: None,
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
