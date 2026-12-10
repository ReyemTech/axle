//! `axl github …` end to end: the CLI against an in-process server whose GitHub is a stub,
//! a temp HOME, and hooks that stand in for the browser, the terminal and stdin.

#[macro_use]
mod common;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axle::cli::github::{GithubEnv, GithubHooks, StatusArgs};
use axle::cli::host::HostHooks;
use axle::client::ClientError;
use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::domain::ProjectDelivery;
use axle::http::AppState;
use axle::service::forge_status::GithubStatus;
use axle::store::Store;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;

const SECRET: &str = "test-secret-0123456789";

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("axle-gh-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    state: AppState,
    base: String,
    stub: GithubStub,
    _file: common::TempDb,
}

async fn server_with(env_read: bool, key: bool) -> Server {
    let (store, file) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        "AXL_GITHUB_TOKEN" if env_read => Some("ghp_envread".into()),
        "AXL_SECRET_KEY" if key => Some(STANDARD.encode([7u8; 32])),
        _ => None,
    })
    .unwrap();
    let now = time::OffsetDateTime::now_utc();
    let p = store
        .upsert_project("github.com/acme/web", "acme/web", now)
        .await
        .unwrap();
    store
        .set_project_delivery(&ProjectDelivery::defaults(&p, now), None, None)
        .await
        .unwrap();
    let state = AppState::new(store as Arc<dyn Store>, Arc::new(SystemClock), config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axle::http::serve(
        listener,
        state.clone(),
        std::future::pending(),
    ));
    Server {
        state,
        base,
        stub,
        _file: file,
    }
}

/// A browser stand-in: called with each URL the command opens.
type Browser = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct Hooks {
    secret: Option<String>,
    terminal: bool,
    typed: Option<String>,
    stdin: Option<String>,
    opened: Mutex<Vec<String>>,
    asked: Mutex<Vec<String>>,
    browser: Option<Browser>,
}

impl Hooks {
    fn owner() -> Self {
        Self {
            secret: Some(SECRET.into()),
            ..Self::default()
        }
    }
    fn opened(&self) -> Vec<String> {
        self.opened.lock().unwrap().clone()
    }
}

impl HostHooks for Hooks {
    fn admin_secret(&self) -> Option<String> {
        self.secret.clone()
    }
    fn approve(&self, _verify_url: &str, _user_code: &str, _no_browser: bool) {
        panic!("no grant expected: tests use the admin secret");
    }
}

impl GithubHooks for Hooks {
    fn open_url(&self, url: &str, _no_browser: bool) {
        self.opened.lock().unwrap().push(url.to_string());
        if let Some(b) = &self.browser {
            b(url);
        }
    }
    fn terminal(&self) -> bool {
        self.terminal
    }
    fn read_secret(&self, question: &str) -> io::Result<String> {
        self.asked.lock().unwrap().push(question.to_string());
        self.typed
            .clone()
            .ok_or_else(|| io::Error::other("no typed answer scripted"))
    }
    fn read_stdin(&self) -> io::Result<String> {
        self.stdin
            .clone()
            .ok_or_else(|| io::Error::other("no stdin scripted"))
    }
    fn callback_wait(&self) -> Duration {
        Duration::from_secs(10)
    }
}

fn env<'a>(home: &TempHome, s: &Server, out: &'a mut Vec<u8>, hooks: &'a Hooks) -> GithubEnv<'a> {
    GithubEnv {
        home: home.path().to_path_buf(),
        server_url: Some(s.base.clone()),
        out,
        hooks,
    }
}

fn plain(json: bool) -> StatusArgs {
    StatusArgs {
        json,
        no_browser: true,
        table: false,
        color: false,
    }
}

#[tokio::test]
async fn status_table_names_sources() {
    let s = server_with(true, true).await;
    s.stub.get(
        "/rate_limit",
        vec![StubResponse::ok(json!({ "resources": { "core": {
            "limit": 5000, "remaining": 4999, "reset": 1_796_810_400_i64 } } }))],
    );
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let st = axle::cli::github::status(&mut env(&home, &s, &mut out, &hooks), plain(false))
        .await
        .unwrap();
    assert_eq!(st.repos.len(), 1);
    let text = String::from_utf8(out).unwrap();
    for want in [
        "acme/web",
        "AXL_GITHUB_TOKEN [env:AXL_GITHUB_TOKEN]",
        "Read lacks:    unknown",
        "Write:         none",
        "Webhook:       not set up",
        "4999 of 5000 left",
        "Last observed: never",
        "Secret key:  ✓ set",
    ] {
        assert!(text.contains(want), "{want:?} missing from:\n{text}");
    }
    // The table form renders too.
    let table = axle::cli::github::render_status(&st, false, true);
    assert!(
        table.contains("Read lacks") && table.contains("env:AXL_GITHUB_TOKEN"),
        "{table}"
    );
}

#[tokio::test]
async fn status_json_round_trips() {
    let s = server_with(true, true).await;
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    axle::cli::github::status(&mut env(&home, &s, &mut out, &hooks), plain(true))
        .await
        .unwrap();
    let back: GithubStatus = serde_json::from_slice(&out).unwrap();
    assert_eq!(back.repos[0].repo, "acme/web");
    assert_eq!(back.repos[0].webhook, None);
}

#[tokio::test]
async fn status_without_owner_auth_fails_clearly() {
    let s = server_with(true, true).await;
    let home = TempHome::new();
    let hooks = Hooks {
        secret: Some("wrong".into()),
        ..Hooks::default()
    };
    let mut out = Vec::new();
    let err = axle::cli::github::status(&mut env(&home, &s, &mut out, &hooks), plain(false))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ClientError::Server(m) if m.contains("owner required")),
        "{err}"
    );
}

#[tokio::test]
async fn revoke_prints_done() {
    let s = server_with(false, true).await;
    s.stub.on(
        "GET",
        "/user",
        vec![StubResponse::ok(json!({ "login": "mario" }))],
    );
    let svc = axle::service::forge_credentials::ForgeCredentialService::new(
        s.state.store.clone(),
        s.state.clock.clone(),
        s.state.credentials.clone().unwrap(),
    );
    let info = svc
        .store_pat(
            axle::delivery::github::credentials::TokenPurpose::Read,
            secrecy::SecretString::from("ghp_abcd1234"),
            "owner",
            None,
        )
        .await
        .unwrap();
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    axle::cli::github::revoke(&mut env(&home, &s, &mut out, &hooks), info.id, true)
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!("Revoked credential {}\n", info.id)
    );
    let mut out = Vec::new();
    let err = axle::cli::github::revoke(&mut env(&home, &s, &mut out, &hooks), info.id, true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no current credential"), "{err}");
}
