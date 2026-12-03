//! Shared fixtures for store contract tests.
//!
//! `store_matrix!(name, |store: Arc<dyn Store>| async move { ... })` expands to a module
//! `name` with one `#[tokio::test]` per backend:
//! - `name::sqlite` — a fresh SQLite file in the temp dir (WAL, pooled connections, so
//!   concurrent tests race for real), always run; the files are removed even on panic;
//! - `name::postgres` — only with `--features pg-tests`; uses `AXL_TEST_PG_URL` and a
//!   freshly created schema per test, dropped afterwards even when the body panics, so
//!   tests run in parallel.
//!
//! Bodies run on a multi-threaded runtime inside a spawned task (so they must be `Send`).
#![allow(dead_code)]

pub mod fake_bin;
pub mod github_stub;

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use axle::store::Store;
use axle::store::sqlite::SqliteStore;
use tokio::task::JoinError;

pub mod pausing_store;

#[allow(unused_macros)]
macro_rules! store_matrix {
    ($name:ident, $body:expr) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite() {
                let (store, _file) = crate::common::sqlite_store().await;
                crate::common::run_body(($body)(store)).await;
            }

            #[cfg(feature = "pg-tests")]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres() {
                let (store, schema) = crate::common::pg_store().await;
                let outcome = crate::common::catch_body(($body)(store)).await;
                schema.drop().await;
                crate::common::resume(outcome);
            }
        }
    };
}

/// `backend_matrix!(name, |backend: Backend| async move { ... })`: `store_matrix!`, but the
/// body gets the fresh database's `Backend` (its URL) and opens it itself, e.g. with
/// `open_store` and `open_storage`.
#[allow(unused_macros)]
macro_rules! backend_matrix {
    ($name:ident, $body:expr) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite() {
                let file = crate::common::sqlite_file();
                let backend = crate::common::sqlite_backend(&file);
                crate::common::run_body(($body)(backend)).await;
            }

            #[cfg(feature = "pg-tests")]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres() {
                let schema = crate::common::pg_bare_schema().await;
                let backend = schema.backend();
                let outcome = crate::common::catch_body(($body)(backend)).await;
                schema.drop().await;
                crate::common::resume(outcome);
            }
        }
    };
}

/// `store_matrix_raw!(name, |store: Arc<dyn Store>, raw: common::RawDb| async move { ... })`:
/// `store_matrix!` plus a raw connection to the same database, for setting up rows that no
/// store method writes yet.
#[allow(unused_macros)]
macro_rules! store_matrix_raw {
    ($name:ident, $body:expr) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite() {
                let (store, file) = crate::common::sqlite_store().await;
                let raw = crate::common::RawDb::sqlite(&file).await;
                let outcome = crate::common::catch_body(($body)(store, raw.clone())).await;
                raw.close().await;
                crate::common::resume(outcome);
            }

            #[cfg(feature = "pg-tests")]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres() {
                let (store, schema) = crate::common::pg_store().await;
                let raw = crate::common::RawDb::Postgres(schema.pool().await);
                let outcome = crate::common::catch_body(($body)(store, raw.clone())).await;
                raw.close().await;
                schema.drop().await;
                crate::common::resume(outcome);
            }
        }
    };
}

/// A raw pool on a test's database. `execute` takes SQL with inline literals only, which
/// both backends accept unchanged (a quoted uuid is text on SQLite and casts on Postgres).
#[derive(Clone)]
pub enum RawDb {
    Sqlite(sqlx::SqlitePool),
    #[cfg(feature = "pg-tests")]
    Postgres(sqlx::PgPool),
}

impl RawDb {
    pub async fn sqlite(file: &TempDb) -> Self {
        let url = format!("sqlite://{}", file.path().display());
        RawDb::Sqlite(
            sqlx::SqlitePool::connect(&url)
                .await
                .expect("raw sqlite pool"),
        )
    }

    pub async fn execute(&self, sql: &str) {
        let sql = sqlx::AssertSqlSafe(sql.to_string());
        match self {
            RawDb::Sqlite(pool) => {
                sqlx::query(sql)
                    .execute(pool)
                    .await
                    .expect("raw sqlite sql");
            }
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => {
                sqlx::query(sql)
                    .execute(pool)
                    .await
                    .expect("raw postgres sql");
            }
        }
    }

    /// `execute`, but returns the error (a constraint refusing a row) instead of panicking.
    #[allow(dead_code)]
    pub async fn try_execute(&self, sql: &str) -> Result<(), sqlx::Error> {
        let sql = sqlx::AssertSqlSafe(sql.to_string());
        match self {
            RawDb::Sqlite(pool) => sqlx::query(sql).execute(pool).await.map(|_| ()),
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => sqlx::query(sql).execute(pool).await.map(|_| ()),
        }
    }

    /// The single `COUNT(*)` value of `sql` (inline literals only).
    #[allow(dead_code)]
    pub async fn count(&self, sql: &str) -> i64 {
        let sql = sqlx::AssertSqlSafe(sql.to_string());
        match self {
            RawDb::Sqlite(pool) => sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(pool)
                .await
                .expect("raw sqlite count"),
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(pool)
                .await
                .expect("raw postgres count"),
        }
    }

    pub async fn close(&self) {
        match self {
            RawDb::Sqlite(pool) => pool.close().await,
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => pool.close().await,
        }
    }
}

/// Runs a test body in its own task so a panic is caught rather than unwinding past cleanup.
pub async fn catch_body<F>(body: F) -> Result<(), JoinError>
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(body).await
}

/// Re-raises a panic captured by `catch_body` (after cleanup has run).
pub fn resume(outcome: Result<(), JoinError>) {
    if let Err(e) = outcome {
        std::panic::resume_unwind(e.into_panic());
    }
}

pub async fn run_body<F>(body: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    resume(catch_body(body).await);
}

/// A fresh token row (sessions, tasks and messages reference the writer's token).
pub async fn token(store: &dyn Store) -> axle::domain::TokenId {
    let id = axle::domain::TokenId::new();
    store
        .insert_token(
            id,
            "test",
            &format!("test-hash-{id}"),
            time::macros::datetime!(2026-01-01 0:00 UTC),
        )
        .await
        .expect("insert test token");
    id
}

/// A temp SQLite database file (plus `-wal` / `-shm`), deleted on drop.
pub struct TempDb(PathBuf);

impl TempDb {
    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

pub async fn sqlite_store() -> (Arc<dyn Store>, TempDb) {
    let file = sqlite_file();
    let store = SqliteStore::connect(&format!("sqlite://{}", file.path().display()))
        .await
        .expect("open temp-file sqlite store");
    (Arc::new(store), file)
}

/// A path for a fresh SQLite database in the temp dir, removed on drop.
pub fn sqlite_file() -> TempDb {
    TempDb(std::env::temp_dir().join(format!("axle-test-{}.db", uuid::Uuid::now_v7())))
}

/// The `Backend` of the SQLite database at `file`.
pub fn sqlite_backend(file: &TempDb) -> axle::config::Backend {
    axle::config::Backend::Sqlite(format!("sqlite://{}", file.path().display()))
}

#[cfg(feature = "pg-tests")]
#[allow(unused_imports)]
pub use pg::{pg_bare_schema, pg_store};

#[cfg(feature = "pg-tests")]
mod pg {
    use std::str::FromStr;
    use std::sync::Arc;

    use axle::store::Store;
    use axle::store::postgres::PostgresStore;
    use sqlx::AssertSqlSafe;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    /// A per-test Postgres schema; `drop` removes it (the macro calls it whether or not the
    /// test body panicked).
    pub struct TestSchema {
        admin: PgConnectOptions,
        name: String,
    }

    impl TestSchema {
        /// A pool of its own on this test's schema, for driving raw interleavings.
        pub async fn pool(&self) -> sqlx::PgPool {
            PgPoolOptions::new()
                .max_connections(2)
                .connect_with(
                    self.admin
                        .clone()
                        .options([("search_path", self.name.as_str())]),
                )
                .await
                .expect("connect raw test pool")
        }

        /// Connect options on this test's schema.
        pub fn options(&self) -> PgConnectOptions {
            self.admin
                .clone()
                .options([("search_path", self.name.as_str())])
        }

        /// The `Backend` of this test's schema: `AXL_TEST_PG_URL` with its `search_path`.
        pub fn backend(&self) -> axle::config::Backend {
            let url = std::env::var("AXL_TEST_PG_URL").expect("AXL_TEST_PG_URL");
            let sep = if url.contains('?') { '&' } else { '?' };
            axle::config::Backend::Postgres(format!(
                "{url}{sep}options=-c%20search_path%3D{}",
                self.name
            ))
        }

        pub async fn drop(self) {
            let pool = PgPoolOptions::new()
                .max_connections(1)
                .connect_with(self.admin)
                .await
                .expect("connect to drop test schema");
            sqlx::query(AssertSqlSafe(format!(
                "DROP SCHEMA \"{}\" CASCADE",
                self.name
            )))
            .execute(&pool)
            .await
            .expect("drop test schema");
            pool.close().await;
        }
    }

    /// A fresh, empty schema: created, but no migrations run.
    pub async fn pg_bare_schema() -> TestSchema {
        let url = std::env::var("AXL_TEST_PG_URL")
            .expect("AXL_TEST_PG_URL must be set when running with --features pg-tests");
        let admin = PgConnectOptions::from_str(&url).expect("parse AXL_TEST_PG_URL");
        let name = format!("axl_test_{}", uuid::Uuid::now_v7().simple());

        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(admin.clone())
            .await
            .expect("connect to AXL_TEST_PG_URL");
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA \"{name}\"")))
            .execute(&pool)
            .await
            .expect("create test schema");
        pool.close().await;
        TestSchema { admin, name }
    }

    pub async fn pg_store() -> (Arc<dyn Store>, TestSchema) {
        let schema = pg_bare_schema().await;
        let scoped = schema
            .admin
            .clone()
            .options([("search_path", schema.name.as_str())]);
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(scoped)
            .await
            .expect("connect with test search_path");
        let store = PostgresStore::from_pool(pool)
            .await
            .expect("migrate test schema");
        (Arc::new(store), schema)
    }
}
