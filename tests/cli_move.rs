//! `axl move --from … --to … --yes` against two in-process servers on loopback ports, with a
//! temp home directory (never `~/.axl`).

use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axle::cli::Prompt;
use axle::cli::move_cmd::{MoveArgs, MoveEnv, MoveHooks, Role, run_move};
use axle::client::{AxlDir, ClientConfig, ClientError, load_config, save_config, write_token};
use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::AppState;
use axle::store::sqlite::SqliteStore;
use time::macros::datetime;

const SECRET: &str = "test-secret-0123456789";

struct Server {
    state: AppState,
    url: String,
    port: u16,
    _db: TempPath,
}

struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn server() -> Server {
    let path = std::env::temp_dir().join(format!("axle-move-{}.db", uuid::Uuid::now_v7()));
    let url = format!("sqlite://{}", path.display());
    let store = Arc::new(SqliteStore::connect(&url).await.unwrap());
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some(url.clone()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let serving = state.clone();
    tokio::spawn(async move { axle::http::serve(listener, serving, std::future::pending()).await });
    Server {
        state,
        url: format!("http://127.0.0.1:{port}"),
        port,
        _db: TempPath(path),
    }
}

fn home() -> TempPath {
    let p = std::env::temp_dir().join(format!("axle-move-home-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&p).unwrap();
    TempPath(p)
}

struct NoPrompt;

impl Prompt for NoPrompt {
    fn choose(&self, _: &str, _: &[&str]) -> std::io::Result<usize> {
        panic!("--yes must not ask")
    }
    fn ask(&self, _: &str) -> std::io::Result<String> {
        panic!("--yes must not ask")
    }
}

/// Secrets for the roles listed; the other side goes through the owner grant, approved here
/// as soon as the CLI shows the code.
struct Hooks {
    secret_for: Vec<Role>,
    approver: Option<AppState>,
    stopped: AtomicBool,
}

impl MoveHooks for Hooks {
    fn secret(&self, role: Role) -> Option<String> {
        self.secret_for.contains(&role).then(|| SECRET.to_string())
    }
    fn approve(&self, verify_url: &str, user_code: &str, _no_browser: bool) {
        assert!(verify_url.ends_with("/ui/move-grant"), "{verify_url}");
        let state = self.approver.as_ref().expect("no grant expected");
        let now = time::OffsetDateTime::now_utc();
        let card = state.admin_grants.lookup(user_code, now).expect("pending");
        assert!(state.admin_grants.decide(card.id, true, now));
    }
    fn poll_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(10))
    }
    fn ensure_local_service(&self, _url: &str) -> Result<(), ClientError> {
        Err(ClientError::Usage("no service in tests".into()))
    }
    fn stop_local_service(&self) -> Result<(), ClientError> {
        self.stopped.store(true, Ordering::SeqCst);
        Ok(())
    }
}

async fn seed(state: &AppState) -> String {
    let (_, token) = state.auth.create("mac").await.unwrap();
    state
        .store
        .upsert_project("github.com/acme/web", "Web", datetime!(2026-11-27 9:00 UTC))
        .await
        .unwrap();
    token
}

fn args(from: &str, to: &str) -> MoveArgs {
    MoveArgs {
        from: Some(from.to_string()),
        to: Some(to.to_string()),
        yes: true,
        stop_source: false,
        no_browser: true,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn moves_server_to_server_and_repoints_this_machine() {
    let (src, dst) = (server().await, server().await);
    let token = seed(&src.state).await;
    let home = home();
    let dir = AxlDir::new(&home.0);
    save_config(
        &dir,
        &ClientConfig {
            host: None,
            server_url: Some(src.url.clone()),
            port: None,
            usage: None,
        },
    )
    .unwrap();
    write_token(&dir, &token).unwrap();

    let hooks = Hooks {
        secret_for: vec![Role::Source, Role::Target],
        approver: None,
        stopped: AtomicBool::new(false),
    };
    let mut out = Vec::new();
    let report = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        run_move(&mut env, args(&src.url, &dst.url)).await.unwrap()
    };
    let text = String::from_utf8(out).unwrap();
    assert_eq!(report.imported["projects"], 1);
    assert_eq!(report.imported["tokens"], 1);
    assert_eq!(report.repoint.as_deref(), Some(dst.url.as_str()));
    assert!(!report.stopped_source);
    assert!(text.contains("Token hashes move too"), "{text}");
    assert!(text.contains("they match the source's"), "{text}");
    assert!(text.contains("untouched and kept as a rollback"), "{text}");

    // The target holds the data; the source still does too.
    assert_eq!(dst.state.store.list_projects().await.unwrap().len(), 1);
    assert_eq!(src.state.store.list_projects().await.unwrap().len(), 1);
    // This machine points at the target and its token works there.
    assert_eq!(
        load_config(&dir).unwrap().server_url.as_deref(),
        Some(dst.url.as_str())
    );
    let who = axle::client::Api::new(&dst.url).whoami(&token).await;
    assert!(who.is_ok(), "{who:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn moves_from_local_with_an_owner_grant_and_stops_it() {
    let (src, dst) = (server().await, server().await);
    seed(&src.state).await;
    let home = home();
    let dir = AxlDir::new(&home.0);
    // "local" is this machine's service on its configured port.
    save_config(
        &dir,
        &ClientConfig {
            host: None,
            server_url: None,
            port: Some(src.port),
            usage: None,
        },
    )
    .unwrap();
    let hooks = Hooks {
        secret_for: vec![Role::Target],
        approver: Some(src.state.clone()),
        stopped: AtomicBool::new(false),
    };
    let mut out = Vec::new();
    let report = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        let mut a = args("local", &dst.url);
        a.stop_source = true;
        run_move(&mut env, a).await.unwrap()
    };
    let text = String::from_utf8(out).unwrap();
    assert_eq!(report.source, src.url);
    assert!(text.contains("enter the code"), "{text}");
    assert!(report.stopped_source);
    assert!(hooks.stopped.load(Ordering::SeqCst));
    assert_eq!(dst.state.store.list_projects().await.unwrap().len(), 1);
}

/// The target writes rows of its own as soon as the import commits (as its wake ticker
/// does): the move still succeeds and reports what it moved, because the counts were
/// verified before COMMIT, not re-counted on the live target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn target_writes_after_commit_do_not_fail_the_move() {
    let (src, dst) = (server().await, server().await);
    seed(&src.state).await;
    let store = dst.state.store.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let ticker = tokio::spawn(async move {
        let mut written = 0u32;
        while !stopping.load(Ordering::SeqCst) {
            let counts = store.archive_counts().await.unwrap();
            if counts["projects"] > 0 {
                written += 1;
                store
                    .upsert_project(
                        &format!("github.com/acme/ticker-{written}"),
                        "Ticker",
                        datetime!(2026-11-27 9:00 UTC),
                    )
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        written
    });
    let home = home();
    let hooks = Hooks {
        secret_for: vec![Role::Source, Role::Target],
        approver: None,
        stopped: AtomicBool::new(false),
    };
    let mut out = Vec::new();
    let result = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        run_move(&mut env, args(&src.url, &dst.url)).await
    };
    stop.store(true, Ordering::SeqCst);
    let written = ticker.await.unwrap();
    let report = result.unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out)));
    assert_eq!(report.imported["projects"], 1);
    assert_eq!(report.imported["tokens"], 1);
    assert!(
        written > 0,
        "the ticker never wrote, so the test proves nothing"
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Copied 2 records"), "{text}");
    assert!(
        text.contains("verified its counts before committing"),
        "{text}"
    );
    assert_eq!(
        dst.state.store.list_projects().await.unwrap().len() as u32,
        1 + written
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_a_non_empty_target_and_changes_nothing() {
    let (src, dst) = (server().await, server().await);
    seed(&src.state).await;
    dst.state
        .store
        .upsert_project(
            "github.com/acme/other",
            "Other",
            datetime!(2026-11-27 9:00 UTC),
        )
        .await
        .unwrap();
    let home = home();
    let hooks = Hooks {
        secret_for: vec![Role::Source, Role::Target],
        approver: None,
        stopped: AtomicBool::new(false),
    };
    let mut out = Vec::new();
    let err = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        run_move(&mut env, args(&src.url, &dst.url))
            .await
            .unwrap_err()
    };
    let msg = err.to_string();
    assert!(msg.contains("already holds 1 projects"), "{msg}");
    assert!(msg.contains(&dst.url), "{msg}");
    assert_eq!(dst.state.store.list_projects().await.unwrap().len(), 1);
    assert!(
        load_config(&AxlDir::new(&home.0))
            .unwrap()
            .server_url
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn version_check_is_against_the_moves_servers() {
    // A server that answers everything 200 but needs a much newer client.
    let strict = {
        let app = axum::Router::new().fallback(|| async {
            (
                [
                    ("x-axl-server-version", "999.0.0"),
                    ("x-axl-min-client", "999.0.0"),
                ],
                "ok",
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, app).into_future());
        url
    };

    // As the target, it stops the move before any owner approval, naming axl upgrade.
    let src = server().await;
    let home_dir = home();
    let hooks = Hooks {
        secret_for: vec![Role::Source, Role::Target],
        approver: None,
        stopped: AtomicBool::new(false),
    };
    let mut out = Vec::new();
    let err = {
        let mut env = MoveEnv {
            home: home_dir.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        run_move(&mut env, args(&src.url, &strict))
            .await
            .unwrap_err()
    };
    assert!(matches!(err, ClientError::TooOld(_)), "{err:?}");
    assert!(err.to_string().contains("axl upgrade"), "{err}");

    // As the configured server only, it does not stop `axl move --from local`: the binary
    // gets as far as the (unreachable) local source.
    let home_dir = home();
    let dir = AxlDir::new(&home_dir.0);
    save_config(
        &dir,
        &ClientConfig {
            host: None,
            server_url: Some(strict.clone()),
            port: Some(9),
            usage: None,
        },
    )
    .unwrap();
    let h = home_dir.0.clone();
    let s = strict.clone();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_axl"))
            .args([
                "move",
                "--from",
                "local",
                "--to",
                "http://127.0.0.1:1",
                "--yes",
            ])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &h)
            .env("AXL_SERVER_URL", &s)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("cannot reach the source"), "{stderr}");
    assert!(!stderr.contains("axl upgrade"), "{stderr}");
}

#[tokio::test]
async fn asks_for_yes_when_not_interactive() {
    let home = home();
    let hooks = Hooks {
        secret_for: vec![],
        approver: None,
        stopped: AtomicBool::new(false),
    };
    let mut out = Vec::new();
    let mut env = MoveEnv {
        home: home.0.clone(),
        interactive: false,
        prompt: &NoPrompt,
        out: &mut out,
        hooks: &hooks,
    };
    let mut a = args("http://127.0.0.1:1", "http://127.0.0.1:2");
    a.yes = false;
    let err = run_move(&mut env, a).await.unwrap_err();
    assert!(err.to_string().contains("--yes"), "{err}");
    let mut same = args("http://127.0.0.1:1", "http://127.0.0.1:1/");
    same.yes = true;
    let err = run_move(&mut env, same).await.unwrap_err();
    assert!(err.to_string().contains("both"), "{err}");
}
