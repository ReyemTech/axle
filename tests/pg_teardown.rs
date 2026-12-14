//! Tearing down a test's schema while something the test started still writes to it.
//!
//! A test can leave a background writer running when its body ends: a spawned task, a ticker,
//! a relay, an outbox writer or a pruning job. `TestSchema::drop` must still remove the schema,
//! never hang on the writer's locks, never lose a deadlock to it, and never touch the
//! connections or schema of another test.
#![cfg(feature = "pg-tests")]

#[macro_use]
mod common;

use std::time::Duration;

use sqlx::{AssertSqlSafe, Connection, PgConnection};
use tokio::task::JoinHandle;

/// Generous: a healthy teardown takes well under a second, a hung one never ends.
const TEARDOWN_LIMIT: Duration = Duration::from_secs(45);

/// Whether a schema named `name` exists.
async fn schema_exists(admin: &mut PgConnection, name: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
        .bind(name)
        .fetch_one(admin)
        .await
        .unwrap()
}

/// A connection outside every test pool: through the schema's URL, so no application name.
async fn connect(schema: &common::pg::TestSchema) -> PgConnection {
    PgConnection::connect(&schema.url_with("")).await.unwrap()
}

/// Opens a transaction that takes `tables`' write lock, then sits idle in it forever.
async fn open_transaction(conn: &mut PgConnection, tables: &str) {
    sqlx::query("BEGIN").execute(&mut *conn).await.unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "LOCK TABLE {tables} IN ROW EXCLUSIVE MODE"
    )))
    .execute(&mut *conn)
    .await
    .unwrap();
}

/// Writes in a loop until its connection or schema goes away: each round takes `first`'s
/// write lock, waits a little, then takes `second`'s, the order that deadlocks against a
/// `DROP SCHEMA` that has already locked `second`. A deadlock it loses starts a new round.
fn crossing_writer(url: String, first: &'static str, second: &'static str) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(mut conn) = PgConnection::connect(&url).await else {
            return;
        };
        loop {
            let round: Result<(), sqlx::Error> = async {
                let mut tx = conn.begin().await?;
                sqlx::query(AssertSqlSafe(format!(
                    "LOCK TABLE {first} IN ROW EXCLUSIVE MODE"
                )))
                .execute(&mut *tx)
                .await?;
                sqlx::query("SELECT pg_sleep(0.02)")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(AssertSqlSafe(format!(
                    "LOCK TABLE {second} IN ROW EXCLUSIVE MODE"
                )))
                .execute(&mut *tx)
                .await?;
                tx.commit().await
            }
            .await;
            match round {
                Ok(()) => {}
                Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("40P01") => {}
                Err(_) => return,
            }
        }
    })
}

async fn drop_within_limit(schema: common::pg::TestSchema) {
    let name = schema.name().to_owned();
    tokio::time::timeout(TEARDOWN_LIMIT, schema.drop())
        .await
        .unwrap_or_else(|_| panic!("dropping {name} hung"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn teardown_ends_a_writer_idle_in_its_transaction() {
    let (_store, schema) = common::pg_store().await;
    let name = schema.name().to_owned();
    let mut admin = PgConnection::connect(&std::env::var("AXL_TEST_PG_URL").unwrap())
        .await
        .unwrap();
    let mut writer = connect(&schema).await;
    open_transaction(&mut writer, "tasks, messages").await;

    drop_within_limit(schema).await;

    assert!(!schema_exists(&mut admin, &name).await);
    assert!(
        sqlx::query("SELECT 1").execute(&mut writer).await.is_err(),
        "the writer holding the schema's locks was ended"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn teardown_wins_against_writers_that_cross_tables() {
    let (_store, schema) = common::pg_store().await;
    let name = schema.name().to_owned();
    let mut admin = PgConnection::connect(&std::env::var("AXL_TEST_PG_URL").unwrap())
        .await
        .unwrap();
    let url = schema.url_with("");
    let writers = [
        crossing_writer(url.clone(), "tasks", "messages"),
        crossing_writer(url.clone(), "messages", "tasks"),
        crossing_writer(url.clone(), "sessions", "agents"),
        crossing_writer(url, "agents", "sessions"),
    ];
    // Let every writer get going before the teardown starts.
    tokio::time::sleep(Duration::from_millis(200)).await;

    drop_within_limit(schema).await;

    assert!(!schema_exists(&mut admin, &name).await);
    for writer in writers {
        tokio::time::timeout(Duration::from_secs(10), writer)
            .await
            .expect("each writer stops once its schema is gone")
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn teardown_leaves_another_tests_schema_and_writers_alone() {
    let (_store, schema) = common::pg_store().await;
    let (_other_store, other) = common::pg_store().await;
    let name = schema.name().to_owned();
    let other_name = other.name().to_owned();
    let mut admin = PgConnection::connect(&std::env::var("AXL_TEST_PG_URL").unwrap())
        .await
        .unwrap();
    let mut writer = connect(&schema).await;
    open_transaction(&mut writer, "tasks").await;
    let mut other_writer = connect(&other).await;
    open_transaction(&mut other_writer, "tasks").await;
    let other_pool = other.pool().await;
    sqlx::query("SELECT count(*) FROM tasks")
        .execute(&other_pool)
        .await
        .unwrap();

    drop_within_limit(schema).await;

    assert!(!schema_exists(&mut admin, &name).await);
    assert!(schema_exists(&mut admin, &other_name).await);
    sqlx::query("SELECT count(*) FROM tasks")
        .execute(&mut other_writer)
        .await
        .expect("the other test's open transaction survives");
    sqlx::query("COMMIT")
        .execute(&mut other_writer)
        .await
        .unwrap();
    sqlx::query("SELECT count(*) FROM tasks")
        .execute(&other_pool)
        .await
        .expect("the other test's pool survives");
    other_pool.close().await;
    other_writer.close().await.unwrap();
    drop_within_limit(other).await;
    assert!(!schema_exists(&mut admin, &other_name).await);
}
