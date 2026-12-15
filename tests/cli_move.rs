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
    db_url: String,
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
        db_url: url,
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

#[async_trait::async_trait]
impl MoveHooks for Hooks {
    fn secret(&self, role: Role) -> Option<String> {
        self.secret_for.contains(&role).then(|| SECRET.to_string())
    }
    fn approve(&self, verify_url: &str, user_code: &str, _no_browser: bool) {
        assert!(verify_url.ends_with("/ui/move-grant"), "{verify_url}");
        let state = self.approver.as_ref().expect("no grant expected");
        let (state, user_code) = (state.clone(), user_code.to_string());
        // The CLI keeps polling, so approving on a task shortly after is enough.
        tokio::spawn(async move {
            let now = time::OffsetDateTime::now_utc();
            let card = state.admin_grants.lookup(&user_code, now).await.unwrap();
            let card = card.expect("pending");
            assert!(state.admin_grants.decide(card.id, true, now).await.unwrap());
        });
    }
    fn poll_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(10))
    }
    fn ensure_local_service(&self, _url: &str) -> Result<(), ClientError> {
        Err(ClientError::Usage("no service in tests".into()))
    }
    fn local_service_state(&self) -> Result<axle::daemon::ServiceState, ClientError> {
        Err(ClientError::Usage("no managed service in tests".into()))
    }
    fn restart_local_service(&self) -> Result<(), ClientError> {
        Err(ClientError::Usage("no managed service in tests".into()))
    }
    fn stop_local_service(&self) -> Result<(), ClientError> {
        self.stopped.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct StaleHooks {
    base: Hooks,
    versions: std::sync::atomic::AtomicUsize,
    events: std::sync::Mutex<Vec<&'static str>>,
}

#[async_trait::async_trait]
impl MoveHooks for StaleHooks {
    fn secret(&self, role: Role) -> Option<String> {
        self.base.secret(role)
    }
    fn approve(&self, url: &str, code: &str, no_browser: bool) {
        self.events.lock().unwrap().push("approve");
        self.base.approve(url, code, no_browser)
    }
    fn poll_interval(&self) -> Option<Duration> {
        self.base.poll_interval()
    }
    async fn readyz_server_version(&self, _url: &str) -> Result<Option<String>, ClientError> {
        let check = self.versions.fetch_add(1, Ordering::SeqCst);
        self.events.lock().unwrap().push("version");
        Ok(Some(
            if check == 0 {
                "0.0.1"
            } else {
                axle::version::VERSION
            }
            .into(),
        ))
    }
    fn local_service_state(&self) -> Result<axle::daemon::ServiceState, ClientError> {
        Ok(axle::daemon::ServiceState::Running)
    }
    fn restart_local_service(&self) -> Result<(), ClientError> {
        self.events.lock().unwrap().push("restart");
        Ok(())
    }
    fn ensure_local_service(&self, url: &str) -> Result<(), ClientError> {
        self.base.ensure_local_service(url)
    }
    fn stop_local_service(&self) -> Result<(), ClientError> {
        self.base.stop_local_service()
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
        merge: false,
        dry_run: false,
    }
}

/// Answers questions in order, and records them.
struct Script {
    answers: std::sync::Mutex<Vec<&'static str>>,
    asked: std::sync::Mutex<Vec<String>>,
}

impl Script {
    fn new(answers: &[&'static str]) -> Self {
        Self {
            answers: std::sync::Mutex::new(answers.iter().rev().copied().collect()),
            asked: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl Prompt for Script {
    fn choose(&self, q: &str, _: &[&str]) -> std::io::Result<usize> {
        panic!("no choice expected: {q}")
    }
    fn ask(&self, q: &str) -> std::io::Result<String> {
        self.asked.lock().unwrap().push(q.to_string());
        let a = self.answers.lock().unwrap().pop();
        Ok(a.unwrap_or_else(|| panic!("unexpected question: {q}"))
            .to_string())
    }
}

/// A target that already holds the source's project (same key) and one of its own, plus
/// a setting; the source has its token, the project, a task in it and a newer setting.
async fn overlapping(src: &Server, dst: &Server) -> String {
    let token = seed(&src.state).await;
    let at = datetime!(2026-11-27 9:00 UTC);
    let project = src.state.store.list_projects().await.unwrap()[0].id;
    let raw = sqlx::SqlitePool::connect(&src.db_url).await.unwrap();
    // Raw rows name their scope: the source database's one.
    sqlx::query(
        "INSERT INTO tasks (scope_id, id, project_id, title, status, created_at, updated_at, \
         request_depth, request_chain) VALUES ((SELECT id FROM scopes), ?, ?, \
         'From the source', 'open', '2026-11-27T09:00:00.000000Z', \
         '2026-11-27T09:00:00.000000Z', 0, '[]')",
    )
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(project.to_string())
    .execute(&raw)
    .await
    .unwrap();
    raw.close().await;
    dst.state
        .store
        .upsert_project("github.com/acme/web", "Web", at)
        .await
        .unwrap();
    dst.state
        .store
        .upsert_project("github.com/acme/api", "Api", at)
        .await
        .unwrap();
    token
}

async fn task_titles(server: &Server) -> Vec<String> {
    let mut sink = Titles::default();
    server.state.store.archive_export(&mut sink).await.unwrap();
    sink.0
}

#[derive(Default)]
struct Titles(Vec<String>);

#[async_trait::async_trait]
impl axle::store::archive::ArchiveSink for Titles {
    async fn begin(
        &mut self,
        _: &axle::store::archive::ArchiveSnapshot,
    ) -> axle::store::StoreResult<()> {
        Ok(())
    }
    async fn row(
        &mut self,
        table: &'static str,
        row: axle::store::archive::ArchiveRow,
    ) -> axle::store::StoreResult<()> {
        if table == "tasks" {
            self.0
                .push(row["title"].as_str().unwrap_or_default().to_string());
        }
        Ok(())
    }
}

fn secrets() -> Hooks {
    Hooks {
        secret_for: vec![Role::Source, Role::Target],
        approver: None,
        stopped: AtomicBool::new(false),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merge_dry_run_writes_nothing_then_merge_folds_the_shared_project() {
    let (src, dst) = (server().await, server().await);
    let token = overlapping(&src, &dst).await;
    let home = home();
    let hooks = secrets();

    // --merge --dry-run: the preview, and nothing written (no --yes needed).
    let mut out = Vec::new();
    let report = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        let mut a = args(&src.url, &dst.url);
        a.yes = false;
        a.merge = true;
        a.dry_run = true;
        run_move(&mut env, a).await.unwrap()
    };
    let text = String::from_utf8(out).unwrap();
    assert!(report.dry_run && report.merged);
    assert_eq!(report.matched["projects"], 1);
    assert_eq!(report.imported["tasks"], 1);
    assert!(
        text.contains("Merge preview, nothing was written"),
        "{text}"
    );
    assert!(
        text.contains("project github.com/acme/web → existing"),
        "{text}"
    );
    assert!(text.contains("already on the target: 1 projects"), "{text}");
    assert!(text.contains("neither server changed"), "{text}");
    assert!(task_titles(&dst).await.is_empty());
    assert_eq!(dst.state.store.list_projects().await.unwrap().len(), 2);
    assert!(
        load_config(&AxlDir::new(&home.0))
            .unwrap()
            .server_url
            .is_none()
    );

    // --merge --yes: merged, the shared project folded, the token works on the target.
    let mut out = Vec::new();
    let report = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        let mut a = args(&src.url, &dst.url);
        a.merge = true;
        run_move(&mut env, a).await.unwrap()
    };
    let text = String::from_utf8(out).unwrap();
    assert!(report.merged && !report.dry_run);
    assert_eq!(report.matched["projects"], 1);
    assert_eq!(report.imported["tokens"], 1);
    assert!(text.contains("Merged:"), "{text}");
    assert!(text.contains("matched 1 already on the target"), "{text}");
    assert_eq!(dst.state.store.list_projects().await.unwrap().len(), 2);
    assert_eq!(task_titles(&dst).await, vec!["From the source".to_string()]);
    assert_eq!(report.repoint.as_deref(), Some(dst.url.as_str()));
    let who = axle::client::Api::new(&dst.url).whoami(&token).await;
    assert!(who.is_ok(), "{who:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_non_empty_target_suggests_merge_and_interactive_mode_offers_it() {
    let (src, dst) = (server().await, server().await);
    overlapping(&src, &dst).await;
    let home = home();
    let hooks = secrets();

    // Scripted: refused, naming --merge.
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
    assert!(msg.contains("--merge"), "{msg}");
    assert!(msg.contains("--merge --dry-run"), "{msg}");

    // --dry-run alone is a usage error.
    let mut out = Vec::new();
    let err = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        let mut a = args(&src.url, &dst.url);
        a.dry_run = true;
        run_move(&mut env, a).await.unwrap_err()
    };
    assert!(err.to_string().contains("--merge --dry-run"), "{err}");

    // Interactive: the preview, then "merge?" (no), so nothing is written.
    let script = Script::new(&["n"]);
    let mut out = Vec::new();
    let err = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: true,
            prompt: &script,
            out: &mut out,
            hooks: &hooks,
        };
        let mut a = args(&src.url, &dst.url);
        a.yes = false;
        run_move(&mut env, a).await.unwrap_err()
    };
    assert!(err.to_string().contains("nothing was moved"), "{err}");
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("already holds 2 projects"), "{text}");
    assert!(
        text.contains("Merge preview, nothing was written"),
        "{text}"
    );
    assert!(task_titles(&dst).await.is_empty());

    // Interactive: yes to the merge, no to repointing.
    let script = Script::new(&["y", "n"]);
    let mut out = Vec::new();
    let report = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: true,
            prompt: &script,
            out: &mut out,
            hooks: &hooks,
        };
        let mut a = args(&src.url, &dst.url);
        a.yes = false;
        run_move(&mut env, a).await.unwrap()
    };
    let asked = script.asked.lock().unwrap().clone();
    assert!(asked[0].starts_with("Merge all of it into"), "{asked:?}");
    assert!(report.merged);
    assert_eq!(report.repoint, None);
    assert_eq!(task_titles(&dst).await, vec!["From the source".to_string()]);
    assert_eq!(dst.state.store.list_projects().await.unwrap().len(), 2);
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
            ..ClientConfig::default()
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
            ..ClientConfig::default()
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_local_source_restarts_before_owner_approval_and_waits_for_current_version() {
    let (src, dst) = (server().await, server().await);
    seed(&src.state).await;
    let home = home();
    save_config(
        &AxlDir::new(&home.0),
        &ClientConfig {
            host: None,
            server_url: None,
            port: Some(src.port),
            usage: None,
            ..ClientConfig::default()
        },
    )
    .unwrap();
    let hooks = StaleHooks {
        base: Hooks {
            secret_for: vec![Role::Target],
            approver: Some(src.state.clone()),
            stopped: AtomicBool::new(false),
        },
        versions: std::sync::atomic::AtomicUsize::new(0),
        events: std::sync::Mutex::new(Vec::new()),
    };
    let script = Script::new(&["y", "y", "n", "n"]);
    let mut out = Vec::new();
    let report = {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: true,
            prompt: &script,
            out: &mut out,
            hooks: &hooks,
        };
        let mut a = args("local", &dst.url);
        a.yes = false;
        run_move(&mut env, a).await.unwrap()
    };
    let events = hooks.events.lock().unwrap().clone();
    assert_eq!(events, ["version", "restart", "version", "approve"]);
    assert_eq!(report.imported["projects"], 1);
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("local source server is stale")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_local_source_decline_and_noninteractive_modes_stop_before_grant() {
    let (src, dst) = (server().await, server().await);
    seed(&src.state).await;
    let home = home();
    save_config(
        &AxlDir::new(&home.0),
        &ClientConfig {
            host: None,
            server_url: None,
            port: Some(src.port),
            usage: None,
            ..ClientConfig::default()
        },
    )
    .unwrap();

    for (interactive, answers, yes, dry_run) in [
        (true, vec!["n"], false, false),
        (false, vec![], true, false),
        (false, vec![], false, true),
    ] {
        let hooks = StaleHooks {
            base: Hooks {
                secret_for: vec![Role::Target],
                approver: Some(src.state.clone()),
                stopped: AtomicBool::new(false),
            },
            versions: std::sync::atomic::AtomicUsize::new(0),
            events: std::sync::Mutex::new(Vec::new()),
        };
        let prompt = Script::new(&answers);
        let mut out = Vec::new();
        let err = {
            let mut env = MoveEnv {
                home: home.0.clone(),
                interactive,
                prompt: &prompt,
                out: &mut out,
                hooks: &hooks,
            };
            let mut a = args("local", &dst.url);
            a.yes = yes;
            a.merge = dry_run;
            a.dry_run = dry_run;
            run_move(&mut env, a).await.unwrap_err()
        };
        assert!(err.to_string().contains("axl service restart"), "{err}");
        assert!(!hooks.events.lock().unwrap().contains(&"restart"));
        assert!(!hooks.events.lock().unwrap().contains(&"approve"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_url_source_is_never_treated_as_a_local_stale_service() {
    let (src, dst) = (server().await, server().await);
    seed(&src.state).await;
    let home = home();
    let hooks = StaleHooks {
        base: Hooks {
            secret_for: vec![Role::Source, Role::Target],
            approver: None,
            stopped: AtomicBool::new(false),
        },
        versions: std::sync::atomic::AtomicUsize::new(0),
        events: std::sync::Mutex::new(Vec::new()),
    };
    let mut out = Vec::new();
    {
        let mut env = MoveEnv {
            home: home.0.clone(),
            interactive: false,
            prompt: &NoPrompt,
            out: &mut out,
            hooks: &hooks,
        };
        run_move(&mut env, args(&src.url, &dst.url)).await.unwrap();
    }
    assert!(hooks.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn readyz_version_is_read_even_from_an_unauthorized_response() {
    async fn fake(version: Option<&'static str>) -> String {
        let app = axum::Router::new().fallback(move || async move {
            let mut response =
                axum::response::IntoResponse::into_response(axum::http::StatusCode::UNAUTHORIZED);
            if let Some(version) = version {
                response
                    .headers_mut()
                    .insert("x-axl-server-version", version.parse().unwrap());
            }
            response
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, app).into_future());
        url
    }

    let hooks = secrets();
    let unauthorized = fake(Some(axle::version::VERSION)).await;
    assert_eq!(
        hooks
            .readyz_server_version(&unauthorized)
            .await
            .unwrap()
            .as_deref(),
        Some(axle::version::VERSION)
    );
    let missing = fake(None).await;
    assert_eq!(hooks.readyz_server_version(&missing).await.unwrap(), None);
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

    // An explicit local source with no readyz version header is stale and stops before grant.
    let home_dir = home();
    let dir = AxlDir::new(&home_dir.0);
    save_config(
        &dir,
        &ClientConfig {
            host: None,
            server_url: Some(strict.clone()),
            port: Some(9),
            usage: None,
            ..ClientConfig::default()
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
