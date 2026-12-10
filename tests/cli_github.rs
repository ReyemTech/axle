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
                let card = state.admin_grants.lookup(&c, state.clock.now()).unwrap();
                assert_eq!(card.purpose, axle::http::admin::GrantPurpose::Github);
                assert!(state.admin_grants.decide(card.id, true, state.clock.now()));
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
        "deployments?per_page=1",
        "commits/main/status",
    ] {
        stub.get(
            &format!("/repos/acme/web/{p}"),
            vec![StubResponse::ok(json!([]))],
        );
    }
    stub.get(
        "/repos/acme/web/commits/main/check-runs?per_page=1",
        vec![
            StubResponse::json(403, json!({}))
                .header("x-accepted-github-permissions", "checks=read"),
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
        "metadata=read",
        "pull_requests=read",
        "checks=read",
        "statuses=read",
        "contents=read",
        "deployments=read",
    ] {
        assert!(url.contains(want), "{want} missing from {url}");
    }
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
        "metadata=read",
        "target_name=acme",
    ] {
        assert!(url.contains(want), "{want} missing from {url}");
    }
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
    assert!(text.contains("acme/web: lacks Checks: read"), "{text}");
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
                "checks": "read", "statuses": "write", "deployments": "read" })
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
