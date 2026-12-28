//! `axl github …` end to end: the CLI against an in-process server whose GitHub is a stub,
//! a temp HOME, and hooks that stand in for the browser, the terminal and stdin.

use crate::common;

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
    server_with_env(env_read, key, &[]).await
}

/// [`server_with`], plus `extra` environment variables.
async fn server_with_env(
    env_read: bool,
    key: bool,
    extra: &'static [(&'static str, &'static str)],
) -> Server {
    let (store, file) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        "AXL_GITHUB_TOKEN" if env_read => Some("ghp_envread".into()),
        "AXL_SECRET_KEY" if key => Some(STANDARD.encode([7u8; 32])),
        _ => extra
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.to_string()),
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
    /// The `no_browser` flag of each `open_url`.
    no_browser: Mutex<Vec<bool>>,
    /// The prompts `wait_enter` was called with.
    waited: Mutex<Vec<String>>,
    asked: Mutex<Vec<String>>,
    browser: Option<Browser>,
    /// No admin secret: the owner approves a grant; the code to approve lands here.
    grant: Option<Arc<Mutex<Option<String>>>>,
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
    fn approve(&self, _verify_url: &str, user_code: &str, _no_browser: bool) {
        let Some(code) = &self.grant else {
            panic!("no grant expected: tests use the admin secret");
        };
        *code.lock().unwrap() = Some(user_code.to_string());
    }
    fn poll_interval(&self) -> Option<Duration> {
        self.grant.as_ref().map(|_| Duration::from_millis(20))
    }
}

impl GithubHooks for Hooks {
    fn open_url(&self, url: &str, no_browser: bool) {
        self.opened.lock().unwrap().push(url.to_string());
        self.no_browser.lock().unwrap().push(no_browser);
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
    fn wait_enter(&self, prompt: &str) {
        self.waited.lock().unwrap().push(prompt.to_string());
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
    // `io::Sink` has no size, so leaking one allocates nothing.
    env_err(home, s, out, Box::leak(Box::new(io::sink())), hooks)
}

/// `env`, keeping what goes to stderr in `err`.
fn env_err<'a>(
    home: &TempHome,
    s: &Server,
    out: &'a mut Vec<u8>,
    err: &'a mut dyn io::Write,
    hooks: &'a Hooks,
) -> GithubEnv<'a> {
    GithubEnv {
        home: home.path().to_path_buf(),
        server_url: Some(s.base.clone()),
        out,
        err,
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
        assert!(
            text.contains(want),
            "{want:?} missing from the status output"
        );
    }
    // The table form renders too.
    let table = axle::cli::github::render_status(&st, false, true);
    // The messages name what is missing, not the rendered status (it names credentials).
    assert!(
        table.contains("Read lacks"),
        "the table lacks the Read lacks row"
    );
    assert!(
        table.contains("env:AXL_GITHUB_TOKEN"),
        "the table lacks the env credential source"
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

/// Without `AXL_ADMIN_SECRET` the owner approves in the browser; the instructions go to
/// stderr, so `--json` stdout is still exactly one JSON document.
#[tokio::test]
async fn status_json_with_a_grant_keeps_stdout_json() {
    let s = server_with(true, true).await;
    let home = TempHome::new();
    let code: Arc<Mutex<Option<String>>> = Arc::default();
    let hooks = Hooks {
        grant: Some(code.clone()),
        ..Hooks::default()
    };
    let state = s.state.clone();
    let approver = tokio::spawn(async move {
        loop {
            let seen = code.lock().unwrap().clone();
            if let Some(c) = seen {
                let card = state
                    .admin_grants
                    .lookup(&c, state.clock.now())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(card.purpose, axle::http::admin::GrantPurpose::Github);
                assert!(
                    state
                        .admin_grants
                        .decide(card.id, true, state.clock.now())
                        .await
                        .unwrap()
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let (mut out, mut err) = (Vec::new(), Vec::new());
    axle::cli::github::status(
        &mut env_err(&home, &s, &mut out, &mut err, &hooks),
        plain(true),
    )
    .await
    .unwrap();
    approver.await.unwrap();
    let stdout = String::from_utf8(out).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"));
    assert_eq!(doc["repos"][0]["repo"], "acme/web");
    let stderr = String::from_utf8(err).unwrap();
    assert!(
        stderr.contains("Approve these GitHub credential changes as the owner"),
        "{stderr}"
    );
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

/// `GET /user` and the read probes of `acme/web` answer; Checks is refused.
fn github_ok(stub: &GithubStub) {
    stub.on(
        "GET",
        "/user",
        vec![StubResponse::ok(json!({ "login": "mario" }))],
    );
    stub.get(
        "/repos/acme/web",
        vec![StubResponse::ok(json!({ "default_branch": "main" }))],
    );
    for p in [
        "pulls?per_page=1",
        "commits?per_page=1",
        "commits/main/status",
    ] {
        stub.get(
            &format!("/repos/acme/web/{p}"),
            vec![StubResponse::ok(json!([]))],
        );
    }
    stub.get(
        "/repos/acme/web/deployments?per_page=1",
        vec![
            StubResponse::json(403, json!({}))
                .header("x-accepted-github-permissions", "deployments=read"),
        ],
    );
}

fn token_args() -> axle::cli::github::TokenArgs {
    axle::cli::github::TokenArgs {
        merge: false,
        workflows: false,
        org: None,
        token_stdin: false,
        print: false,
        no_browser: true,
    }
}

#[test]
fn template_url_read() {
    let url = axle::cli::github::token_template_url("https://github.com", false, false, None);
    assert!(
        url.starts_with("https://github.com/settings/personal-access-tokens/new?"),
        "{url}"
    );
    for want in [
        "name=Axle+read",
        "expires_in=90",
        "pull_requests=read",
        "statuses=read",
        "contents=read",
        "deployments=read",
    ] {
        assert!(url.contains(want), "{want} missing from {url}");
    }
    // GitHub's form has no Checks permission for fine-grained tokens, and Metadata: read is
    // always granted, so neither is a template parameter (the UI's create links agree).
    assert!(!url.contains("checks"), "{url}");
    assert!(!url.contains("metadata"), "{url}");
    assert!(!url.contains("=write"), "{url}");
    assert!(!url.contains("target_name"), "{url}");
}

#[test]
fn template_url_merge_workflows_org() {
    let url =
        axle::cli::github::token_template_url("https://ghe.acme.io/", true, true, Some("acme"));
    assert!(url.starts_with("https://ghe.acme.io/settings/personal-access-tokens/new?"));
    for want in [
        "name=Axle+merge",
        "contents=write",
        "pull_requests=write",
        "workflows=write",
        "target_name=acme",
    ] {
        assert!(url.contains(want), "{want} missing from {url}");
    }
    assert!(!url.contains("checks"), "{url}");
    assert!(
        !axle::cli::github::token_template_url("https://github.com", true, false, None)
            .contains("workflows")
    );
}

#[tokio::test]
async fn token_without_tty_needs_flag() {
    let s = server_with(false, true).await;
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let err = axle::cli::github::token(&mut env(&home, &s, &mut out, &hooks), token_args())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("--token-stdin"), "{err}");
    assert!(hooks.opened().is_empty(), "nothing opened");
    assert!(s.stub.requests().is_empty());
}

#[tokio::test]
async fn token_prompt_opens_form_and_stores() {
    let s = server_with(false, true).await;
    github_ok(&s.stub);
    let home = TempHome::new();
    let hooks = Hooks {
        terminal: true,
        typed: Some("  ghp_typedWXYZ\n".into()),
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let got = axle::cli::github::token(&mut env(&home, &s, &mut out, &hooks), token_args())
        .await
        .unwrap();
    assert!(got.stored);
    assert!(got.restart, "the source was off at start");
    let opened = hooks.opened();
    assert_eq!(opened.len(), 1);
    assert!(
        opened[0].starts_with(&format!(
            "{}/settings/personal-access-tokens/new?",
            s.stub.url
        )),
        "{opened:?}"
    );
    assert_eq!(
        hooks.asked.lock().unwrap()[0],
        "Paste the read token (hidden)"
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("acme/web: lacks Deployments: read"), "{text}");
    assert!(text.contains("Stored the read token …WXYZ"), "{text}");
    assert!(text.contains("restart it"), "{text}");
    assert!(
        !text.contains("ghp_typedWXYZ"),
        "the token is never echoed: {text}"
    );
}

#[tokio::test]
async fn token_stdin_stores_merge_token() {
    let s = server_with(true, true).await;
    github_ok(&s.stub);
    let home = TempHome::new();
    let hooks = Hooks {
        stdin: Some("ghp_pipedMRGE\n".into()),
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let got = axle::cli::github::token(
        &mut env(&home, &s, &mut out, &hooks),
        axle::cli::github::TokenArgs {
            merge: true,
            token_stdin: true,
            ..token_args()
        },
    )
    .await
    .unwrap();
    assert!(got.stored);
    assert!(
        hooks.opened().is_empty(),
        "with --token-stdin the form is not opened"
    );
    let methods: Vec<String> = s
        .stub
        .requests()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path_and_query))
        .collect();
    assert!(
        methods.contains(&"PUT /repos/acme/web/pulls/0/merge".to_string()),
        "{methods:?}"
    );
    let list = s.state.store.list_forge_credentials().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].purpose.as_str(), "merge");
}

#[tokio::test]
async fn token_print_checks_and_prints_env_line() {
    let s = server_with(false, false).await;
    github_ok(&s.stub);
    let home = TempHome::new();
    let hooks = Hooks {
        stdin: Some("ghp_printME12".into()),
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let got = axle::cli::github::token(
        &mut env(&home, &s, &mut out, &hooks),
        axle::cli::github::TokenArgs {
            merge: true,
            token_stdin: true,
            print: true,
            ..token_args()
        },
    )
    .await;
    // Without AXL_SECRET_KEY nothing can be stored, but a token can still be checked.
    let got = got.unwrap();
    assert!(!got.stored);
    assert!(
        String::from_utf8(out)
            .unwrap()
            .ends_with("AXL_GITHUB_MERGE_TOKEN=ghp_printME12\n")
    );

    let s = server_with(false, true).await;
    github_ok(&s.stub);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let got = axle::cli::github::token(
        &mut env_err(&home, &s, &mut out, &mut err, &hooks),
        axle::cli::github::TokenArgs {
            merge: true,
            token_stdin: true,
            print: true,
            ..token_args()
        },
    )
    .await
    .unwrap();
    assert!(!got.stored);
    // With --print stdout is only the env line; the notes go to stderr.
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "AXL_GITHUB_MERGE_TOKEN=ghp_printME12\n");
    let notes = String::from_utf8(err).unwrap();
    assert!(notes.contains("The token belongs to"), "{notes}");
    assert!(
        s.state
            .store
            .list_forge_credentials()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn token_rejected_names_it() {
    let s = server_with(false, true).await;
    s.stub.on("GET", "/user", vec![StubResponse::status(401)]);
    let home = TempHome::new();
    let hooks = Hooks {
        stdin: Some("ghp_bad".into()),
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let err = axle::cli::github::token(
        &mut env(&home, &s, &mut out, &hooks),
        axle::cli::github::TokenArgs {
            token_stdin: true,
            ..token_args()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("GitHub rejected the token"),
        "{err}"
    );
}

#[test]
fn manifest_has_permissions_and_events() {
    use axle::cli::github::app::manifest;
    let m = manifest(
        "Axle acme",
        "https://axle.example.com",
        "https://axle.example.com/v1/forge/github/webhook",
        true,
        "http://127.0.0.1:5000/callback",
        false,
    );
    assert_eq!(
        m["default_permissions"],
        json!({ "metadata": "read", "contents": "write", "pull_requests": "write",
                "checks": "read", "statuses": "write", "deployments": "read",
                "merge_queues": "read", "issues": "write",
                "organization_projects": "read", "vulnerability_alerts": "read",
                "security_events": "read" })
    );
    assert_eq!(
        m["hook_attributes"]["url"],
        "https://axle.example.com/v1/forge/github/webhook"
    );
    assert_eq!(m["hook_attributes"]["active"], true);
    assert_eq!(m["redirect_url"], "http://127.0.0.1:5000/callback");
    assert_eq!(m["public"], false);
    let events: Vec<&str> = m["default_events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert!(events.contains(&"pull_request") && events.contains(&"check_run"));
    assert!(events.contains(&"merge_group"), "{events:?}");
    assert_eq!(m["request_oauth_on_install"], true);
    assert_eq!(m["setup_on_update"], true);
    assert_eq!(
        m["setup_url"],
        "https://axle.example.com/v1/forge/github/install/callback"
    );
    assert_eq!(
        m["callback_urls"],
        json!(["https://axle.example.com/v1/forge/github/install/callback"])
    );
    let w = manifest("a", "u", "w", false, "r", true);
    assert_eq!(w["default_permissions"]["workflows"], "write");
}

#[test]
fn new_app_url_user_and_org() {
    use axle::cli::github::app::new_app_url;
    assert_eq!(
        new_app_url("https://github.com/", None, "s1"),
        "https://github.com/settings/apps/new?state=s1"
    );
    assert_eq!(
        new_app_url("https://github.com", Some("acme"), "s1"),
        "https://github.com/organizations/acme/settings/apps/new?state=s1"
    );
}

#[tokio::test]
async fn callback_rejects_wrong_state() {
    use axle::cli::github::app::Callback;
    let cb = Callback::start(|redirect, state| format!("{redirect}|{state}"))
        .await
        .unwrap();
    let base = cb.url();
    let state = cb.state().to_string();
    let http = reqwest::Client::new();
    let page = http.get(&base).send().await.unwrap().text().await.unwrap();
    assert_eq!(page, format!("{base}callback|{state}"));
    let wrong = http
        .get(format!("{base}callback?code=abc&state=nope"))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status().as_u16(), 400);
    let missing = http
        .get(format!("{base}callback?code=abc"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status().as_u16(), 400);
    let right = http
        .get(format!("{base}callback?code=abc&state={state}"))
        .send()
        .await
        .unwrap();
    assert_eq!(right.status().as_u16(), 200);
    assert_eq!(cb.code(Duration::from_secs(5)).await.unwrap(), "abc");
}

/// A browser that, on the loopback page, reads the `state` from the form GitHub would get
/// and follows GitHub's redirect back with `code=abc`.
fn github_browser() -> Browser {
    Box::new(|url: &str| {
        if !(url.starts_with("http://127.0.0.1") && url.ends_with('/')) {
            return;
        }
        let url = url.to_string();
        tokio::spawn(async move {
            let page = reqwest::get(&url).await.unwrap().text().await.unwrap();
            assert!(page.contains("name=manifest"), "{page}");
            let state = page
                .split("state=")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap()
                .to_string();
            let back = reqwest::get(format!("{url}callback?code=abc&state={state}"))
                .await
                .unwrap();
            assert_eq!(back.status().as_u16(), 200);
        });
    })
}

fn conversion(stub: &GithubStub) {
    stub.on(
        "POST",
        "/app-manifests/abc/conversions",
        vec![StubResponse::json(
            201,
            json!({ "id": 4242, "slug": "axle-acme", "pem": common::app_key::test_pem(),
                    "webhook_secret": "whsec_fromgithub",
                    "client_id": "Iv1.client42", "client_secret": "cs_fromgithub",
                    "html_url": "https://github.com/apps/axle-acme" }),
        )],
    );
}

fn app_args() -> axle::cli::github::AppCreateArgs {
    axle::cli::github::AppCreateArgs {
        org: Some("acme".into()),
        name: None,
        webhook_url: None,
        workflows: false,
        print: false,
        no_browser: true,
        new_app: false,
    }
}

#[tokio::test]
async fn app_create_stores_and_opens_install() {
    let s = server_with(false, true).await;
    conversion(&s.stub);
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(json!({ "slug": "axle-acme" }))],
    );
    let home = TempHome::new();
    let hooks = Hooks {
        browser: Some(github_browser()),
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let got = axle::cli::github::app_create(&mut env(&home, &s, &mut out, &hooks), app_args())
        .await
        .unwrap();
    assert_eq!(got.app_id, "4242");
    assert!(got.stored);
    assert_eq!(
        got.install_url,
        "https://github.com/apps/axle-acme/installations/new"
    );
    let opened = hooks.opened();
    assert_eq!(opened.len(), 2, "{opened:?}");
    assert_eq!(opened[1], got.install_url);
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("starts inactive"),
        "a loopback webhook URL is flagged: {text}"
    );
    assert!(
        text.contains("cannot merge PRs that change .github/workflows/"),
        "an App without --workflows says what it cannot merge: {text}"
    );
    assert!(
        text.contains("Stored the GitHub App axle-acme (4242)"),
        "{text}"
    );
    assert!(
        !text.contains("BEGIN RSA"),
        "the key is not printed: {text}"
    );
    assert!(
        !text.contains("cs_fromgithub"),
        "the client secret is not printed: {text}"
    );
    // The server keeps the OAuth client with the App, so nothing is left on this machine.
    assert!(!text.contains("OAuth client"), "{text}");
    assert!(
        !home.path().join(".axl/github-app-4242-oauth.env").exists(),
        "no local OAuth file"
    );
    // The conversion went to the stub, unauthenticated; the App row is on the server.
    let conv = s
        .stub
        .requests()
        .into_iter()
        .find(|r| r.path_and_query == "/app-manifests/abc/conversions")
        .unwrap();
    assert_eq!(conv.authorization, None);
    let app = s
        .state
        .credentials
        .as_ref()
        .unwrap()
        .app()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.app_id, "4242");
    let oauth = app
        .oauth()
        .expect("the OAuth client is stored with the App");
    assert_eq!(oauth.client_id, "Iv1.client42");
}

#[tokio::test]
async fn app_create_print_writes_env_lines() {
    let s = server_with(false, false).await;
    conversion(&s.stub);
    let home = TempHome::new();
    let hooks = Hooks {
        browser: Some(github_browser()),
        ..Hooks::owner()
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let got = axle::cli::github::app_create(
        &mut env_err(&home, &s, &mut out, &mut err, &hooks),
        axle::cli::github::AppCreateArgs {
            print: true,
            webhook_url: Some("https://axle.example.com/v1/forge/github/webhook".into()),
            ..app_args()
        },
    )
    .await
    .unwrap();
    assert!(!got.stored);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("AXL_GITHUB_APP_ID=4242\n"), "{text}");
    assert!(
        text.contains("AXL_GITHUB_APP_PRIVATE_KEY='-----BEGIN RSA PRIVATE KEY-----"),
        "{text}"
    );
    assert!(
        text.contains("AXL_GITHUB_WEBHOOK_SECRET=whsec_fromgithub\n"),
        "{text}"
    );
    assert!(
        text.contains("AXL_GITHUB_APP_CLIENT_ID=Iv1.client42\n"),
        "{text}"
    );
    assert!(
        text.contains("AXL_GITHUB_APP_CLIENT_SECRET=cs_fromgithub\n"),
        "{text}"
    );
    assert!(!text.contains("starts inactive"), "{text}");
    // The notes (the Workflows warning, where to open and install) go to stderr.
    for note in [
        "Workflows permission",
        "to create the App",
        "Install the App",
    ] {
        assert!(!text.contains(note), "{text}");
    }
    let notes = String::from_utf8(err).unwrap();
    assert!(notes.contains("Install the App"), "{notes}");
    assert!(
        s.state
            .store
            .list_forge_credentials()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn app_create_needs_secret_key_before_browser() {
    let s = server_with(false, false).await;
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let err = axle::cli::github::app_create(&mut env(&home, &s, &mut out, &hooks), app_args())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("AXL_SECRET_KEY"), "{err}");
    assert!(hooks.opened().is_empty());
}

#[tokio::test]
async fn app_create_refused_code_is_named() {
    let s = server_with(false, true).await;
    s.stub.on(
        "POST",
        "/app-manifests/abc/conversions",
        vec![StubResponse::status(404)],
    );
    let home = TempHome::new();
    let hooks = Hooks {
        browser: Some(github_browser()),
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let err = axle::cli::github::app_create(&mut env(&home, &s, &mut out, &hooks), app_args())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("GitHub refused the manifest code (HTTP 404)"),
        "{err}"
    );
}

#[tokio::test]
async fn app_create_store_failure_keeps_secrets() {
    let s = server_with(false, true).await;
    // GitHub hands back a key the server cannot use: the store is refused after the App
    // exists on GitHub.
    s.stub.on(
        "POST",
        "/app-manifests/abc/conversions",
        vec![StubResponse::json(
            201,
            json!({ "id": 4243, "slug": "axle-acme", "pem": "not a key",
                    "webhook_secret": "whsec_kept", "client_id": "Iv1.c", "client_secret": "cs_kept",
                    "html_url": "https://github.com/apps/axle-acme" }),
        )],
    );
    let home = TempHome::new();
    let hooks = Hooks {
        browser: Some(github_browser()),
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let err = axle::cli::github::app_create(&mut env(&home, &s, &mut out, &hooks), app_args())
        .await
        .unwrap_err()
        .to_string();
    let path = home.path().join(".axl/github-app-4243.env");
    assert!(
        err.contains("GitHub created the App axle-acme (4243)"),
        "{err}"
    );
    assert!(err.contains(&path.display().to_string()), "{err}");
    assert!(
        err.contains("https://github.com/settings/apps/axle-acme"),
        "{err}"
    );
    assert!(
        !err.contains("cs_kept") && !err.contains("whsec_kept"),
        "{err}"
    );
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("AXL_GITHUB_APP_ID=4243\n"), "{saved}");
    assert!(
        saved.contains("AXL_GITHUB_APP_CLIENT_SECRET=cs_kept\n"),
        "{saved}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    // Nothing reached stdout, and no install page was opened for an App nobody stored.
    assert!(!String::from_utf8(out).unwrap().contains("cs_kept"));
    assert_eq!(hooks.opened().len(), 1);
}

// --- axl github app sync ---------------------------------------------------------------

const HOOK_URL: &str = "https://axle.example.com/v1/forge/github/webhook";

/// `GET /app` for an organization App with `perms` and `events`.
fn app_json(perms: &[(&str, &str)], events: &[&str]) -> serde_json::Value {
    let p: serde_json::Map<String, serde_json::Value> = perms
        .iter()
        .map(|(n, l)| (n.to_string(), json!(l)))
        .collect();
    json!({ "id": 4242, "slug": "axle-acme", "owner": { "login": "acme", "type": "Organization" },
            "permissions": p, "events": events })
}

fn full_perms() -> Vec<(&'static str, &'static str)> {
    axle::delivery::github::permissions::APP_PERMISSIONS.to_vec()
}

fn full_events() -> Vec<&'static str> {
    axle::delivery::github::permissions::APP_EVENTS.to_vec()
}

/// `GET /app/installations` with installation 77 on `acme`, granting `perms` and `events`.
fn installations_json(perms: &[(&str, &str)], events: &[&str]) -> serde_json::Value {
    let p: serde_json::Map<String, serde_json::Value> = perms
        .iter()
        .map(|(n, l)| (n.to_string(), json!(l)))
        .collect();
    json!([{ "id": 77, "account": { "login": "acme", "type": "Organization" },
             "repository_selection": "all", "permissions": p, "events": events }])
}

/// A server with a stored App (webhook secret `whsec_stored`) and installation 77 bound.
async fn server_with_app(installation: serde_json::Value) -> Server {
    server_with_app_env(installation, &[]).await
}

/// [`server_with_app`], plus `extra` environment variables.
async fn server_with_app_env(
    installation: serde_json::Value,
    extra: &'static [(&'static str, &'static str)],
) -> Server {
    let s = server_with_env(false, true, extra).await;
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(app_json(&full_perms(), &full_events()))],
    );
    s.stub.get(
        "/app/installations?per_page=100&page=1",
        vec![StubResponse::ok(installation)],
    );
    let resolver = s.state.credentials.clone().unwrap();
    // A single-scope server binds every installation (as `axl serve` sets it).
    resolver.set_binding(axle::delivery::github::resolver::Binding::Auto);
    let svc = axle::service::forge_credentials::ForgeCredentialService::new(
        s.state.store.clone(),
        s.state.clock.clone(),
        resolver,
    );
    svc.store_app(
        "4242".into(),
        &common::app_key::test_pem(),
        Some("whsec_stored".into()),
        "owner",
    )
    .await
    .unwrap();
    svc.sync_installations().await.unwrap();
    s.stub.clear();
    s
}

fn hook_config(url: &str, secret: bool) -> serde_json::Value {
    json!({ "url": url, "content_type": "json", "insecure_ssl": "0",
            "secret": if secret { json!("********") } else { serde_json::Value::Null } })
}

fn sync_args() -> axle::cli::github::AppSyncArgs {
    axle::cli::github::AppSyncArgs {
        no_browser: true,
        check: false,
        webhook_url: Some(HOOK_URL.into()),
    }
}

fn methods(stub: &GithubStub) -> Vec<String> {
    stub.requests()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path_and_query))
        .collect()
}

#[tokio::test]
async fn app_sync_in_sync_changes_nothing() {
    let s = server_with_app(installations_json(&full_perms(), &full_events())).await;
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(HOOK_URL, true))],
    );
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let got = axle::cli::github::app_sync(&mut env(&home, &s, &mut out, &hooks), sync_args())
        .await
        .unwrap();
    assert!(got.in_sync(), "{:?}", got.report);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("GitHub App axle-acme is in sync"), "{text}");
    assert!(text.contains("axl github repos sync"), "{text}");
    assert!(hooks.opened().is_empty());
    assert!(
        !methods(&s.stub).iter().any(|m| m.starts_with("PATCH")),
        "{:?}",
        methods(&s.stub)
    );
    // The server's drift is clear, so no card and the Health tab says in sync.
    assert!(s.state.app_drift.drift().is_none());
    assert_eq!(s.state.app_drift.summary().map(|(_, n)| n), Some(0));
}

/// A private UI (`AXL_PUBLIC_URL`) behind a public hooks host (`AXL_GITHUB_WEBHOOK_URL`):
/// sync without `--webhook-url` keeps the hooks host, and the status names it.
#[tokio::test]
async fn app_sync_defaults_to_the_webhook_url_override() {
    const PUBLIC_HOOK: &str = "https://hooks.example.com/v1/forge/github/webhook";
    let s = server_with_app_env(
        installations_json(&full_perms(), &full_events()),
        &[
            ("AXL_PUBLIC_URL", "https://axle.internal.example"),
            ("AXL_GITHUB_WEBHOOK_URL", PUBLIC_HOOK),
        ],
    )
    .await;
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(PUBLIC_HOOK, true))],
    );
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let args = axle::cli::github::AppSyncArgs {
        webhook_url: None,
        ..sync_args()
    };
    let got = axle::cli::github::app_sync(&mut env(&home, &s, &mut out, &hooks), args)
        .await
        .unwrap();
    assert!(got.in_sync(), "{:?}", got.report);
    assert_eq!(got.report.webhook_url.as_deref(), Some(PUBLIC_HOOK));
    assert!(
        !methods(&s.stub).iter().any(|m| m.starts_with("PATCH")),
        "{:?}",
        methods(&s.stub)
    );
    let info = axle::service::forge_status::info(None, &s.state.config, true).await;
    assert_eq!(info.webhook_url.as_deref(), Some(PUBLIC_HOOK));
    // A new App's homepage stays the UI, not the hooks host.
    assert_eq!(
        info.public_url.as_deref(),
        Some("https://axle.internal.example")
    );
    assert!(info.webhook_url_override);
}

#[tokio::test]
async fn app_sync_pushes_webhook_drift() {
    let s = server_with_app(installations_json(&full_perms(), &full_events())).await;
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(
            "https://old.example.com/hook",
            false,
        ))],
    );
    s.stub.on(
        "PATCH",
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(HOOK_URL, true))],
    );
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let got = axle::cli::github::app_sync(&mut env(&home, &s, &mut out, &hooks), sync_args())
        .await
        .unwrap();
    assert!(got.in_sync(), "{:?}", got.report);
    let patch = s
        .stub
        .requests()
        .into_iter()
        .find(|r| r.method == "PATCH")
        .expect("the webhook config is pushed");
    let body: serde_json::Value = serde_json::from_str(&patch.body).unwrap();
    assert_eq!(body["url"], HOOK_URL);
    assert_eq!(body["secret"], "whsec_stored");
    assert!(
        patch
            .authorization
            .as_deref()
            .is_some_and(|a| a.starts_with("Bearer ey")),
        "sent with the App's JWT"
    );
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains(&format!(
            "Updated Webhook URL: https://old.example.com/hook → {HOOK_URL}"
        )),
        "{text}"
    );
    assert!(text.contains("Updated Webhook secret"), "{text}");
    assert!(
        !text.contains("whsec_stored"),
        "the secret is never printed: {text}"
    );
}

#[tokio::test]
async fn app_sync_check_reports_drift_without_changes() {
    let mut perms = full_perms();
    perms.retain(|(n, _)| *n != "merge_queues");
    let mut events = full_events();
    events.retain(|e| *e != "merge_group");
    let s = server_with_app(installations_json(&perms, &events)).await;
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(app_json(&perms, &events))],
    );
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(
            "https://old.example.com/hook",
            true,
        ))],
    );
    let home = TempHome::new();
    let hooks = Hooks {
        terminal: true,
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let got = axle::cli::github::app_sync(
        &mut env(&home, &s, &mut out, &hooks),
        axle::cli::github::AppSyncArgs {
            check: true,
            ..sync_args()
        },
    )
    .await
    .unwrap();
    assert!(!got.in_sync());
    assert_eq!(axle::cli::github::DRIFT_EXIT, 3);
    assert!(
        !methods(&s.stub).iter().any(|m| m.starts_with("PATCH")),
        "--check pushes nothing: {:?}",
        methods(&s.stub)
    );
    assert!(hooks.opened().is_empty(), "--check opens nothing");
    assert!(
        hooks.waited.lock().unwrap().is_empty(),
        "--check waits for nothing"
    );
    let text = String::from_utf8(out).unwrap();
    for want in [
        "GitHub App axle-acme is missing 5 settings:",
        "Webhook URL: https://old.example.com/hook → ",
        "App permission Merge queues: read (has none)",
        "App event merge_group (not subscribed)",
        "Installation on acme: Merge queues: read (has none) not accepted",
        "Installation on acme: event merge_group not accepted",
        "App settings: http://127.0.0.1",
        "/organizations/acme/settings/apps/axle-acme/permissions",
        "/organizations/acme/settings/installations/77",
    ] {
        assert!(text.contains(want), "{want:?} missing from {text}");
    }
    // The check also feeds the server's Needs you card.
    let drift = s.state.app_drift.drift().expect("drift recorded");
    assert_eq!(drift.report.missing_count(), 5);
}

#[tokio::test]
async fn app_sync_opens_settings_then_installation_and_rechecks() {
    let mut perms = full_perms();
    perms.retain(|(n, _)| *n != "merge_queues");
    let mut events = full_events();
    events.retain(|e| *e != "merge_group");
    let s = server_with_app(installations_json(&perms, &events)).await;
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(app_json(&perms, &events))],
    );
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(HOOK_URL, true))],
    );
    let stub_url = s.stub.url.clone();
    // The "browser": the owner saves the App's settings when its page opens, and the
    // installation's admin accepts when the installation's page opens.
    let stub = s.stub.clone();
    let hooks = Hooks {
        terminal: true,
        browser: Some(Box::new(move |url: &str| {
            if url.ends_with("/settings/apps/axle-acme/permissions") {
                stub.on(
                    "GET",
                    "/app",
                    vec![StubResponse::ok(app_json(&full_perms(), &full_events()))],
                );
            } else if url.ends_with("/settings/installations/77") {
                stub.get(
                    "/app/installations?per_page=100&page=1",
                    vec![StubResponse::ok(installations_json(
                        &full_perms(),
                        &full_events(),
                    ))],
                );
            }
        })),
        ..Hooks::owner()
    };
    let home = TempHome::new();
    let mut out = Vec::new();
    let mut genv = env(&home, &s, &mut out, &hooks);
    let got = axle::cli::github::app_sync(&mut genv, sync_args())
        .await
        .unwrap();
    assert!(got.in_sync(), "{:?}", got.report);
    let opened = hooks.opened();
    assert_eq!(
        opened,
        vec![
            format!("{stub_url}/organizations/acme/settings/apps/axle-acme/permissions"),
            format!("{stub_url}/organizations/acme/settings/installations/77"),
        ]
    );
    assert!(
        hooks.no_browser.lock().unwrap().iter().all(|n| *n),
        "--no-browser is passed to every open"
    );
    assert_eq!(hooks.waited.lock().unwrap().len(), 2);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("GitHub has no API"), "{text}");
    assert!(
        text.contains("Accept the new permissions on acme's installation"),
        "{text}"
    );
    assert!(text.contains("GitHub App axle-acme is in sync"), "{text}");
    assert!(s.state.app_drift.drift().is_none(), "the card clears");
}

#[tokio::test]
async fn app_sync_without_a_terminal_does_not_wait() {
    let mut perms = full_perms();
    perms.retain(|(n, _)| *n != "merge_queues");
    let s = server_with_app(installations_json(&full_perms(), &full_events())).await;
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(app_json(&perms, &full_events()))],
    );
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(HOOK_URL, true))],
    );
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let got = axle::cli::github::app_sync(&mut env(&home, &s, &mut out, &hooks), sync_args())
        .await
        .unwrap();
    assert!(!got.in_sync());
    assert!(hooks.waited.lock().unwrap().is_empty());
    assert_eq!(
        hooks.opened().len(),
        1,
        "the App's page is still printed and opened"
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Still out of sync:"), "{text}");
}

#[tokio::test]
async fn app_create_hands_off_to_sync_when_an_app_exists() {
    let s = server_with_app(installations_json(&full_perms(), &full_events())).await;
    conversion(&s.stub);
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(HOOK_URL, true))],
    );
    let home = TempHome::new();
    let hooks = Hooks {
        browser: Some(github_browser()),
        ..Hooks::owner()
    };
    let mut out = Vec::new();
    let got = axle::cli::github::app_create(
        &mut env(&home, &s, &mut out, &hooks),
        axle::cli::github::AppCreateArgs {
            webhook_url: Some(HOOK_URL.into()),
            ..app_args()
        },
    )
    .await
    .unwrap();
    assert_eq!(got.app_id, "4242");
    assert!(got.synced.as_ref().is_some_and(|s| s.in_sync()));
    assert!(hooks.opened().is_empty(), "no new-App form opened");
    assert!(
        !methods(&s.stub).iter().any(|m| m.contains("app-manifests")),
        "no second App: {:?}",
        methods(&s.stub)
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("already has the GitHub App 4242"), "{text}");
    assert!(text.contains("--new"), "{text}");
}

#[tokio::test]
async fn app_sync_without_an_app_says_create() {
    let s = server_with(false, true).await;
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let err = axle::cli::github::app_sync(&mut env(&home, &s, &mut out, &hooks), sync_args())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("axl github app create"), "{err}");
}

/// The server's own check (at start, then daily): drift is recorded once and keeps its
/// `since` while unchanged; the App back in sync clears it. It never pushes anything and
/// does not compare the webhook URL (an App may deliver through a proxy).
#[tokio::test]
async fn server_check_records_drift_once_and_clears_in_sync() {
    use axle::service::github_app_sync::check_and_record;
    let mut perms = full_perms();
    perms.retain(|(n, _)| *n != "merge_queues");
    let s = server_with_app(installations_json(&full_perms(), &full_events())).await;
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(app_json(&perms, &full_events()))],
    );
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(
            "https://proxy.example.com/hook",
            false,
        ))],
    );
    let resolver = s.state.credentials.clone().unwrap();
    let run = || {
        check_and_record(
            &resolver,
            &*s.state.store,
            &*s.state.clock,
            &s.state.app_drift,
        )
    };
    run().await;
    let first = s.state.app_drift.drift().expect("drift raised");
    let lines = first.report.lines();
    assert_eq!(
        lines,
        vec![
            "Webhook secret: not set → the server's webhook secret".to_string(),
            "App permission Merge queues: read (has none)".to_string(),
        ],
        "the URL is not compared; the missing secret is"
    );
    run().await;
    let second = s.state.app_drift.drift().unwrap();
    assert_eq!(
        second.since, first.since,
        "the same drift is not raised again"
    );
    assert!(
        !methods(&s.stub).iter().any(|m| m.starts_with("PATCH")),
        "the server check changes nothing"
    );
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(app_json(&full_perms(), &full_events()))],
    );
    s.stub.get(
        "/app/hook/config",
        vec![StubResponse::ok(hook_config(
            "https://proxy.example.com/hook",
            true,
        ))],
    );
    run().await;
    assert!(s.state.app_drift.drift().is_none(), "in sync clears it");
    assert_eq!(s.state.app_drift.summary().map(|(_, n)| n), Some(0));
}

fn repos_args(installation: Option<&str>, json: bool) -> axle::cli::github::ReposSyncArgs {
    axle::cli::github::ReposSyncArgs {
        installation: installation.map(str::to_string),
        json,
        no_browser: true,
    }
}

/// Installation 77's token and its first page of repositories.
fn repos_page(s: &Server, page: StubResponse) {
    s.stub.on(
        "POST",
        "/app/installations/77/access_tokens",
        vec![StubResponse::json(
            201,
            json!({ "token": "ghs_77", "expires_at": "2099-01-01T00:00:00Z" }),
        )],
    );
    s.stub.on(
        "GET",
        "/installation/repositories?per_page=100&page=1",
        vec![page],
    );
}

#[tokio::test]
async fn repos_sync_imports_and_prints_each_installation() {
    let s = server_with_app(installations_json(&full_perms(), &full_events())).await;
    repos_page(
        &s,
        StubResponse::ok(json!({ "repositories": [
            { "id": 1, "full_name": "acme/web" }, { "id": 2, "full_name": "acme/api" }
        ]})),
    );
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let got = axle::cli::github::repos_sync(
        &mut env(&home, &s, &mut out, &hooks),
        repos_args(None, false),
    )
    .await
    .unwrap();
    assert!(got.complete());
    assert_eq!(got.accounts.len(), 1);
    assert_eq!(got.accounts[0].installation, "77");
    assert_eq!(got.accounts[0].created, 2);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("acme") && text.contains("complete"), "{text}");
    let imported = s
        .state
        .store
        .list_projects()
        .await
        .unwrap()
        .into_iter()
        .filter(|p| p.app_visible == Some(true))
        .count();
    assert_eq!(imported, 2);
}

#[tokio::test]
async fn repos_sync_flags_an_incomplete_listing() {
    let s = server_with_app(installations_json(&full_perms(), &full_events())).await;
    let next = format!(
        "<{}/installation/repositories?per_page=100&page=2>; rel=\"next\"",
        s.stub.url
    );
    repos_page(
        &s,
        StubResponse::ok(json!({ "repositories": [ { "id": 1, "full_name": "acme/web" } ]}))
            .header("link", &next)
            .header("x-ratelimit-remaining", "0"),
    );
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    let got = axle::cli::github::repos_sync(
        &mut env(&home, &s, &mut out, &hooks),
        repos_args(Some("77"), false),
    )
    .await
    .unwrap();
    assert!(!got.complete());
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("INCOMPLETE"), "{text}");
}

#[tokio::test]
async fn repos_sync_json_and_unknown_installation() {
    let s = server_with_app(installations_json(&full_perms(), &full_events())).await;
    repos_page(
        &s,
        StubResponse::ok(json!({ "repositories": [ { "id": 1, "full_name": "acme/web" } ]})),
    );
    let home = TempHome::new();
    let hooks = Hooks::owner();
    let mut out = Vec::new();
    axle::cli::github::repos_sync(
        &mut env(&home, &s, &mut out, &hooks),
        repos_args(None, true),
    )
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["accounts"][0]["created"], 1);
    assert_eq!(v["accounts"][0]["complete"], true);
    assert_eq!(v["accounts"][0]["renamed"], 0);

    let mut out = Vec::new();
    let err = axle::cli::github::repos_sync(
        &mut env(&home, &s, &mut out, &hooks),
        repos_args(Some("999"), false),
    )
    .await;
    assert!(err.is_err());
}

/// GitHub never grants organization permissions to a personal installation, so one that
/// lacks them has no drift; an organization installation lacking them still does.
#[tokio::test]
async fn organization_permissions_are_asked_only_of_organizations() {
    use axle::service::github_app_sync::check;
    let mut perms = full_perms();
    perms.retain(|(n, _)| !n.starts_with("organization_"));
    for (kind, drift) in [("User", false), ("Organization", true)] {
        let mut inst = installations_json(&perms, &full_events());
        inst[0]["account"]["type"] = json!(kind);
        let s = server_with_app(inst.clone()).await;
        s.stub.on(
            "GET",
            "/app",
            vec![StubResponse::ok(app_json(&full_perms(), &full_events()))],
        );
        s.stub.get(
            "/app/hook/config",
            vec![StubResponse::ok(hook_config(HOOK_URL, true))],
        );
        s.stub.get(
            "/app/installations?per_page=100&page=1",
            vec![StubResponse::ok(inst)],
        );
        let resolver = s.state.credentials.clone().unwrap();
        let report = check(&resolver, &*s.state.store, None, false, s.state.clock.now())
            .await
            .unwrap();
        let lines = report.lines();
        if drift {
            assert_eq!(report.installations.len(), 1, "{kind}: {lines:?}");
            let names: Vec<&str> = report.installations[0]
                .permissions
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            assert_eq!(names, ["organization_projects"], "{kind}: {lines:?}");
        } else {
            assert!(report.installations.is_empty(), "{kind}: {lines:?}");
        }
    }
}

#[tokio::test]
async fn status_names_where_to_fix() {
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
    let text = String::from_utf8(out).unwrap();
    let want = "acme/web (read) fix: AXL_GITHUB_TOKEN is not checked; store the token with axl github token to check it";
    assert!(text.contains(want), "{want:?} missing from:\n{text}");
    assert!(axle::cli::github::render_status(&st, false, true).contains(want));
    // A lane from an older server has no `fix`, and still parses.
    let old: axle::shared::forge::LaneStatus = serde_json::from_value(json!({
        "source": "env:AXL_GITHUB_TOKEN", "credential": "AXL_GITHUB_TOKEN",
        "missing": null, "error": null
    }))
    .unwrap();
    assert_eq!(old.fix, None);
}
