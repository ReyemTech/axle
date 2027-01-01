//! The test stores' template databases (`common::sqlite_store`, `common::pg_store`): copies
//! of one migrated database, isolated from each other, rebuilt when a migration changes.

use std::sync::Arc;

use axle::store::Store;
use sqlx::Row;
use time::macros::datetime;

use crate::common;

/// The default scope id of the SQLite database at `file`.
async fn sqlite_scope(file: &common::TempDb) -> String {
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", file.path().display()))
        .await
        .unwrap();
    let id: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    id
}

async fn project_keys(store: &Arc<dyn Store>) -> Vec<String> {
    let mut keys: Vec<String> = store
        .list_projects()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.key)
        .collect();
    keys.sort();
    keys
}

/// Writes a project into `a` only and checks `b` does not see it.
async fn assert_isolated(a: &Arc<dyn Store>, b: &Arc<dyn Store>) {
    let before = project_keys(b).await;
    a.upsert_project(
        "github.com/acme/only-a",
        "only-a",
        datetime!(2026-12-28 9:00 UTC),
    )
    .await
    .unwrap();
    assert!(
        project_keys(a)
            .await
            .contains(&"github.com/acme/only-a".to_owned())
    );
    assert_eq!(project_keys(b).await, before, "b sees a's write");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_stores_come_from_the_template_and_are_isolated() {
    let (a, file_a) = common::sqlite_store().await;
    let (b, file_b) = common::sqlite_store().await;
    assert!(common::sqlite_template().await.exists());
    // Copies of one template share its default scope.
    assert_eq!(sqlite_scope(&file_a).await, sqlite_scope(&file_b).await);
    assert_isolated(&a, &b).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn template_copy_has_no_pending_migration() {
    let (_store, file) = common::sqlite_store().await;
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", file.path().display()))
        .await
        .unwrap();
    let applied: Vec<(i64, Vec<u8>)> = sqlx::query(
        "SELECT version, checksum FROM _sqlx_migrations WHERE success ORDER BY version",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
    .into_iter()
    .map(|r| (r.get(0), r.get(1)))
    .collect();
    pool.close().await;
    let want: Vec<(i64, Vec<u8>)> = axle::store::migrate::SQLITE
        .iter()
        .filter(|m| !m.migration_type.is_down_migration())
        .map(|m| (m.version, m.checksum.to_vec()))
        .collect();
    assert_eq!(applied, want);
}

#[test]
fn hash_changes_with_migration_sql() {
    let migrator = &*axle::store::migrate::SQLITE;
    let hash = common::template_hash(migrator);
    assert_eq!(hash, common::template_hash(migrator), "stable");
    // A patched migration: same version and checksum, other SQL.
    let last = migrator.migrations.last().unwrap().version;
    let patch = [axle::store::migrate::Patch {
        version: last,
        sql: "SELECT 1;",
    }];
    let patched = axle::store::migrate::patched(migrator, &patch);
    assert_ne!(common::template_hash(&patched), hash);
    assert_ne!(
        common::template_hash(&axle::store::migrate::POSTGRES),
        hash,
        "each backend has its own"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fresh_store_runs_real_migrations() {
    let (_template_store, copy) = common::sqlite_store().await;
    let (a, fresh) = common::sqlite_store_fresh().await;
    let (b, _other) = common::sqlite_store_fresh().await;
    // The migrations ran here: their scope migration chose a default scope of its own.
    assert_ne!(sqlite_scope(&fresh).await, sqlite_scope(&copy).await);
    assert_isolated(&a, &b).await;
}

#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_stores_come_from_the_template_and_are_isolated() {
    let (a, schema_a) = common::pg_store().await;
    let (b, schema_b) = common::pg_store().await;
    let scope = |schema: &common::pg::TestSchema| {
        let options = schema.options();
        async move {
            let pool = sqlx::PgPool::connect_with(options).await.unwrap();
            let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
                .fetch_one(&pool)
                .await
                .unwrap();
            pool.close().await;
            id
        }
    };
    let (scope_a, scope_b) = (scope(&schema_a).await, scope(&schema_b).await);
    let from_template = common::pg::pg_template_available().await;
    let outcome = common::catch_body(async move {
        if from_template {
            assert_eq!(
                scope_a, scope_b,
                "copies of one template share its default scope"
            );
        } else {
            // A role without CREATEDB: each store ran the migrations in a schema of its own.
            assert_ne!(scope_a, scope_b, "the fallback migrates each store itself");
        }
        assert_isolated(&a, &b).await;
    })
    .await;
    schema_a.drop().await;
    schema_b.drop().await;
    common::resume(outcome);
}

/// The schema objects and applied migrations of `pool`'s main database.
async fn schema_and_migrations(
    pool: &sqlx::SqlitePool,
) -> (Vec<(String, String, Option<String>)>, Vec<(i64, Vec<u8>)>) {
    let schema = sqlx::query_as(
        "SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let migrations = sqlx::query_as(
        "SELECT version, checksum FROM _sqlx_migrations WHERE success ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    (schema, migrations)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_memory_pool_matches_a_freshly_migrated_database() {
    let pool = common::sqlite_pool().await;
    // The copy is complete: opening a store on it finds nothing to migrate.
    let store: Arc<dyn Store> = Arc::new(
        axle::store::sqlite::SqliteStore::from_pool(pool.clone())
            .await
            .unwrap(),
    );
    let (_fresh_store, fresh) = common::sqlite_store_fresh().await;
    let fresh_pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", fresh.path().display()))
        .await
        .unwrap();
    let got = schema_and_migrations(&pool).await;
    assert!(!got.0.is_empty() && !got.1.is_empty());
    assert_eq!(got, schema_and_migrations(&fresh_pool).await);
    fresh_pool.close().await;
    // Each pool is a database of its own.
    let other: Arc<dyn Store> = Arc::new(
        axle::store::sqlite::SqliteStore::from_pool(common::sqlite_pool().await)
            .await
            .unwrap(),
    );
    assert_isolated(&store, &other).await;
}

/// Times `pg_store`'s phases (create the database from the template, connect the pools,
/// build the store, drop the database) over 50 stores and prints each phase's median.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "bench: cargo test --features pg-tests --test store bench_pg_store -- --ignored --nocapture"]
async fn bench_pg_store() {
    let Some(template) = common::pg::pg_template_name().await else {
        eprintln!("bench_pg_store: the role may not create databases; nothing to time");
        return;
    };
    let mut phases: [Vec<std::time::Duration>; 4] = Default::default();
    for _ in 0..50 {
        let ((store, schema), times) = common::pg::pg_store_timed(&template).await;
        drop(store);
        let dropping = std::time::Instant::now();
        schema.drop().await;
        for (phase, time) in phases
            .iter_mut()
            .zip(times.into_iter().chain([dropping.elapsed()]))
        {
            phase.push(time);
        }
    }
    for (name, mut times) in ["create", "connect", "store", "drop"]
        .into_iter()
        .zip(phases)
    {
        times.sort();
        eprintln!("bench_pg_store {name}: median {:?}", times[times.len() / 2]);
    }
}
