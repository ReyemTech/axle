//! Shared fixtures for store contract tests.
//!
//! `store_matrix!(name, |store: Arc<dyn Store>| async move { ... })` expands to a module
//! `name` with one `#[tokio::test]` per backend:
//! - `name::sqlite` — a fresh SQLite file in the temp dir, copied from the migrated
//!   template (`sqlite_store`; WAL, pooled connections, so concurrent tests race for real),
//!   always run; the files are removed even on panic;
//! - `name::postgres` — only with `--features pg-tests`; uses `AXL_TEST_PG_URL` and a
//!   database per test created from the migrated template database (`pg::pg_store`),
//!   dropped afterwards even when the body panics, so tests run in parallel. The template
//!   is migrated by the admin (superuser) role and the store connects as `axl_test_app`, a
//!   role subject to row-level security.
//!
//! `pg_scope_matrix!(name, |a: Arc<dyn Store>, b: Arc<dyn Store>| async move { ... })` is one
//! Postgres-only test with two scopes of one fresh schema: `a` the default scope, `b` a
//! second one, both as `axl_test_app`.
//!
//! Bodies run on a multi-threaded runtime inside a spawned task (so they must be `Send`).
#![allow(dead_code)]

pub mod app_key;
pub mod archive_seed;
pub mod bench;
#[macro_use]
pub mod rollup;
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

/// Postgres only: two scopes of one fresh schema (see the module docs).
#[allow(unused_macros)]
macro_rules! pg_scope_matrix {
    ($name:ident, $body:expr) => {
        #[cfg(feature = "pg-tests")]
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            let (a, b, schema) = crate::common::pg_two_scopes().await;
            let outcome = crate::common::catch_body(($body)(a, b)).await;
            schema.drop().await;
            crate::common::resume(outcome);
        }
    };
}

/// Postgres only: the storage of one fresh schema holding two scopes, as `APP_ROLE`:
/// `pg_storage_matrix!(name, |storage: Arc<dyn Storage>, a: ScopeInfo, b: ScopeInfo| …)`.
#[allow(unused_macros)]
macro_rules! pg_storage_matrix {
    ($name:ident, $body:expr) => {
        #[cfg(feature = "pg-tests")]
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            let (storage, a, b, schema) = crate::common::pg_two_scopes_storage().await;
            let outcome = crate::common::catch_body(($body)(storage, a, b)).await;
            schema.drop().await;
            crate::common::resume(outcome);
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
///
/// Rows a test inserts land in the database's default scope without naming it: on SQLite,
/// `execute` adds `scope_id` to an `INSERT` into a scoped table ([`scoped_insert`]); on
/// Postgres, the raw pool's connections set `axl.scope_id` (the column default reads it).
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
        self.execute_scoped(sql).await;
        self.grant_new_tokens(sql).await;
    }

    async fn execute_scoped(&self, sql: &str) {
        match self {
            RawDb::Sqlite(pool) => {
                let sql = sqlx::AssertSqlSafe(scoped_insert(pool, sql).await);
                sqlx::query(sql)
                    .execute(pool)
                    .await
                    .expect("raw sqlite sql");
            }
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => {
                sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
                    .execute(pool)
                    .await
                    .expect("raw postgres sql");
            }
        }
    }

    /// After a raw `INSERT INTO tokens`, grants every token without a grant the default
    /// scope, as the store does for a token it creates (once `token_grants` exists).
    async fn grant_new_tokens(&self, sql: &str) {
        let s = sql.trim_start().to_ascii_uppercase();
        if !s.starts_with("INSERT INTO TOKENS") {
            return;
        }
        let grant = "INSERT INTO token_grants (token_id, scope_id, granted_at)
                     SELECT t.id, s.id, t.created_at FROM tokens t, scopes s
                      WHERE s.name = 'default'
                        AND NOT EXISTS (SELECT 1 FROM token_grants g WHERE g.token_id = t.id)";
        let exists = match self {
            RawDb::Sqlite(pool) => sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'token_grants')",
            )
            .fetch_one(pool)
            .await
            .unwrap(),
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => {
                sqlx::query_scalar::<_, bool>("SELECT to_regclass('token_grants') IS NOT NULL")
                    .fetch_one(pool)
                    .await
                    .unwrap()
            }
        };
        if exists {
            self.execute_raw(grant).await.expect("grant raw tokens");
        }
    }

    /// `execute`, but returns the error (a constraint refusing a row) instead of panicking.
    #[allow(dead_code)]
    pub async fn try_execute(&self, sql: &str) -> Result<(), sqlx::Error> {
        match self {
            RawDb::Sqlite(pool) => {
                let sql = sqlx::AssertSqlSafe(scoped_insert(pool, sql).await);
                sqlx::query(sql).execute(pool).await.map(|_| ())
            }
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
                .execute(pool)
                .await
                .map(|_| ()),
        }
    }

    /// `execute` exactly as written: no scope is added (to test the scope triggers).
    pub async fn execute_raw(&self, sql: &str) -> Result<(), sqlx::Error> {
        let sql = sqlx::AssertSqlSafe(sql.to_string());
        match self {
            RawDb::Sqlite(pool) => sqlx::query(sql).execute(pool).await.map(|_| ()),
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => sqlx::query(sql).execute(pool).await.map(|_| ()),
        }
    }

    /// Every text value of `sql`'s first column (inline literals only).
    pub async fn texts(&self, sql: &str) -> Vec<String> {
        let sql = sqlx::AssertSqlSafe(sql.to_string());
        match self {
            RawDb::Sqlite(pool) => sqlx::query_scalar::<_, String>(sql)
                .fetch_all(pool)
                .await
                .expect("raw sqlite texts"),
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => sqlx::query_scalar::<_, String>(sql)
                .fetch_all(pool)
                .await
                .expect("raw postgres texts"),
        }
    }

    pub fn is_sqlite(&self) -> bool {
        matches!(self, RawDb::Sqlite(_))
    }

    /// The single text value of `sql` (inline literals only), e.g. the default scope's id.
    pub async fn text(&self, sql: &str) -> String {
        let sql = sqlx::AssertSqlSafe(sql.to_string());
        match self {
            RawDb::Sqlite(pool) => sqlx::query_scalar::<_, String>(sql)
                .fetch_one(pool)
                .await
                .expect("raw sqlite text"),
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => sqlx::query_scalar::<_, String>(sql)
                .fetch_one(pool)
                .await
                .expect("raw postgres text"),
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

/// `sql` with the default scope added when it is an `INSERT` into a table of the SQLite
/// database `pool` that has `scope_id` and the statement does not name it: the column goes
/// first, and its value first in each `VALUES` tuple (or first in the `SELECT` list). The
/// table's trigger aborts an insert that leaves the scope empty, so a test seeding rows with
/// raw SQL goes through here (`RawDb::execute`, or this directly on a pool of its own).
pub async fn scoped_insert(pool: &sqlx::SqlitePool, sql: &str) -> String {
    let trimmed = sql.trim_start();
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("INSERT INTO") || sql.contains("scope_id") {
        return sql.to_string();
    }
    let rest = trimmed["INSERT INTO".len()..].trim_start();
    let table: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '"')
        .filter(|c| *c != '"')
        .collect();
    let scoped: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = 'scope_id')",
    )
    .bind(&table)
    .fetch_one(pool)
    .await
    .expect("table info");
    if !scoped {
        return sql.to_string();
    }
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(pool)
        .await
        .expect("the default scope");
    let literal = format!("'{scope}', ");
    // The column list: `INSERT INTO t (` gains `scope_id, `.
    let open = trimmed.find('(').expect("an INSERT with a column list");
    let mut out = String::new();
    out.push_str(&trimmed[..=open]);
    out.push_str("scope_id, ");
    let after_cols = close_of(trimmed, open) + 1;
    out.push_str(&trimmed[open + 1..after_cols]);
    let tail = &trimmed[after_cols..];
    let tail_upper = tail.to_ascii_uppercase();
    let values_at = tail_upper.trim_start().starts_with("VALUES");
    if values_at {
        // Each top-level tuple after VALUES gains the scope first.
        // The list ends at the first top-level text after a tuple that is not a comma (an
        // `ON CONFLICT (…)` or `RETURNING` keeps its parentheses).
        let mut depth = 0usize;
        let mut quoted = false;
        let mut after_tuple = false;
        for (i, c) in tail.char_indices() {
            if after_tuple && !quoted && depth == 0 && !c.is_whitespace() && c != ',' && c != '(' {
                out.push_str(&tail[i..]);
                break;
            }
            out.push(c);
            match c {
                '\'' => quoted = !quoted,
                '(' if !quoted => {
                    if depth == 0 {
                        out.push_str(&literal);
                    }
                    depth += 1;
                }
                ')' if !quoted => {
                    depth -= 1;
                    after_tuple = depth == 0;
                }
                _ => {}
            }
        }
    } else {
        let at = tail_upper
            .find("SELECT")
            .expect("INSERT … VALUES or INSERT … SELECT");
        out.push_str(&tail[..at + "SELECT".len()]);
        out.push(' ');
        out.push_str(&literal);
        out.push_str(&tail[at + "SELECT".len()..]);
    }
    out
}

/// The index of the `)` that closes the `(` at `open` (quotes respected).
fn close_of(s: &str, open: usize) -> usize {
    let mut depth = 0usize;
    let mut quoted = false;
    for (i, c) in s.char_indices().skip_while(|(i, _)| *i < open) {
        match c {
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced parentheses in {s}");
}

/// Runs a test body in its own task so a panic is caught rather than unwinding past cleanup.
pub async fn catch_body<F>(body: F) -> Result<(), JoinError>
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(body).await
}

/// Short lease intervals for tests that wait on leadership, in production's order: the
/// startup grace (0.5 s) < the poll (2 s) < the leader window (4 s) < the takeover grace
/// (5 s) < the longest failover (7 s). An idle leader's two probes per `2 * poll + 1 s` hold
/// too: it leads half a second after the lock and probes at 2 s and 4 s.
pub const FAST_LEASE: axle::service::leader::LeaseTiming = axle::service::leader::LeaseTiming {
    poll_every: std::time::Duration::from_secs(2),
    startup_grace: std::time::Duration::from_millis(500),
};

/// `AppState::with_timing` with [`FAST_LEASE`].
/// The config a bridge on `server_url` resolved its server from: a hook run with `AXL_TOKEN`
/// accepts only a session file on the server it resolves itself
/// (`axle::session_mode::Pinned`).
pub fn bridge_config(home: &std::path::Path, server_url: &str) {
    axle::client::save_config(
        &axle::client::AxlDir::new(home),
        &axle::client::ClientConfig {
            server_url: Some(server_url.to_string()),
            ..axle::client::ClientConfig::default()
        },
    )
    .unwrap();
}

pub fn fast_lease() -> axle::http::Timing {
    axle::http::Timing {
        lease: FAST_LEASE,
        ..Default::default()
    }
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

/// A claimed task of project `github.com/acme/web` (delivery stages on) linked to PR `number`
/// of `acme/web`, with `items` as the project's `delivery.pr_checklist_items`.
pub async fn checklist_pr(store: &Arc<dyn Store>, number: i64, items: serde_json::Value) {
    use axle::clock::Clock;
    use axle::service::identity::{IdentityInput, IdentityService};
    use axle::service::tasks::{Caller, NewTask, TaskService};
    let clock = Arc::new(axle::clock::TestClock::new(
        time::macros::datetime!(2026-12-15 10:00 UTC),
    ));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        time::Duration::minutes(15),
        time::Duration::hours(2),
        time::Duration::seconds(90),
    );
    let delivery = axle::service::delivery::DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: axle::domain::SessionId::new(),
            token: token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    delivery
        .set_stages(
            &project,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project.id,
                title: "t".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, t.id).await.unwrap();
    delivery
        .link_pr(
            Caller::Human,
            t.id,
            &format!("https://github.com/acme/web/pull/{number}"),
        )
        .await
        .unwrap();
    store
        .put_setting(
            axle::settings::SettingScope::Project(project.id),
            "delivery.pr_checklist_items",
            Some(&items),
            "human",
            clock.now(),
        )
        .await
        .unwrap();
}

/// Stores an active Anthropic API key in the fleet vault and binds it to `claude-code` on
/// `node` (any node when `None`), so that harness runs signed out there.
pub async fn bind_vault_key(
    store: &dyn Store,
    node: Option<axle::domain::FleetNodeId>,
    now: time::OffsetDateTime,
) {
    let id = format!("vault-{}", uuid::Uuid::now_v7());
    assert!(
        store
            .fleet_put_credential(
                &axle::store::FleetCredentialWrite {
                    id: id.clone(),
                    provider: "anthropic".into(),
                    config_version: 1,
                    status: "active".into(),
                    config: serde_json::json!({}),
                    sealed: b"sealed-test-value".to_vec(),
                    key_id: "test-key".into(),
                    created_at: now,
                    expires_at: None,
                },
                "owner",
                now,
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .fleet_bind_credential(
                &axle::store::FleetCredentialBinding {
                    credential_id: id,
                    harness: "claude-code".into(),
                    node_id: node,
                },
                "owner",
                now,
            )
            .await
            .unwrap()
    );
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
        for suffix in ["", "-wal", "-shm", ".migrate.lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

/// A fresh SQLite store: a copy of the migrated template file (see `sqlite_template`), so
/// every store of one test binary shares the template's default scope id. `connect` still
/// checks the copy's applied migrations. A test that models another server, or needs the
/// migrations to run, takes `sqlite_store_fresh`.
pub async fn sqlite_store() -> (Arc<dyn Store>, TempDb) {
    let file = sqlite_file();
    std::fs::copy(sqlite_template().await, file.path()).expect("copy the sqlite template");
    let store = SqliteStore::connect(&format!("sqlite://{}", file.path().display()))
        .await
        .expect("open temp-file sqlite store");
    (Arc::new(store), file)
}

/// An in-memory SQLite pool (one connection, never recycled) that starts as a copy of the
/// migrated template (see `sqlite_template`), so `SqliteStore::from_pool` finds no pending
/// migration. Nothing on disk to keep alive.
pub async fn sqlite_pool() -> sqlx::SqlitePool {
    use sqlx::sqlite::SqliteOwnedBuf;

    static BYTES: tokio::sync::OnceCell<Arc<Vec<u8>>> = tokio::sync::OnceCell::const_new();
    let bytes = BYTES
        .get_or_init(|| async {
            let mut bytes =
                std::fs::read(sqlite_template().await).expect("read the sqlite template");
            // sqlite3_deserialize refuses a WAL-mode header; 1/1 marks rollback journaling.
            bytes[18] = 1;
            bytes[19] = 1;
            Arc::new(bytes)
        })
        .await
        .clone();
    memory_pool_options()
        .after_connect(move |conn, _| {
            let bytes = bytes.clone();
            Box::pin(async move {
                let buf = SqliteOwnedBuf::try_from(bytes.as_slice())?;
                conn.deserialize(None, buf, false).await
            })
        })
        .connect_with(memory_connect_options())
        .await
        .expect("open the in-memory sqlite pool")
}

/// An empty in-memory SQLite pool like `sqlite_pool`'s: `SqliteStore::from_pool` runs every
/// migration on it, so it gets a default scope id of its own. For a test that models
/// another server.
pub async fn sqlite_pool_fresh() -> sqlx::SqlitePool {
    memory_pool_options()
        .connect_with(memory_connect_options())
        .await
        .expect("open the in-memory sqlite pool")
}

/// One connection, never recycled: closing it would lose the in-memory database.
fn memory_pool_options() -> sqlx::sqlite::SqlitePoolOptions {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
}

fn memory_connect_options() -> sqlx::sqlite::SqliteConnectOptions {
    let opts: sqlx::sqlite::SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    opts.foreign_keys(true)
}

/// `sqlite_pool` and a `SqliteStore` opened on it.
pub async fn sqlite_pool_store() -> (sqlx::SqlitePool, SqliteStore) {
    let pool = sqlite_pool().await;
    let store = SqliteStore::from_pool(pool.clone())
        .await
        .expect("open the in-memory sqlite store");
    (pool, store)
}

/// A fresh SQLite store that runs every migration itself, with a default scope id of its
/// own.
pub async fn sqlite_store_fresh() -> (Arc<dyn Store>, TempDb) {
    let file = sqlite_file();
    let store = SqliteStore::connect(&format!("sqlite://{}", file.path().display()))
        .await
        .expect("open temp-file sqlite store");
    (Arc::new(store), file)
}

/// A short hash of `migrator`'s migrations: each version, checksum and SQL. A patched
/// migration (`store::migrate::patched`) keeps its checksum but changes its SQL, so the SQL
/// counts too.
pub fn template_hash(migrator: &sqlx::migrate::Migrator) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for m in migrator.iter() {
        let sql = m.sql.as_str();
        hash.update(m.version.to_le_bytes());
        hash.update((m.checksum.len() as u64).to_le_bytes());
        hash.update(&*m.checksum);
        hash.update((sql.len() as u64).to_le_bytes());
        hash.update(sql.as_bytes());
    }
    hash.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The path of the migrated SQLite template for the current migrations,
/// `<temp>/axle-test-template-<hash>.db`, built unless it exists: a scratch file migrated by
/// `SqliteStore::connect`, written out with `VACUUM INTO` and linked into place, so
/// concurrent test processes never see a partial file.
// shortcut: templates of older migration sets stay in the temp dir; delete them by hand.
pub async fn sqlite_template() -> PathBuf {
    let hash = template_hash(&axle::store::migrate::SQLITE);
    let dir = std::env::temp_dir();
    let path = dir.join(format!("axle-test-template-{hash}.db"));
    if path.exists() {
        return path;
    }
    let scratch = sqlite_file();
    let url = format!("sqlite://{}", scratch.path().display());
    drop(
        SqliteStore::connect(&url)
            .await
            .expect("migrate the sqlite template"),
    );
    let tmp = dir.join(format!(
        "axle-test-template-{hash}.{}.tmp",
        uuid::Uuid::now_v7().simple()
    ));
    let mut conn = <sqlx::SqliteConnection as sqlx::Connection>::connect(&url)
        .await
        .expect("open the sqlite template scratch file");
    sqlx::query("VACUUM INTO ?1")
        .bind(tmp.to_string_lossy().into_owned())
        .execute(&mut conn)
        .await
        .expect("write the sqlite template");
    let _ = sqlx::Connection::close(conn).await;
    // A hard link never replaces: the first process to finish wins, and every copy (this
    // process's too) comes from its file, so all stores share one default scope id.
    match std::fs::hard_link(&tmp, &path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => panic!("move the sqlite template into place: {e}"),
    }
    let _ = std::fs::remove_file(&tmp);
    path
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
pub use pg::{
    APP_ROLE, ensure_role, pg_bare_schema, pg_store, pg_store_fresh, pg_two_scopes,
    pg_two_scopes_storage,
};

#[cfg(feature = "pg-tests")]
pub mod pg {
    use std::str::FromStr;
    use std::sync::Arc;

    use axle::config::{Backend, PgUrls};
    use axle::domain::{ScopeId, ScopeInfo};
    use axle::store::postgres::PostgresStore;
    use axle::store::{DEFAULT_SCOPE_NAME, Storage, Store, open_storage};
    use std::time::{Duration, Instant};

    use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions};
    use sqlx::{AssertSqlSafe, Connection};

    /// The role the test stores run as: no superuser, no `BYPASSRLS`, owns nothing, so
    /// row-level security applies to it. Created once per server, never dropped.
    pub const APP_ROLE: &str = "axl_test_app";

    /// Creates `role` (`NOSUPERUSER NOBYPASSRLS NOLOGIN`) unless it exists. Tests run in
    /// parallel and race on `pg_authid`, so a duplicate is not an error.
    pub async fn ensure_role(admin: &sqlx::PgPool, role: &str) {
        sqlx::query(AssertSqlSafe(format!(
            "DO $$ BEGIN
                 CREATE ROLE {role} NOSUPERUSER NOBYPASSRLS NOLOGIN;
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL;
             END $$"
        )))
        .execute(admin)
        .await
        .expect("create test role");
    }

    /// A per-test Postgres schema; `drop` removes it (the macro calls it whether or not the
    /// test body panicked). With `database` set, the schema is the template's
    /// (`TEMPLATE_SCHEMA`) in a database of this test's own, and `drop` drops that database.
    pub struct TestSchema {
        admin: PgConnectOptions,
        /// The URL of the database the schema is in.
        url: String,
        name: String,
        database: Option<String>,
    }

    impl TestSchema {
        /// A pool of its own on this test's schema, for driving raw interleavings. Its
        /// connections set `axl.scope_id` to the default scope for their whole session (when
        /// the schema is migrated that far), so raw inserts land there.
        pub async fn pool(&self) -> sqlx::PgPool {
            PgPoolOptions::new()
                .max_connections(2)
                .after_connect(|conn, _| {
                    Box::pin(async move {
                        // Before the scopes migration there is no `scopes` table: no scope.
                        let _ = sqlx::query(
                            "SELECT set_config('axl.scope_id',
                                (SELECT id::text FROM scopes WHERE name = 'default'), false)",
                        )
                        .execute(&mut *conn)
                        .await;
                        Ok(())
                    })
                })
                .connect_with(self.options())
                .await
                .expect("connect raw test pool")
        }

        /// Like `pool`, with `axl.scope_id` set to `scope` instead of the default scope.
        pub async fn pool_in(&self, scope: ScopeId) -> sqlx::PgPool {
            let scope = scope.to_string();
            PgPoolOptions::new()
                .max_connections(2)
                .after_connect(move |conn, _| {
                    let scope = scope.clone();
                    Box::pin(async move {
                        sqlx::query("SELECT set_config('axl.scope_id', $1, false)")
                            .bind(scope)
                            .execute(&mut *conn)
                            .await?;
                        Ok(())
                    })
                })
                .connect_with(self.options())
                .await
                .expect("connect raw scoped test pool")
        }

        /// Connect options on this test's schema. Their `application_name` is the schema's
        /// name (the database's, in a database of its own), so `drop` finds and ends what
        /// the test left connected.
        pub fn options(&self) -> PgConnectOptions {
            self.admin
                .clone()
                .application_name(self.label())
                // Test data need not survive a crash; commits skip the WAL flush wait.
                .options([
                    ("search_path", self.name.as_str()),
                    ("synchronous_commit", "off"),
                ])
        }

        /// Connect options on this test's schema as `role` (`SET ROLE` at connect).
        pub fn options_as(&self, role: &str) -> PgConnectOptions {
            self.admin.clone().application_name(self.label()).options([
                ("search_path", self.name.as_str()),
                ("role", role),
                ("synchronous_commit", "off"),
            ])
        }

        fn label(&self) -> &str {
            self.database.as_deref().unwrap_or(&self.name)
        }

        /// A pool of the admin role on this test's schema, with no scope set.
        pub async fn admin_pool(&self) -> sqlx::PgPool {
            PgPoolOptions::new()
                .max_connections(2)
                .connect_with(self.options())
                .await
                .expect("connect admin test pool")
        }

        /// `AXL_TEST_PG_URL` on this test's schema, plus `-c` options.
        pub fn url_with(&self, extra: &str) -> String {
            let url = &self.url;
            let sep = if url.contains('?') { '&' } else { '?' };
            format!("{url}{sep}options=-c%20search_path%3D{}{extra}", self.name)
        }

        /// The `Backend` of this test's schema: `AXL_TEST_PG_URL` with its `search_path`.
        pub fn backend(&self) -> Backend {
            Backend::Postgres(PgUrls::new(self.url_with("")))
        }

        /// The `Backend` of this test's schema as a deployment with a role split runs it:
        /// `role` serves, the admin role migrates (`AXL_MIGRATE_DATABASE_URL`).
        pub fn backend_as(&self, role: &str) -> Backend {
            Backend::Postgres(PgUrls {
                url: self.url_with(&format!("%20-c%20role%3D{role}")),
                migrate_url: Some(self.url_with("")),
            })
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        /// Drops the schema, even while something the test started still uses it: a spawned
        /// task, ticker, relay or pool the body left running. Each attempt first ends every
        /// other backend that holds or awaits a lock on the schema or one of its relations,
        /// or that a pool of this schema opened (their `application_name` is the schema's
        /// name), then drops under a `lock_timeout`; a writer that slips in between, a lost
        /// deadlock or a timed-out lock means another attempt, with backoff, up to
        /// `DROP_DEADLINE`. Only this schema's name selects backends, so another test's
        /// connections are never touched.
        pub async fn drop(self) {
            if let Some(database) = &self.database {
                let mut conn = PgConnection::connect(&base_pg_url())
                    .await
                    .expect("connect to AXL_TEST_PG_URL");
                let sql = format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE)");
                // The simple query protocol: one message, sent on the first poll (a prepared
                // statement would wait a round trip before it sends the drop).
                let dropping = sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut conn);
                // DROP DATABASE waits for a checkpoint and for every backend to absorb a
                // barrier: most of a second while other tests run. Its connections are ended
                // at once, and the server finishes the drop after this client hangs up, so the
                // test waits only long enough to report an error that comes back at once.
                match tokio::time::timeout(Duration::from_millis(20), dropping).await {
                    Ok(done) => {
                        done.unwrap_or_else(|e| panic!("drop test database {database}: {e}"));
                        let _ = conn.close().await;
                    }
                    Err(_) => drop(conn),
                }
                return;
            }
            let deadline = Instant::now() + DROP_DEADLINE;
            let mut backoff = Duration::from_millis(50);
            for attempt in 1.. {
                let left = deadline.saturating_duration_since(Instant::now());
                let outcome =
                    match tokio::time::timeout(left, drop_attempt(&self.admin, &self.name)).await {
                        Ok(outcome) => outcome,
                        Err(_) => Err(format!("attempt {attempt} did not finish in time")),
                    };
                let error = match outcome {
                    Ok(()) => return,
                    Err(error) => error,
                };
                if Instant::now() + backoff >= deadline {
                    panic!(
                        "drop test schema {}: gave up after {attempt} attempts: {error}",
                        self.name
                    );
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(1));
            }
        }
    }

    /// How long `TestSchema::drop` keeps trying before it fails the test instead of hanging.
    const DROP_DEADLINE: Duration = Duration::from_secs(60);

    /// One try at dropping schema `name` on a fresh admin connection (see `TestSchema::drop`).
    async fn drop_attempt(admin: &PgConnectOptions, name: &str) -> Result<(), String> {
        let mut conn = PgConnection::connect_with(admin)
            .await
            .map_err(|e| format!("connect: {e}"))?;
        let outcome = async {
            // A lock the drop cannot get in time means: end the new holders and try again.
            sqlx::query("SET lock_timeout = '2s'")
                .execute(&mut conn)
                .await?;
            sqlx::query("SET statement_timeout = '20s'")
                .execute(&mut conn)
                .await?;
            sqlx::query(
                "SELECT count(pg_terminate_backend(pid, 5000))
                   FROM (SELECT l.pid
                           FROM pg_locks l
                           JOIN pg_namespace n ON n.nspname = $1
                           LEFT JOIN pg_class c ON c.oid = l.relation
                          WHERE l.database IN (0, (SELECT oid FROM pg_database
                                                    WHERE datname = current_database()))
                            AND ((l.locktype = 'relation' AND c.relnamespace = n.oid)
                                 OR (l.locktype = 'object'
                                     AND l.classid = 'pg_namespace'::regclass
                                     AND l.objid = n.oid))
                         UNION
                         SELECT pid
                           FROM pg_stat_activity
                          WHERE application_name = $1
                            AND datname = current_database()) holders
                  WHERE pid <> pg_backend_pid()",
            )
            .bind(name)
            .execute(&mut conn)
            .await?;
            sqlx::query(AssertSqlSafe(format!(
                "DROP SCHEMA IF EXISTS \"{name}\" CASCADE"
            )))
            .execute(&mut conn)
            .await?;
            Ok::<(), sqlx::Error>(())
        }
        .await
        .map_err(|e| e.to_string());
        let _ = conn.close().await;
        outcome
    }

    /// The database URL `pg_bare_schema` chose for this process (see `resolve_pg_url`).
    static PG_URL: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();

    fn base_pg_url() -> String {
        std::env::var("AXL_TEST_PG_URL")
            .expect("AXL_TEST_PG_URL must be set when running with --features pg-tests")
    }

    /// The URL this process's test schemas live under: `AXL_TEST_PG_URL`, or under nextest
    /// the slot's database (see `resolve_pg_url`).
    pub fn pg_url() -> String {
        PG_URL.get().cloned().unwrap_or_else(base_pg_url)
    }

    /// Under nextest, `AXL_TEST_PG_URL` on a database of the test's slot,
    /// `axl_nextest_<slot>`, created unless it exists and kept for later runs. The
    /// migrator's advisory lock is per database, so tests in concurrent processes would
    /// otherwise queue on it. A role that may not create or use it keeps the configured one.
    async fn resolve_pg_url() -> String {
        let base = base_pg_url();
        let Ok(slot) = std::env::var("NEXTEST_TEST_GLOBAL_SLOT") else {
            return base;
        };
        let mut url = url::Url::parse(&base).expect("parse AXL_TEST_PG_URL");
        // A fixed name: short, needs no escaping, and every test schema in it is unique.
        let name = format!("axl_nextest_{slot}");
        url.set_path(&format!("/{name}"));
        let mut conn = PgConnection::connect(&base)
            .await
            .expect("connect to AXL_TEST_PG_URL");
        // None: missing. Some(false): another role's, which this one cannot use.
        let access: Option<bool> = sqlx::query_scalar(
            "SELECT has_database_privilege(oid, 'CONNECT') AND has_database_privilege(oid, 'CREATE')
               FROM pg_database WHERE datname = $1",
        )
        .bind(&name)
        .fetch_optional(&mut conn)
        .await
        .expect("look up the slot database");
        let mut usable = access.unwrap_or(true);
        if access.is_none()
            && let Err(e) = sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
                .execute(&mut conn)
                .await
        {
            let code = e.as_database_error().and_then(|d| d.code());
            match code.as_deref() {
                // Another run on the same server created it first.
                Some("42P04" | "23505") => {}
                Some("42501") => usable = false,
                _ => panic!("create the slot database {name}: {e}"),
            }
        }
        let _ = conn.close().await;
        if usable { url.into() } else { base }
    }

    /// A fresh, empty schema: created, but no migrations run.
    pub async fn pg_bare_schema() -> TestSchema {
        let url = PG_URL.get_or_init(resolve_pg_url).await.clone();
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
        TestSchema {
            admin,
            url,
            name,
            database: None,
        }
    }

    /// The schema the template database is migrated in, and so every database made from it.
    pub const TEMPLATE_SCHEMA: &str = "axl_test";

    /// The template database for the current migrations (`axl_tmpl_<hash>`), or `None` when
    /// the role may not create databases. Built once per server and migrations hash.
    static PG_TEMPLATE: tokio::sync::OnceCell<Option<String>> = tokio::sync::OnceCell::const_new();

    /// `AXL_TEST_PG_URL` on database `name`.
    fn url_of(name: &str) -> String {
        let mut url = url::Url::parse(&base_pg_url()).expect("parse AXL_TEST_PG_URL");
        url.set_path(&format!("/{name}"));
        url.into()
    }

    /// Builds the template database unless it is ready, under an advisory lock so concurrent
    /// test processes build it once: created, migrated in `TEMPLATE_SCHEMA` by the admin role
    /// with `APP_ROLE`'s grants (as `pg_store_fresh` does), then marked a template that takes
    /// no connections. Only a marked database counts as ready; an unmarked one is a build a
    /// killed process left, dropped and built again.
    // shortcut: templates of older migration sets stay on the server; drop them by hand.
    async fn pg_template() -> Option<String> {
        let mut conn = PgConnection::connect(&base_pg_url())
            .await
            .expect("connect to AXL_TEST_PG_URL");
        let may_create: bool = sqlx::query_scalar(
            "SELECT rolcreatedb OR rolsuper FROM pg_roles WHERE rolname = current_user",
        )
        .fetch_one(&mut conn)
        .await
        .expect("read the role's CREATEDB");
        if !may_create {
            let _ = conn.close().await;
            return None;
        }
        let name = format!(
            "axl_tmpl_{}",
            crate::common::template_hash(&axle::store::migrate::POSTGRES)
        );
        let ready = "SELECT datistemplate FROM pg_database WHERE datname = $1";
        let state: Option<bool> = sqlx::query_scalar(ready)
            .bind(&name)
            .fetch_optional(&mut conn)
            .await
            .expect("look up the template database");
        if state == Some(true) {
            let _ = conn.close().await;
            return Some(name);
        }
        sqlx::query("SELECT pg_advisory_lock(hashtext($1))")
            .bind(&name)
            .execute(&mut conn)
            .await
            .expect("lock the template build");
        let state: Option<bool> = sqlx::query_scalar(ready)
            .bind(&name)
            .fetch_optional(&mut conn)
            .await
            .expect("look up the template database");
        if state != Some(true) {
            let run = |sql: String| sqlx::query(AssertSqlSafe(sql));
            run(format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
                .execute(&mut conn)
                .await
                .expect("drop a half-built template");
            run(format!("CREATE DATABASE \"{name}\""))
                .execute(&mut conn)
                .await
                .expect("create the template database");
            let admin = PgConnectOptions::from_str(&url_of(&name))
                .expect("parse the template URL")
                .options([("search_path", TEMPLATE_SCHEMA)]);
            let admin_pool = PgPoolOptions::new()
                .max_connections(1)
                .connect_with(admin.clone())
                .await
                .expect("connect to the template database");
            run(format!("CREATE SCHEMA {TEMPLATE_SCHEMA}"))
                .execute(&admin_pool)
                .await
                .expect("create the template schema");
            ensure_role(&admin_pool, APP_ROLE).await;
            let runtime = PgPoolOptions::new()
                .max_connections(1)
                .connect_with(admin.options([("role", APP_ROLE)]))
                .await
                .expect("connect to the template as the test app role");
            let store = PostgresStore::from_pools(&admin_pool, runtime.clone())
                .await
                .expect("migrate the template database");
            drop(store);
            runtime.close().await;
            admin_pool.close().await;
            run(format!(
                "ALTER DATABASE \"{name}\" WITH ALLOW_CONNECTIONS false IS_TEMPLATE true"
            ))
            .execute(&mut conn)
            .await
            .expect("mark the template database");
            sqlx::query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
            )
            .bind(&name)
            .execute(&mut conn)
            .await
            .expect("end connections to the template");
        }
        let _ = conn.close().await;
        Some(name)
    }

    /// A fresh, migrated store as `APP_ROLE` in a database of its own, copied from the
    /// template database (`pg_template`), so every store of the server shares the template's
    /// default scope id. A role without `CREATEDB` gets `pg_store_fresh` instead. A test that
    /// models another server, needs the migrations to run, or drives schema teardown, takes
    /// `pg_store_fresh`.
    /// Whether `pg_store` copies the template database (false: the role may not create
    /// databases, and `pg_store` falls back to `pg_store_fresh`).
    pub async fn pg_template_available() -> bool {
        PG_TEMPLATE.get_or_init(pg_template).await.is_some()
    }

    pub async fn pg_store() -> (Arc<dyn Store>, TestSchema) {
        let Some(template) = PG_TEMPLATE.get_or_init(pg_template).await.clone() else {
            return pg_store_fresh().await;
        };
        pg_store_timed(&template).await.0
    }

    /// `pg_store` from `template`, with how long creating the database, connecting the
    /// pool and building the store took (`bench_pg_store` reads them).
    pub async fn pg_store_timed(template: &str) -> ((Arc<dyn Store>, TestSchema), [Duration; 3]) {
        let started = Instant::now();
        let database = format!("axl_test_{}", uuid::Uuid::now_v7().simple());
        let mut conn = PgConnection::connect(&base_pg_url())
            .await
            .expect("connect to AXL_TEST_PG_URL");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE DATABASE \"{database}\" TEMPLATE \"{template}\""
        )))
        .execute(&mut conn)
        .await
        .expect("create the test database from the template");
        let _ = conn.close().await;
        let url = url_of(&database);
        let schema = TestSchema {
            admin: PgConnectOptions::from_str(&url).expect("parse the test database URL"),
            url,
            name: TEMPLATE_SCHEMA.to_owned(),
            database: Some(database),
        };
        let created = Instant::now();
        let runtime = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(schema.options_as(APP_ROLE))
            .await
            .expect("connect as the test app role");
        let connected = Instant::now();
        // The template is migrated and granted, and keyed by the migrations' hash.
        let store = PostgresStore::from_migrated_pool(runtime)
            .await
            .expect("bind the test database's default scope");
        let built = Instant::now();
        (
            (Arc::new(store), schema),
            [created - started, connected - created, built - connected],
        )
    }

    /// The template database `pg_store` copies, or `None` (see `pg_template_available`).
    pub async fn pg_template_name() -> Option<String> {
        PG_TEMPLATE.get_or_init(pg_template).await.clone()
    }

    /// A fresh, migrated schema whose store runs as `APP_ROLE`: migrated by the admin role,
    /// which grants `APP_ROLE` what the server's runtime role gets.
    pub async fn pg_store_fresh() -> (Arc<dyn Store>, TestSchema) {
        let schema = pg_bare_schema().await;
        let admin = schema.admin_pool().await;
        ensure_role(&admin, APP_ROLE).await;
        let runtime = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(schema.options_as(APP_ROLE))
            .await
            .expect("connect as the test app role");
        let store = PostgresStore::from_pools(&admin, runtime)
            .await
            .expect("migrate test schema");
        admin.close().await;
        (Arc::new(store), schema)
    }

    /// The storage of a fresh schema served as `APP_ROLE`, holding two scopes: the default
    /// one (`a`) and `b`.
    pub async fn pg_two_scopes_storage() -> (Arc<dyn Storage>, ScopeInfo, ScopeInfo, TestSchema) {
        let schema = pg_bare_schema().await;
        let admin = schema.admin_pool().await;
        ensure_role(&admin, APP_ROLE).await;
        admin.close().await;
        let storage = open_storage(&schema.backend_as(APP_ROLE))
            .await
            .expect("open test storage");
        let now = time::macros::datetime!(2026-01-01 0:00 UTC);
        let a = storage
            .scope_by_name(DEFAULT_SCOPE_NAME)
            .await
            .unwrap()
            .expect("the default scope");
        let b = storage.create_scope("b", now).await.expect("scope b");
        (storage, a, b, schema)
    }

    /// Two scopes of a fresh schema, both served as `APP_ROLE`: the default one and `b`.
    pub async fn pg_two_scopes() -> (Arc<dyn Store>, Arc<dyn Store>, TestSchema) {
        let (storage, a, b, schema) = pg_two_scopes_storage().await;
        let a = storage.scope(a.id).await.unwrap().expect("scope a's store");
        let b = storage.scope(b.id).await.unwrap().expect("scope b's store");
        (a, b, schema)
    }
}
