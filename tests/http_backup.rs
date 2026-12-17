//! `GET /v1/admin/backup`: owner-only, a consistent SQLite copy streamed while the server
//! writes, its temp file removed after the download and after a client that went away, one
//! backup at a time, the stale-file sweep, and 501 on PostgreSQL.

#[macro_use]
mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axle::clock::{SystemClock, TestClock};
use axle::config::{Backend, ServerConfig};
use axle::http::admin::{GrantPoll, GrantPurpose};
use axle::http::{AppState, router};
use axle::store::Store;
use axle::store::sqlite::SqliteStore;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::TempDb;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use time::macros::datetime;
use tower::ServiceExt;

const SECRET: &str = "test-secret-0123456789";

struct App {
    state: AppState,
    router: Router,
    file: TempDb,
}

fn config_for(url: &str) -> ServerConfig {
    let url = url.to_string();
    ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some(url.clone()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap()
}

async fn app() -> App {
    let file = common::sqlite_file();
    let url = format!("sqlite://{}", file.path().display());
    let store = Arc::new(SqliteStore::connect(&url).await.unwrap());
    let clock = Arc::new(TestClock::new(datetime!(2026-12-05 9:00 UTC)));
    let state = AppState::new(store, clock, config_for(&url));
    App {
        router: router(state.clone()),
        state,
        file,
    }
}

fn get(path: &str, secret: Option<&str>, bearer: Option<&str>) -> Request<Body> {
    let mut req = Request::get(path);
    if let Some(s) = secret {
        req = req.header("x-axl-admin-secret", s);
    }
    if let Some(t) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    req.body(Body::empty()).unwrap()
}

fn backup_req() -> Request<Body> {
    get("/v1/admin/backup", Some(SECRET), None)
}

/// The backup temp files next to `db`.
fn temps(db: &Path) -> Vec<PathBuf> {
    let name = db.file_name().unwrap().to_string_lossy().to_string();
    std::fs::read_dir(db.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            n.starts_with(&format!("{name}.axl-backup-")) && n.ends_with(".tmp")
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn seed(store: &dyn Store, n: usize) {
    for i in 0..n {
        store
            .upsert_project(
                &format!("github.com/acme/seed-{i:04}-{}", "x".repeat(200)),
                "Seed",
                datetime!(2026-12-05 9:00 UTC),
            )
            .await
            .unwrap();
    }
}

async fn project_count(path: &Path) -> (String, i64) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}?mode=ro", path.display()))
        .await
        .unwrap();
    let ok: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    (ok, n)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backup_streams_a_consistent_copy_while_the_server_writes() {
    let app = app().await;
    seed(&*app.state.store, 50).await;
    let store = app.state.store.clone();
    let writer = tokio::spawn(async move {
        for i in 0..200 {
            store
                .upsert_project(
                    &format!("github.com/acme/live-{i}"),
                    "Live",
                    datetime!(2026-12-05 9:00 UTC),
                )
                .await
                .unwrap();
        }
    });
    let res = app.router.clone().oneshot(backup_req()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let h = res.headers().clone();
    assert_eq!(h[header::CONTENT_TYPE], "application/vnd.sqlite3");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    writer.await.unwrap();
    assert_eq!(
        h[header::CONTENT_LENGTH].to_str().unwrap(),
        bytes.len().to_string()
    );
    assert_eq!(
        h["x-axl-backup-sha256"].to_str().unwrap(),
        hex(&Sha256::digest(&bytes))
    );
    let schema: i64 = h["x-axl-schema-version"].to_str().unwrap().parse().unwrap();
    assert!(schema > 15, "{schema}");
    let out = std::env::temp_dir().join(format!("axle-backup-{}.db", uuid::Uuid::now_v7()));
    std::fs::write(&out, &bytes).unwrap();
    let (ok, n) = project_count(&out).await;
    let _ = std::fs::remove_file(&out);
    assert_eq!(ok, "ok");
    assert!((50..=250).contains(&n), "{n}");
    assert!(temps(app.file.path()).is_empty(), "temp file left behind");
}

#[tokio::test]
async fn a_client_that_goes_away_leaves_no_temp_file() {
    let app = app().await;
    seed(&*app.state.store, 400).await;
    let res = app.router.clone().oneshot(backup_req()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let size: usize = res.headers()[header::CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let mut body = res.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(first.len() < size, "the copy must take several chunks");
    let open = temps(app.file.path());
    assert_eq!(open.len(), 1);
    #[cfg(unix)]
    {
        // Nobody else can open the copy: a 0700 directory holding a 0600 file.
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&open[0]), 0o700);
        assert_eq!(mode(&open[0].join("backup.db")), 0o600);
    }
    drop(body);
    assert!(temps(app.file.path()).is_empty(), "temp file left behind");
    // The permit went with it.
    let again = app.router.clone().oneshot(backup_req()).await.unwrap();
    assert_eq!(again.status(), StatusCode::OK);
}

#[tokio::test]
async fn one_backup_at_a_time() {
    let app = app().await;
    let first = app.router.clone().oneshot(backup_req()).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let second = app.router.clone().oneshot(backup_req()).await.unwrap();
    assert_eq!(second.status(), StatusCode::CONFLICT);
    let body = second.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"], "backup_running");
    drop(first);
    let third = app.router.clone().oneshot(backup_req()).await.unwrap();
    assert_eq!(third.status(), StatusCode::OK);
}

#[tokio::test]
async fn backup_needs_the_owner() {
    let app = app().await;
    let (_, token) = app.state.auth.create("agent box").await.unwrap();
    let call = |req| app.router.clone().oneshot(req);
    let status = |r: axum::response::Response| r.status();
    assert_eq!(
        status(call(get("/v1/admin/backup", None, None)).await.unwrap()),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(
            call(get("/v1/admin/backup", Some("wrong"), None))
                .await
                .unwrap()
        ),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(
            call(get("/v1/admin/backup", None, Some(&token)))
                .await
                .unwrap()
        ),
        StatusCode::FORBIDDEN
    );
    assert!(temps(app.file.path()).is_empty());
}

#[tokio::test]
async fn a_backup_grant_opens_the_backup_and_nothing_else() {
    let app = app().await;
    let grants = &app.state.admin_grants;
    let now = app.state.clock.now();
    let start = grants
        .start_for(GrantPurpose::Backup, "Mac", None, now)
        .await
        .unwrap();
    let card = grants.lookup(&start.user_code, now).await.unwrap().unwrap();
    assert_eq!(card.purpose, GrantPurpose::Backup);
    assert!(grants.decide(card.id, true, now).await.unwrap());
    let GrantPoll::Grant(grant) = grants.poll(&start.device_code, now).await.unwrap() else {
        panic!("expected a grant");
    };
    let call = |req| app.router.clone().oneshot(req);
    let ok = call(get("/v1/admin/backup", None, Some(&grant)))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    drop(ok);
    for path in ["/v1/admin/export", "/v1/admin/info"] {
        let r = call(get(path, None, Some(&grant))).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn start_sweeps_stale_temp_files_only() {
    let file = common::sqlite_file();
    let backend = common::sqlite_backend(&file);
    let db = file.path();
    let stale = PathBuf::from(format!("{}.axl-backup-old.tmp", db.display()));
    let other = PathBuf::from(format!("{}.axl-backup-old.keep", db.display()));
    std::fs::write(&stale, b"x").unwrap();
    std::fs::write(&other, b"x").unwrap();
    let stale_dir = PathBuf::from(format!("{}.axl-backup-dir.tmp", db.display()));
    std::fs::create_dir(&stale_dir).unwrap();
    std::fs::write(stale_dir.join("backup.db"), b"x").unwrap();
    // Fresh leftovers may belong to a backup in flight (another process): kept.
    assert_eq!(axle::http::backup::sweep_stale(&backend), 0);
    assert!(stale.exists() && stale_dir.exists());
    assert_eq!(
        axle::http::backup::sweep_older_than(&backend, std::time::Duration::ZERO),
        2
    );
    assert!(!stale.exists());
    assert!(!stale_dir.exists());
    assert!(other.exists());
    let _ = std::fs::remove_file(&other);
    assert_eq!(
        axle::http::backup::sweep_stale(&Backend::Sqlite("sqlite::memory:".into())),
        0
    );
}

// SQLite answers with the file; PostgreSQL with 501 and the pg_dump pointer.
backend_matrix!(postgres_answers_501, |backend: Backend| async move {
    let url = match &backend {
        Backend::Sqlite(u) => u.clone(),
        Backend::Postgres(p) => p.url.clone(),
    };
    let store = axle::store::open_store(&backend).await.unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config_for(&url));
    let res = router(state).oneshot(backup_req()).await.unwrap();
    match backend {
        Backend::Sqlite(_) => assert_eq!(res.status(), StatusCode::OK),
        Backend::Postgres(_) => {
            assert_eq!(res.status(), StatusCode::NOT_IMPLEMENTED);
            let body = res.into_body().collect().await.unwrap().to_bytes();
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(v["detail"].as_str().unwrap().contains("pg_dump"), "{v}");
        }
    }
});
