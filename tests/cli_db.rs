//! `axl db backup`: downloaded from a real in-process server, written locally from
//! `DATABASE_URL`, never over an existing file, and nothing kept when the download does not
//! match the server's checksum.

#[macro_use]
mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axle::cli::db::{BackupArgs, backup};
use axle::cli::host::{HostEnv, HostHooks};
use axle::client::ClientError;
use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::AppState;
use axle::store::Store;
use axle::store::sqlite::SqliteStore;
use common::TempDb;
use time::macros::datetime;

const SECRET: &str = "test-secret-0123456789";

struct Secret;

impl HostHooks for Secret {
    fn admin_secret(&self) -> Option<String> {
        Some(SECRET.into())
    }
    fn approve(&self, _: &str, _: &str, _: bool) {
        panic!("the admin secret replaces the approval")
    }
}

/// A temp directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axle-db-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn seeded_db() -> (Arc<dyn Store>, TempDb, String) {
    let file = common::sqlite_file();
    let url = format!("sqlite://{}", file.path().display());
    let store: Arc<dyn Store> = Arc::new(SqliteStore::connect(&url).await.unwrap());
    store
        .upsert_project("github.com/acme/web", "Web", datetime!(2026-12-05 9:00 UTC))
        .await
        .unwrap();
    (store, file, url)
}

async fn spawn(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    base
}

async fn server() -> (String, TempDb) {
    let (store, file, url) = seeded_db().await;
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some(url.clone()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    (spawn(axle::http::router(state)).await, file)
}

async fn run(
    home: &Path,
    args: BackupArgs,
) -> (Result<axle::cli::db::BackupOutcome, ClientError>, String) {
    let mut out = Vec::new();
    let mut env = HostEnv {
        home: home.to_path_buf(),
        out: &mut out,
        err: &mut std::io::sink(),
        hooks: &Secret,
    };
    let r = backup(&mut env, args).await;
    (r, String::from_utf8_lossy(&out).to_string())
}

fn remote(path: PathBuf, base: &str) -> BackupArgs {
    BackupArgs {
        path,
        database_url: None,
        server_url: Some(base.to_string()),
        no_browser: true,
    }
}

async fn projects(path: &Path) -> Vec<String> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}?mode=ro", path.display()))
        .await
        .unwrap();
    let keys = sqlx::query_scalar("SELECT key FROM projects")
        .fetch_all(&pool)
        .await
        .unwrap();
    pool.close().await;
    keys
}

fn part(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.part", path.display()))
}

#[tokio::test]
async fn remote_backup_downloads_and_checks_the_copy() {
    let (base, _db) = server().await;
    let dir = TempDir::new();
    let path = dir.0.join("axl-backup.db");
    let (r, out) = run(&dir.0, remote(path.clone(), &base)).await;
    let outcome = r.unwrap();
    assert_eq!(outcome.size, std::fs::metadata(&path).unwrap().len());
    assert_eq!(outcome.sha256.len(), 64);
    assert!(outcome.schema_version > 15);
    assert!(out.contains("Integrity check: ok"), "{out}");
    assert!(out.contains(&outcome.sha256), "{out}");
    assert!(!part(&path).exists());
    assert_eq!(projects(&path).await, ["github.com/acme/web"]);
    assert_owner_only(&path);
}

#[tokio::test]
async fn backup_never_overwrites() {
    let (base, _db) = server().await;
    let dir = TempDir::new();
    let path = dir.0.join("axl-backup.db");
    std::fs::write(&path, b"keep me").unwrap();
    let (r, _) = run(&dir.0, remote(path.clone(), &base)).await;
    let err = r.unwrap_err().to_string();
    assert!(err.contains("will not overwrite"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
    assert!(!part(&path).exists());
}

#[tokio::test]
async fn local_backup_reads_database_url() {
    let (_store, _db, url) = seeded_db().await;
    let dir = TempDir::new();
    let path = dir.0.join("local.db");
    let (r, out) = run(
        &dir.0,
        BackupArgs {
            path: path.clone(),
            database_url: Some(url),
            server_url: Some("http://127.0.0.1:9".into()),
            no_browser: true,
        },
    )
    .await;
    let outcome = r.unwrap();
    assert!(outcome.schema_version > 15);
    assert!(out.contains("Integrity check: ok"), "{out}");
    assert_eq!(projects(&path).await, ["github.com/acme/web"]);
    assert_owner_only(&path);
    assert!(!part(&path).exists());
}

#[tokio::test]
async fn local_backup_of_postgres_points_at_pg_dump() {
    let dir = TempDir::new();
    let path = dir.0.join("pg.db");
    let (r, _) = run(
        &dir.0,
        BackupArgs {
            path: path.clone(),
            database_url: Some("postgres://u@localhost/axle".into()),
            server_url: None,
            no_browser: true,
        },
    )
    .await;
    let err = r.unwrap_err().to_string();
    assert!(err.contains("pg_dump"), "{err}");
    assert!(!path.exists());
    assert!(!part(&path).exists());
}

#[tokio::test]
async fn a_checksum_mismatch_keeps_nothing() {
    use axum::http::header;
    let router = axum::Router::new().route(
        "/v1/admin/backup",
        axum::routing::get(|| async {
            (
                [
                    (header::CONTENT_TYPE, "application/vnd.sqlite3"),
                    (
                        header::HeaderName::from_static("x-axl-backup-sha256"),
                        "0000000000000000000000000000000000000000000000000000000000000000",
                    ),
                ],
                "not the real bytes",
            )
        }),
    );
    let base = spawn(router).await;
    let dir = TempDir::new();
    let path = dir.0.join("bad.db");
    let (r, _) = run(&dir.0, remote(path.clone(), &base)).await;
    let err = r.unwrap_err().to_string();
    assert!(err.contains("does not match"), "{err}");
    assert!(!path.exists());
    assert!(!part(&path).exists());
}

#[tokio::test]
async fn a_server_error_is_reported_and_keeps_nothing() {
    let router = axum::Router::new().route(
        "/v1/admin/backup",
        axum::routing::get(|| async {
            (
                axum::http::StatusCode::NOT_IMPLEMENTED,
                axum::Json(serde_json::json!({
                    "error": "unsupported",
                    "detail": "use pg_dump"
                })),
            )
        }),
    );
    let base = spawn(router).await;
    let dir = TempDir::new();
    let path = dir.0.join("pg.db");
    let (r, _) = run(&dir.0, remote(path.clone(), &base)).await;
    assert!(r.unwrap_err().to_string().contains("use pg_dump"));
    assert!(!path.exists());
    assert!(!part(&path).exists());
}

// Two backups to one path at once: exactly one wins, and the loser removes nothing of the
// winner's (its `.part` or the finished file).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_backups_to_one_path_never_clobber_each_other() {
    let (_store, _db, url) = seeded_db().await;
    for round in 0..10 {
        let dir = TempDir::new();
        let path = dir.0.join(format!("race-{round}.db"));
        let args = || BackupArgs {
            path: path.clone(),
            database_url: Some(url.clone()),
            server_url: None,
            no_browser: true,
        };
        let ((a, _), (b, _)) = tokio::join!(run(&dir.0, args()), run(&dir.0, args()));
        assert!(
            a.is_ok() != b.is_ok(),
            "exactly one must win: {a:?} / {b:?}"
        );
        assert_eq!(projects(&path).await, ["github.com/acme/web"]);
        assert!(!part(&path).exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n != path.file_name().unwrap())
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}

// A destination that appears between the check and the publish is never replaced.
#[test]
fn publish_never_replaces_a_destination_that_appeared() {
    let dir = TempDir::new();
    let part = dir.0.join("x.db.part");
    let dest = dir.0.join("x.db");
    std::fs::write(&part, b"backup").unwrap();
    std::fs::write(&dest, b"someone else's").unwrap();
    let err = axle::cli::db::publish(&part, &dest)
        .unwrap_err()
        .to_string();
    assert!(err.contains("will not overwrite"), "{err}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"someone else's");
    // Without a clash it publishes and the part is gone.
    std::fs::remove_file(&dest).unwrap();
    axle::cli::db::publish(&part, &dest).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"backup");
    assert!(!part.exists());
}

/// The backup holds every message and token hash: 0600 on Unix.
fn assert_owner_only(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", path.display());
    }
    #[cfg(not(unix))]
    let _ = path;
}
