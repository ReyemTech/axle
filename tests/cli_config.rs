//! `axl config validate` against an in-process server: a repo file is checked with its
//! project's context, and `AXL_SERVER_URL` wins over `~/.axl/config.toml`.

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axle::bridge::project::Env;
use axle::cli::config::{ConfigEnv, validate};
use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::{SessionId, StandingJobId};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::store::{StandingJobDraft, StandingJobWrite};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-21 10:00 UTC);
const KEY: &str = "gitlab.example.com/acme/web";

struct Server {
    base: String,
    token: String,
    _db: common::TempDb,
}

/// A server whose project `key` has the standing job `Standup`.
async fn server(key: &str) -> Server {
    let (store, db) = common::sqlite_store().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let clock = Arc::new(TestClock::new(T0));
    let state = AppState::new(store.clone(), clock.clone(), config);
    let (tok_id, token) = state.auth.create("ci").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some(key.into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: tok_id,
            folder: None,
        },
    )
    .await
    .unwrap();
    let saved = store
        .create_standing_job(&StandingJobDraft {
            id: StandingJobId::new(),
            project: owner.project.unwrap().id,
            name: "Standup",
            instructions: "Post the notes.",
            pin_host: None,
            pin_harness: None,
            sources: None,
            close_issue_on_cancel: false,
            now: T0,
        })
        .await
        .unwrap();
    assert!(matches!(saved, StandingJobWrite::Saved(_)));
    tokio::spawn(axle::http::serve(
        listener,
        state.clone(),
        std::future::pending(),
    ));
    Server {
        base,
        token,
        _db: db,
    }
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("axl-config-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn env(vars: &[(&str, &str)], cwd: &Path, home: &Path) -> ConfigEnv {
    ConfigEnv {
        vars: Env::from_pairs(vars.iter().map(|(k, v)| (k.to_string(), v.to_string()))),
        cwd: cwd.to_path_buf(),
        home: home.to_path_buf(),
        host: "mac".into(),
    }
}

fn schedule(job: &str) -> String {
    format!(
        "version = 1\n[settings.work.schedules.standup]\ntitle = \"Standup notes\"\n\
         when = \"daily 09:00\"\njob = \"{job}\"\n"
    )
}

#[tokio::test]
async fn a_repo_file_is_validated_with_its_project() {
    let s = server(KEY).await;
    let repo = temp_dir();
    std::fs::create_dir_all(repo.join(".axle")).unwrap();
    let file = PathBuf::from(".axle/config.toml");
    let vars = [
        ("AXL_SERVER_URL", s.base.as_str()),
        ("AXL_TOKEN", s.token.as_str()),
        ("AXL_PROJECT", KEY),
    ];
    let e = env(&vars, &repo, &temp_dir());
    std::fs::write(repo.join(&file), schedule("Standup")).unwrap();
    assert_eq!(
        validate(Some(file.clone()), &e).await,
        Ok(".axle/config.toml is valid".into())
    );
    // A job the project lacks is still refused.
    std::fs::write(repo.join(&file), schedule("Nope")).unwrap();
    let err = validate(Some(file), &e).await.unwrap_err();
    assert!(err.contains("does not have"), "{err}");
}

#[tokio::test]
async fn axl_server_url_wins_over_the_config_file() {
    let s = server(KEY).await;
    let home = temp_dir();
    std::fs::create_dir_all(home.join(".axl")).unwrap();
    // Nothing listens on port 9: without the override the request would fail.
    std::fs::write(
        home.join(".axl/config.toml"),
        "server_url = \"http://127.0.0.1:9\"\n",
    )
    .unwrap();
    let cwd = temp_dir();
    std::fs::write(
        cwd.join("axle.toml"),
        "version = 1\n[settings]\nreview.max_rounds = 4\n",
    )
    .unwrap();
    let vars = [
        ("AXL_SERVER_URL", s.base.as_str()),
        ("AXL_TOKEN", s.token.as_str()),
    ];
    assert_eq!(
        validate(None, &env(&vars, &cwd, &home)).await,
        Ok("axle.toml is valid".into())
    );
}

#[tokio::test]
async fn a_local_projects_file_resolves_from_the_folder_holding_axle() {
    // No git and no pin: the project is `local/<host>/<folder>`, named after the repo folder.
    let repo = temp_dir();
    let key = axle::bridge::project::local_key("mac", &repo).unwrap();
    let s = server(&key).await;
    std::fs::create_dir_all(repo.join(".axle")).unwrap();
    std::fs::write(repo.join(".axle/config.toml"), schedule("Standup")).unwrap();
    let vars = [
        ("AXL_SERVER_URL", s.base.as_str()),
        ("AXL_TOKEN", s.token.as_str()),
    ];
    assert_eq!(
        validate(
            Some(PathBuf::from(".axle/config.toml")),
            &env(&vars, &repo, &temp_dir())
        )
        .await,
        Ok(".axle/config.toml is valid".into())
    );
}
