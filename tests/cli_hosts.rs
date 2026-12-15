//! Machine names on the client: the one resolver, the name `axl login` picks and asks for,
//! a clash at login, and `axl host rename` end to end, against a real in-process server and
//! a temp HOME.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axle::bridge::{is_generic_host, sanitize_label, short_hostname};
use axle::cli::LoginHooks;
use axle::cli::host::{HostEnv, HostHooks, RenameArgs, rename};
use axle::cli::install::Prompt;
use axle::cli::login::{LoginArgs, login_with_prompt, suggested_host};
use axle::client::{
    AxlDir, ClientConfig, ClientError, HostSource, load_config, resolve_host, save_config,
    write_token,
};
use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::domain::SessionId;
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::store::sqlite::SqliteStore;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

const SECRET: &str = "test-secret-0123456789";

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("axle-hosts-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn dir(&self) -> AxlDir {
        AxlDir::new(&self.0)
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
}

async fn server() -> Server {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    let store = Arc::new(SqliteStore::from_pool(pool).await.unwrap());
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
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

/// Another machine with a live session as `host`.
async fn other_machine(srv: &Server, host: &str) {
    let (token, _) = srv.state.auth.create("other").await.unwrap();
    IdentityService::resolve(
        &*srv.state.store,
        &*srv.state.clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            folder: None,
            host: host.into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
        },
    )
    .await
    .unwrap();
}

/// Scripted answers to `ask`, recording the questions.
struct Answers {
    replies: Mutex<Vec<String>>,
    asked: Mutex<Vec<String>>,
}

impl Answers {
    fn new(replies: &[&str]) -> Self {
        Self {
            replies: Mutex::new(replies.iter().rev().map(|s| s.to_string()).collect()),
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl Prompt for Answers {
    fn choose(&self, question: &str, _: &[&str]) -> io::Result<usize> {
        panic!("unexpected choice: {question}")
    }
    fn ask(&self, question: &str) -> io::Result<String> {
        self.asked.lock().unwrap().push(question.to_string());
        Ok(self.replies.lock().unwrap().pop().expect("an answer"))
    }
}

fn code_args(srv: &Server, code: String) -> LoginArgs {
    LoginArgs {
        url: Some(srv.base.clone()),
        code: Some(code),
        no_browser: true,
        ..LoginArgs::default()
    }
}

#[test]
fn resolver_prefers_env_then_config_then_system() {
    let home = TempHome::new();
    let dir = home.dir();
    let system = sanitize_label(&short_hostname());
    assert_eq!(
        resolve_host(None, Some(&dir)),
        (system.clone(), HostSource::System)
    );
    assert_eq!(resolve_host(None, None), (system, HostSource::System));
    save_config(
        &dir,
        &ClientConfig {
            host: Some("office mac".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        resolve_host(None, Some(&dir)),
        ("office-mac".to_string(), HostSource::Config)
    );
    assert_eq!(
        resolve_host(Some("  "), Some(&dir)).1,
        HostSource::Config,
        "a blank AXL_HOST is unset"
    );
    assert_eq!(
        resolve_host(Some("ci-runner"), Some(&dir)),
        ("ci-runner".to_string(), HostSource::Env)
    );
}

#[test]
fn an_existing_install_keeps_its_system_name() {
    let home = TempHome::new();
    let dir = home.dir();
    // A token and no `host`: an install from before machine names.
    write_token(&dir, "axl_old").unwrap();
    assert_eq!(
        suggested_host(&dir, None),
        sanitize_label(&short_hostname())
    );
    assert_eq!(suggested_host(&dir, Some("pinned")), "pinned");
}

#[test]
fn generic_names_are_recognised() {
    for h in [
        "Mac",
        "mac",
        "MacBook-Pro",
        "MacBook-Pro-2",
        "iMac",
        "localhost",
    ] {
        assert!(is_generic_host(h), "{h}");
    }
    for h in ["MacMini", "office-mac", "build-01", "Mac-2x"] {
        assert!(!is_generic_host(h), "{h}");
    }
}

#[tokio::test]
async fn login_with_host_saves_it() {
    let srv = server().await;
    let home = TempHome::new();
    let issued = srv.state.enroll.issue_code("laptop").await.unwrap();
    let out = login_with_prompt(
        home.path(),
        LoginArgs {
            host: Some("office-mac".into()),
            ..code_args(&srv, issued.code)
        },
        &mut Vec::new(),
        LoginHooks::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.host, "office-mac");
    assert_eq!(
        load_config(&home.dir()).unwrap().host.as_deref(),
        Some("office-mac")
    );
}

#[tokio::test]
async fn login_asks_again_when_another_machine_has_the_name() {
    let srv = server().await;
    other_machine(&srv, "Mac").await;
    let home = TempHome::new();
    let issued = srv.state.enroll.issue_code("second mac").await.unwrap();
    // First the suggested name is edited to "Mac" (taken), then "MacMini".
    let prompt = Answers::new(&["Mac", "MacMini"]);
    let mut out = Vec::new();
    let done = login_with_prompt(
        home.path(),
        code_args(&srv, issued.code),
        &mut out,
        LoginHooks::default(),
        Some(&prompt),
    )
    .await
    .unwrap();
    assert_eq!(done.host, "MacMini");
    let asked = prompt.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].starts_with("Name this machine ["), "{asked:?}");
    assert!(
        asked[1].starts_with("Another name for this machine"),
        "{asked:?}"
    );
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("already uses the host name Mac"), "{out}");
    assert_eq!(
        load_config(&home.dir()).unwrap().host.as_deref(),
        Some("MacMini")
    );
}

#[tokio::test]
async fn login_without_a_terminal_fails_on_a_taken_name() {
    let srv = server().await;
    other_machine(&srv, "Mac").await;
    let home = TempHome::new();
    let issued = srv.state.enroll.issue_code("ci").await.unwrap();
    let err = login_with_prompt(
        home.path(),
        LoginArgs {
            host: Some("Mac".into()),
            ..code_args(&srv, issued.code)
        },
        &mut Vec::new(),
        LoginHooks::default(),
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ClientError::Usage(_)), "{err:?}");
    assert!(err.to_string().contains("--host"), "{err}");
    assert!(!home.dir().token_path().exists(), "no token on a refusal");
}

struct SecretHooks;

impl HostHooks for SecretHooks {
    fn admin_secret(&self) -> Option<String> {
        Some(SECRET.into())
    }
    fn approve(&self, _: &str, _: &str, _: bool) {
        panic!("the secret needs no approval")
    }
}

/// Records the code the owner would type, and polls fast.
#[derive(Default)]
struct GrantHooks {
    code: Arc<Mutex<Option<String>>>,
}

impl HostHooks for GrantHooks {
    fn admin_secret(&self) -> Option<String> {
        None
    }
    fn approve(&self, verify_url: &str, user_code: &str, _: bool) {
        assert!(verify_url.ends_with("/ui/move-grant"), "{verify_url}");
        *self.code.lock().unwrap() = Some(user_code.to_string());
    }
    fn poll_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(20))
    }
}

#[tokio::test]
async fn host_rename_folds_this_machines_agents_and_saves_the_name() {
    let srv = server().await;
    let home = TempHome::new();
    let issued = srv.state.enroll.issue_code("laptop").await.unwrap();
    login_with_prompt(
        home.path(),
        LoginArgs {
            host: Some("Mac".into()),
            ..code_args(&srv, issued.code)
        },
        &mut Vec::new(),
        LoginHooks::default(),
        None,
    )
    .await
    .unwrap();
    // A session of this machine, as its bridge would register it.
    let plaintext = std::fs::read_to_string(home.dir().token_path()).unwrap();
    let token = srv
        .state
        .auth
        .verify(plaintext.trim(), srv.state.clock.now())
        .await
        .unwrap()
        .unwrap();
    let me = IdentityService::resolve(
        &*srv.state.store,
        &*srv.state.clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            folder: None,
            host: "Mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
        },
    )
    .await
    .unwrap();

    // A name another machine uses is refused, and nothing changes locally.
    other_machine(&srv, "build-01").await;
    let mut out = Vec::new();
    let err = rename(
        &mut HostEnv {
            home: home.path().to_path_buf(),
            out: &mut out,
            err: &mut io::sink(),
            hooks: &SecretHooks,
        },
        RenameArgs {
            name: "build-01".into(),
            no_browser: true,
            reclaim: false,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ClientError::HostTaken(_)), "{err:?}");
    assert_eq!(
        load_config(&home.dir()).unwrap().host.as_deref(),
        Some("Mac")
    );

    let mut out = Vec::new();
    let done = rename(
        &mut HostEnv {
            home: home.path().to_path_buf(),
            out: &mut out,
            err: &mut io::sink(),
            hooks: &SecretHooks,
        },
        RenameArgs {
            name: "MacMini".into(),
            no_browser: true,
            reclaim: false,
        },
    )
    .await
    .unwrap();
    assert_eq!((done.from.as_str(), done.to.as_str()), ("Mac", "MacMini"));
    assert_eq!(done.agents, Some(1));
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains("Restart Claude Code, Codex and OpenCode"),
        "{out}"
    );
    assert!(!out.contains(plaintext.trim()), "token leaked");
    assert_eq!(
        load_config(&home.dir()).unwrap().host.as_deref(),
        Some("MacMini")
    );
    let agent = srv
        .state
        .store
        .get_agent(me.agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agent.host, "MacMini");
}

#[tokio::test]
async fn host_rename_with_the_browser_grant() {
    let srv = server().await;
    let home = TempHome::new();
    let issued = srv.state.enroll.issue_code("laptop").await.unwrap();
    login_with_prompt(
        home.path(),
        LoginArgs {
            host: Some("Mac".into()),
            ..code_args(&srv, issued.code)
        },
        &mut Vec::new(),
        LoginHooks::default(),
        None,
    )
    .await
    .unwrap();
    let state = srv.state.clone();
    let hooks = GrantHooks::default();
    let seen = hooks.code.clone();
    // The owner approves the request in the UI's place once it shows up.
    let approver = tokio::spawn(async move {
        loop {
            let code = seen.lock().unwrap().clone();
            if let Some(code) = code {
                let card = state
                    .admin_grants
                    .lookup(&code, state.clock.now())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(card.purpose, axle::http::admin::GrantPurpose::HostRename);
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
    let done = rename(
        &mut HostEnv {
            home: home.path().to_path_buf(),
            out: &mut out,
            err: &mut err,
            hooks: &hooks,
        },
        RenameArgs {
            name: "MacMini".into(),
            no_browser: true,
            reclaim: false,
        },
    )
    .await
    .unwrap();
    approver.await.unwrap();
    assert_eq!(done.to, "MacMini");
    // The approval instructions are a prompt for the person: stderr, never stdout.
    let err = String::from_utf8(err).unwrap();
    assert!(err.contains("Approve this rename as the owner"), "{err}");
    let out = String::from_utf8(out).unwrap();
    assert!(!out.contains("Approve this rename"), "{out}");
}

#[tokio::test]
async fn host_rename_reclaim_takes_back_a_renamed_away_name() {
    let srv = server().await;
    let home = TempHome::new();
    // Another machine was "Mac" and was renamed to "MBP", which reserves "Mac".
    let (old, _) = srv.state.auth.create("old").await.unwrap();
    IdentityService::resolve(
        &*srv.state.store,
        &*srv.state.clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            folder: None,
            host: "Mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: old,
        },
    )
    .await
    .unwrap();
    srv.state.hosts.rename(old, "MBP").await.unwrap();
    let issued = srv.state.enroll.issue_code("laptop").await.unwrap();
    login_with_prompt(
        home.path(),
        LoginArgs {
            host: Some("Studio".into()),
            ..code_args(&srv, issued.code)
        },
        &mut Vec::new(),
        LoginHooks::default(),
        None,
    )
    .await
    .unwrap();
    let env = |out, err| HostEnv {
        home: home.path().to_path_buf(),
        out,
        err,
        hooks: &SecretHooks,
    };

    let (mut out, mut sink) = (Vec::new(), io::sink());
    let err = rename(
        &mut env(&mut out, &mut sink),
        RenameArgs {
            name: "Mac".into(),
            no_browser: true,
            reclaim: false,
        },
    )
    .await
    .unwrap_err();
    let ClientError::HostTaken(why) = err else {
        panic!("{err:?}");
    };
    assert!(why.contains("axl host rename Mac --reclaim"), "{why}");

    let (mut out, mut sink) = (Vec::new(), io::sink());
    let done = rename(
        &mut env(&mut out, &mut sink),
        RenameArgs {
            name: "Mac".into(),
            no_browser: true,
            reclaim: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(done.to, "Mac");
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains("Released Mac from the machine renamed to MBP"),
        "{out}"
    );
    assert_eq!(
        load_config(&home.dir()).unwrap().host.as_deref(),
        Some("Mac")
    );
}

#[tokio::test]
async fn host_rename_without_a_token_only_saves_the_name() {
    let home = TempHome::new();
    let mut out = Vec::new();
    let done = rename(
        &mut HostEnv {
            home: home.path().to_path_buf(),
            out: &mut out,
            err: &mut io::sink(),
            hooks: &SecretHooks,
        },
        RenameArgs {
            name: "office mac".into(),
            no_browser: true,
            reclaim: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(done.to, "office-mac");
    assert_eq!(done.agents, None);
    assert_eq!(
        load_config(&home.dir()).unwrap().host.as_deref(),
        Some("office-mac")
    );
}

#[test]
fn the_bridge_uses_the_same_resolver() {
    use axle::bridge::Config;
    use axle::bridge::project::Env;
    let home = TempHome::new();
    save_config(
        &home.dir(),
        &ClientConfig {
            host: Some("MacMini".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    let home_str = home.path().to_str().unwrap().to_string();
    let cfg = Config::resolve(
        "claude-code",
        home.path(),
        &Env::from_pairs([("HOME", home_str.as_str())]),
    );
    assert_eq!(cfg.host, "MacMini");
    let cfg = Config::resolve(
        "claude-code",
        home.path(),
        &Env::from_pairs([("HOME", home_str.as_str()), ("AXL_HOST", "ci 7")]),
    );
    assert_eq!(cfg.host, "ci-7");
}
