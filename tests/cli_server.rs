//! Several servers and scopes on one machine: `axl server`, `axl scope`, the global
//! `--server` flag, repository bindings, what the bridge and hooks resolve, and the
//! server's `X-Axl-Scope` check and `/v1/scopes`. Temp HOMEs and a real in-process server.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use axle::bridge::Config as BridgeConfig;
use axle::bridge::project::Env;
use axle::cli::server::ClientEnv;
use axle::client::{
    Api, AxlDir, ClientConfig, DEFAULT_SERVER, Selection, ServerEntry, load_config, read_token,
    read_token_for, resolve_target, save_config, target_for, write_token, write_token_for,
};
use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::AppState;
use axle::store::sqlite::SqliteStore;
use serde_json::{Value, json};

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("axl-servers-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn dir(&self) -> AxlDir {
        AxlDir::new(&self.0)
    }
    /// A plain folder under this HOME (not a git repository: its root is itself).
    fn folder(&self, rel: &str) -> PathBuf {
        let p = self.0.join(rel);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `work` (the unnamed default, from `server_url`) and `home` (named), each with a token.
fn two_servers(home: &TempHome) -> ClientConfig {
    let dir = home.dir();
    let mut cfg = ClientConfig {
        server_url: Some("https://work.example.com".into()),
        host: Some("m".into()),
        ..ClientConfig::default()
    };
    cfg.servers.insert(
        "home".into(),
        ServerEntry {
            url: "http://home.example.com:7420/".into(),
            scope: None,
        },
    );
    save_config(&dir, &cfg).unwrap();
    write_token(&dir, "axl_work").unwrap();
    write_token_for(&dir, "home", "axl_home").unwrap();
    cfg
}

fn axl(home: &TempHome, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_axl"));
    cmd.args(args)
        .env_clear()
        .env("HOME", home.path())
        .current_dir(home.path());
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.output().unwrap()
}

fn bridge_in(home: &TempHome, cwd: &Path) -> BridgeConfig {
    let env = Env::from_pairs([("HOME", home.path().to_str().unwrap())]);
    BridgeConfig::resolve("claude-code", cwd, &env)
}

struct Server {
    state: AppState,
    base: String,
}

async fn server() -> Server {
    let store = Arc::new(
        SqliteStore::from_pool(crate::common::sqlite_pool().await)
            .await
            .unwrap(),
    );
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axle::http::serve(
        listener,
        state.clone(),
        std::future::pending(),
    ));
    Server { state, base }
}

impl Server {
    async fn token(&self) -> String {
        self.state.auth.create("test").await.unwrap().1
    }

    async fn get(&self, token: &str, path: &str, scope: Option<&str>) -> (u16, Value) {
        let mut req = reqwest::Client::new()
            .get(format!("{}{path}", self.base))
            .bearer_auth(token);
        if let Some(s) = scope {
            req = req.header("X-Axl-Scope", s);
        }
        let res = req.send().await.unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }
}

#[test]
fn old_config_still_loads() {
    let home = TempHome::new();
    let dir = home.dir();
    std::fs::create_dir_all(&dir.root).unwrap();
    let old = "server_url = \"https://axle.example.com/\"\nhost = \"m\"\n";
    std::fs::write(dir.config_path(), old).unwrap();
    write_token(&dir, "axl_old").unwrap();

    let cfg = load_config(&dir).unwrap();
    assert_eq!(cfg.server_names(), vec![DEFAULT_SERVER.to_string()]);
    assert_eq!(cfg.current_name(), DEFAULT_SERVER);
    let target = resolve_target(&cfg, &dir, &Selection::default(), None).unwrap();
    assert_eq!(target.server, DEFAULT_SERVER);
    assert_eq!(target.url, "https://axle.example.com");
    assert_eq!(target.token_path, dir.token_path());
    assert_eq!(target.scope, None, "one implicit scope: no header");
    assert_eq!(read_token(None, &dir).unwrap(), "axl_old");

    // The bridge talks to it with no scope header, as before.
    let cwd = home.folder("repo");
    let bridge = bridge_in(&home, &cwd);
    assert_eq!(bridge.server_url, "https://axle.example.com");
    assert_eq!(bridge.token().unwrap(), "axl_old");
    assert!(bridge.client_headers().get("x-axl-scope").is_none());

    // Saving it back adds nothing new.
    save_config(&dir, &cfg).unwrap();
    let text = std::fs::read_to_string(dir.config_path()).unwrap();
    assert!(
        !text.contains("current") && !text.contains("servers"),
        "{text}"
    );
}

#[test]
fn use_switches_bridge_target() {
    let home = TempHome::new();
    two_servers(&home);
    let cwd = home.folder("repo");
    let before = bridge_in(&home, &cwd);
    assert_eq!(before.server_url, "https://work.example.com");
    assert_eq!(before.token().unwrap(), "axl_work");

    let mut out = Vec::new();
    axle::cli::server::use_server(home.path(), "home", &mut out).unwrap();
    assert_eq!(
        load_config(&home.dir()).unwrap().current.as_deref(),
        Some("home")
    );

    let after = bridge_in(&home, &cwd);
    assert_eq!(after.server_url, "http://home.example.com:7420");
    assert_eq!(after.server, "home");
    assert_eq!(after.token().unwrap(), "axl_home");
    // The hooks read the same server and token through the session file.
    let info = after.session_info();
    assert_eq!(info.server.as_deref(), Some("home"));
    assert_eq!(
        read_token_for(None, &home.dir(), info.server_name()).unwrap(),
        "axl_home"
    );

    // A chosen scope reaches the bridge's and the hooks' headers.
    let mut cfg = load_config(&home.dir()).unwrap();
    cfg.set_scope("home", Some("team".into())).unwrap();
    save_config(&home.dir(), &cfg).unwrap();
    let scoped = bridge_in(&home, &cwd);
    assert_eq!(scoped.client_headers()["x-axl-scope"], "team");
    assert_eq!(
        scoped.session_info().client_headers()["x-axl-scope"],
        "team"
    );

    // And back.
    axle::cli::server::use_server(home.path(), "default", &mut out).unwrap();
    assert_eq!(load_config(&home.dir()).unwrap().current, None);
    assert_eq!(bridge_in(&home, &cwd).token().unwrap(), "axl_work");
}

#[test]
fn server_flag_overrides_once() {
    let home = TempHome::new();
    two_servers(&home);

    let plain = axl(&home, &["server", "list"]);
    assert!(plain.status.success(), "{plain:?}");
    let text = String::from_utf8(plain.stdout).unwrap();
    assert!(text.contains("* default"), "{text}");
    assert!(text.contains("  home"), "{text}");

    let flagged = axl(&home, &["--server", "home", "server", "list"]);
    assert!(flagged.status.success(), "{flagged:?}");
    let text = String::from_utf8(flagged.stdout).unwrap();
    assert!(text.contains("* home"), "{text}");
    assert!(text.contains("  default"), "{text}");

    // The flag changed nothing on disk.
    let cfg = load_config(&home.dir()).unwrap();
    assert_eq!(cfg.current, None);
    let again = String::from_utf8(axl(&home, &["server", "list"]).stdout).unwrap();
    assert!(again.contains("* default"), "{again}");

    // The resolver behind every command takes the selection the same way.
    let sel = Selection {
        server: Some("home".into()),
        scope: Some("team".into()),
    };
    let t = resolve_target(&cfg, &home.dir(), &sel, None).unwrap();
    assert_eq!(
        (t.server.as_str(), t.scope.as_deref()),
        ("home", Some("team"))
    );
}

#[test]
fn unknown_server_names_choices() {
    let home = TempHome::new();
    two_servers(&home);

    let out = axl(&home, &["--server", "nope", "server", "list"]);
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("unknown server \"nope\""), "{err}");
    assert!(err.contains("default, home"), "{err}");

    let mut buf = Vec::new();
    let e = axle::cli::server::use_server(home.path(), "nope", &mut buf)
        .unwrap_err()
        .to_string();
    assert!(e.contains("configured: default, home"), "{e}");
    assert_eq!(load_config(&home.dir()).unwrap().current, None);

    // A config whose `current` names a server that is gone fails open to the default.
    let mut cfg = load_config(&home.dir()).unwrap();
    cfg.current = Some("gone".into());
    save_config(&home.dir(), &cfg).unwrap();
    let (t, warning) = axle::client::target_or_default(&home.dir(), None);
    assert_eq!(t.server, DEFAULT_SERVER);
    assert!(warning.unwrap().contains("unknown server \"gone\""));
}

#[tokio::test]
async fn ungranted_scope_is_refused_403() {
    let srv = server().await;
    let token = srv.token().await;
    let (status, body) = srv.get(&token, "/v1/whoami", Some("other")).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"], "scope_not_granted");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("\"other\"") && detail.contains("default"),
        "{detail}"
    );

    // The granted scope, by name, is accepted; MCP is checked the same way.
    let (status, _) = srv.get(&token, "/v1/whoami", Some("default")).await;
    assert_eq!(status, 200);
    let res = reqwest::Client::new()
        .post(format!("{}/mcp", srv.base))
        .bearer_auth(&token)
        .header("X-Axl-Scope", "other")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 403);

    // A bad token is still a 401, before any scope check.
    let (status, _) = srv.get("axl_nope", "/v1/whoami", Some("other")).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn single_grant_needs_no_header() {
    let srv = server().await;
    let token = srv.token().await;
    let (status, body) = srv.get(&token, "/v1/whoami", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["label"], "test");
}

#[tokio::test]
async fn repo_binding_wins_over_current() {
    let srv = server().await;
    let home = TempHome::new();
    let dir = home.dir();
    two_servers(&home);
    let mut cfg = load_config(&dir).unwrap();
    cfg.server_url = Some(srv.base.clone());
    save_config(&dir, &cfg).unwrap();
    write_token(&dir, &srv.token().await).unwrap();

    // Bind a repository to the default server's scope while default is current.
    let repo = home.folder("bound");
    let mut out = Vec::new();
    axle::cli::server::scope_bind(
        home.path(),
        &ClientEnv::default(),
        &repo,
        "default",
        &mut out,
    )
    .await
    .unwrap();
    let projects = axle::client::load_local_projects(&dir).unwrap();
    let binding = &projects.repos[repo.to_str().unwrap()];
    assert_eq!(
        (binding.server.as_str(), binding.scope.as_str()),
        ("default", "default")
    );

    // An ungranted scope is refused with the choices, and nothing is written.
    let e =
        axle::cli::server::scope_bind(home.path(), &ClientEnv::default(), &repo, "other", &mut out)
            .await
            .unwrap_err()
            .to_string();
    assert!(e.contains("granted: default"), "{e}");

    axle::cli::server::use_server(home.path(), "home", &mut out).unwrap();

    // Inside the repository (and below), the binding wins over `current`.
    let sub = home.folder("bound/src/deep");
    for cwd in [&repo, &sub] {
        let t = target_for(&dir, Some(cwd)).unwrap();
        assert_eq!(t.server, DEFAULT_SERVER);
        assert_eq!(t.scope.as_deref(), Some("default"));
        let b = bridge_in(&home, cwd);
        assert_eq!(b.server_url, srv.base);
        assert_eq!(b.client_headers()["x-axl-scope"], "default");
    }
    // Elsewhere, `current` decides.
    let other = home.folder("elsewhere");
    let t = target_for(&dir, Some(&other)).unwrap();
    assert_eq!(t.server, "home");
    assert_eq!(t.scope, None);

    // `--scope` still wins over the binding.
    let cfg = load_config(&dir).unwrap();
    let sel = Selection {
        server: None,
        scope: Some("x".into()),
    };
    let binding = axle::client::binding_for(&dir, &sub);
    let t = resolve_target(&cfg, &dir, &sel, binding.as_ref()).unwrap();
    assert_eq!(t.scope.as_deref(), Some("x"));

    // The bound repository's sessions are accepted by the server with their header.
    let b = bridge_in(&home, &sub);
    let res = reqwest::Client::builder()
        .default_headers(b.client_headers())
        .build()
        .unwrap()
        .get(format!("{}/v1/whoami", srv.base))
        .bearer_auth(b.token().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
}

#[tokio::test]
async fn scopes_route_lists_grants() {
    let srv = server().await;
    let token = srv.token().await;
    let (status, body) = srv.get(&token, "/v1/scopes", None).await;
    assert_eq!(status, 200, "{body}");
    // The server's one scope, by name and its UUID.
    let scopes = body["scopes"].as_array().unwrap();
    assert_eq!(scopes.len(), 1, "{body}");
    assert_eq!(scopes[0]["name"], "default");
    let id = scopes[0]["id"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(id).is_ok(), "{body}");
    // The id names it in `X-Axl-Scope` as well as the name.
    let (status, _) = srv.get(&token, "/v1/whoami", Some(id)).await;
    assert_eq!(status, 200);
    let (status, _) = srv.get("axl_nope", "/v1/scopes", None).await;
    assert_eq!(status, 401);

    let scopes = Api::new(&srv.base).scopes(&token).await.unwrap();
    assert_eq!(scopes.len(), 1);
    assert_eq!(scopes[0].name, "default");

    // `axl scope list` and `axl scope use` on the server's one scope.
    let home = TempHome::new();
    let dir = home.dir();
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some(srv.base.clone()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, &token).unwrap();
    let mut out = Vec::new();
    axle::cli::server::scope_list(home.path(), &ClientEnv::default(), &mut out)
        .await
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("* default"), "{text}");

    let mut out = Vec::new();
    axle::cli::server::scope_use(home.path(), &ClientEnv::default(), "default", &mut out)
        .await
        .unwrap();
    assert_eq!(load_config(&dir).unwrap().scope.as_deref(), Some("default"));
    let e = axle::cli::server::scope_use(home.path(), &ClientEnv::default(), "other", &mut out)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("granted: default"), "{e}");
}

/// `--scope` reaches ordinary commands' requests: `axl --scope other status` is refused by
/// the server, and the same status without it is not.
#[tokio::test(flavor = "multi_thread")]
async fn scope_flag_reaches_status() {
    let srv = server().await;
    let home = TempHome::new();
    let dir = home.dir();
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some(srv.base.clone()),
            host: Some("m".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, &srv.token().await).unwrap();
    let run = |args: &'static [&'static str]| {
        let home = home.path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_axl"));
            cmd.args(args)
                .env_clear()
                .env("HOME", &home)
                .current_dir(&home);
            if let Some(path) = std::env::var_os("PATH") {
                cmd.env("PATH", path);
            }
            let out = cmd.output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr)
        })
    };
    let refused = run(&["--scope", "other", "status"]).await.unwrap();
    assert!(refused.contains("scope_not_granted"), "{refused}");
    let fine = run(&["status"]).await.unwrap();
    assert!(!fine.contains("scope_not_granted"), "{fine}");
    let named = run(&["--scope", "default", "status"]).await.unwrap();
    assert!(!named.contains("scope_not_granted"), "{named}");
}

/// `axl scope` honours `AXL_SERVER_URL` like every other command, with the selected
/// server's own token.
#[tokio::test]
async fn scope_commands_follow_server_url_override() {
    let srv = server().await;
    let home = TempHome::new();
    let dir = home.dir();
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some("http://127.0.0.1:9".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, &srv.token().await).unwrap();
    let env = ClientEnv {
        server_url: Some(format!("{}/", srv.base)),
        token: None,
    };
    let mut out = Vec::new();
    axle::cli::server::scope_list(home.path(), &env, &mut out)
        .await
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains(&srv.base) && text.contains("* default"),
        "{text}"
    );
    let mut out = Vec::new();
    axle::cli::server::scope_use(home.path(), &env, "default", &mut out)
        .await
        .unwrap();
    assert_eq!(load_config(&dir).unwrap().scope.as_deref(), Some("default"));

    // Without the override the configured (dead) URL is used.
    let err = axle::cli::server::scope_list(home.path(), &ClientEnv::default(), &mut Vec::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("127.0.0.1:9"), "{err}");
}

/// Each request's URL and its `X-Axl-Session` header.
type Seen = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

/// A fake `/v1/session` that records the request's URL and `X-Axl-Session` header; like a
/// server from before the header when `old`, it answers axum's 400 without `?session=`.
async fn fake_session_read(old: bool, seen: Seen) -> String {
    use axum::response::IntoResponse;
    let app = axum::Router::new().route(
        "/v1/session",
        axum::routing::get(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
                let header = headers
                    .get("x-axl-session")
                    .map(|v| v.to_str().unwrap().to_string());
                seen.lock().unwrap().push((uri.to_string(), header.clone()));
                if old && !uri.query().unwrap_or("").contains("session=") {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        "Failed to deserialize query string: missing field `session`",
                    )
                        .into_response();
                }
                axum::Json(json!({
                    "session_id": header,
                    "wake_channel": "none",
                    "turn_state": "busy",
                }))
                .into_response()
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(
        listener, app,
    )));
    base
}

#[tokio::test]
async fn session_state_names_the_session_in_the_header_never_the_url() {
    let seen: Seen = Arc::default();
    let base = fake_session_read(false, Arc::clone(&seen)).await;
    let session = axle::domain::SessionId::new();
    let state = Api::new(&base).session_state("tok", session).await.unwrap();
    assert_eq!(state.turn_state, axle::domain::TurnState::Busy);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![("/v1/session".to_string(), Some(session.to_string()))]
    );
}

#[tokio::test]
async fn session_state_against_a_server_from_before_the_header_says_so() {
    let seen: Seen = Arc::default();
    let base = fake_session_read(true, Arc::clone(&seen)).await;
    let session = axle::domain::SessionId::new();
    let err = Api::new(&base)
        .session_state("tok", session)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(axle::bridge::receiver::SERVER_LACKS_SESSION_HEADER),
        "{err}"
    );
    assert!(!err.contains(&session.to_string()), "{err}");
    // No retry with the session in the URL.
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(!seen[0].0.contains("session="), "{seen:?}");
}
