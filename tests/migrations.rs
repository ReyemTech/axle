//! The migration directories' rules, and the sqlx behaviour they rely on.
//!
//! - `migrations/sqlite/` and `migrations/postgres/` hold the same set of versions.
//! - `0001`–`0015` are the historical sequential versions and never change. Every newer
//!   migration is named `YYYYMMDDHHMM_name.sql` (UTC), so two branches adding one each
//!   cannot pick the same number.
//! - sqlx applies every pending migration in version order, even one lower than a version
//!   already applied (proved below), so two PRs merging in the other order than their
//!   timestamps still migrate every database.

#[macro_use]
mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sqlx::migrate::Migrator;
use sqlx::sqlite::SqlitePoolOptions;

/// The last sequential version; everything after it is a timestamp.
const LAST_SEQUENTIAL: i64 = 15;

/// `version -> file name` for one directory, failing on any file that is not `<digits>_x.sql`.
fn versions(dir: &str) -> BTreeMap<i64, String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(dir);
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(&path).expect("migrations dir") {
        let name = entry
            .expect("dir entry")
            .file_name()
            .into_string()
            .expect("utf-8");
        let (prefix, rest) = name
            .split_once('_')
            .unwrap_or_else(|| panic!("{dir}/{name}: expected `<version>_<name>.sql`"));
        assert!(
            rest.ends_with(".sql")
                && rest.len() > 4
                && rest[..rest.len() - 4]
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "{dir}/{name}: expected `<version>_<snake_case_name>.sql`"
        );
        assert!(
            !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()),
            "{dir}/{name}: the version must be digits only"
        );
        let version: i64 = prefix.parse().expect("version fits i64");
        if let Some(prev) = out.insert(version, name.clone()) {
            panic!("{dir}: {prev} and {name} share version {version}");
        }
    }
    out
}

/// A plausible `YYYYMMDDHHMM` (UTC) stamp.
fn is_timestamp(prefix: &str) -> bool {
    if prefix.len() != 12 {
        return false;
    }
    let n = |a: usize, b: usize| prefix[a..b].parse::<u32>().unwrap_or(u32::MAX);
    (2026..=2100).contains(&n(0, 4))
        && (1..=12).contains(&n(4, 6))
        && (1..=31).contains(&n(6, 8))
        && n(8, 10) < 24
        && n(10, 12) < 60
}

#[test]
fn sqlite_and_postgres_hold_the_same_versions() {
    let sqlite = versions("migrations/sqlite");
    let postgres = versions("migrations/postgres");
    let only = |a: &BTreeMap<i64, String>, b: &BTreeMap<i64, String>| -> Vec<String> {
        a.iter()
            .filter(|(v, _)| !b.contains_key(v))
            .map(|(_, n)| n.clone())
            .collect()
    };
    assert!(
        sqlite.keys().eq(postgres.keys()),
        "every migration needs a twin in the other backend; only in sqlite: {:?}, only in \
         postgres: {:?}",
        only(&sqlite, &postgres),
        only(&postgres, &sqlite)
    );
    for (v, name) in &sqlite {
        assert_eq!(
            Some(name),
            postgres.get(v),
            "version {v} has different names in the two backends"
        );
    }
}

#[test]
fn new_migrations_use_timestamp_versions() {
    for dir in ["migrations/sqlite", "migrations/postgres"] {
        for (version, name) in versions(dir) {
            let prefix = name.split_once('_').expect("checked").0;
            if version <= LAST_SEQUENTIAL {
                assert_eq!(
                    prefix,
                    format!("{version:04}"),
                    "{dir}/{name}: the historical versions are 0001..=0015 and never change"
                );
            } else {
                assert!(
                    is_timestamp(prefix),
                    "{dir}/{name}: a migration after 0015 is named `YYYYMMDDHHMM_name.sql` \
                     (UTC), not a short sequential number"
                );
            }
        }
    }
}

/// A fresh scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("axl-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        Scratch(dir)
    }

    fn write(&self, name: &str, sql: &str) {
        std::fs::write(self.0.join(name), sql).expect("write migration");
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn applied(pool: &sqlx::SqlitePool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
        .fetch_all(pool)
        .await
        .expect("applied versions")
}

/// Pins the sqlx behaviour the timestamp rule depends on: a pending migration whose version
/// is lower than one already applied (a PR that merged after a later-stamped one) is applied
/// on the next run, not skipped and not an error.
#[tokio::test]
async fn a_pending_lower_version_is_still_applied() {
    let dir = Scratch::new();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");

    dir.write("0001_a.sql", "CREATE TABLE a (x INTEGER);");
    dir.write("202611282100_c.sql", "CREATE TABLE c (x INTEGER);");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("first run");
    assert_eq!(applied(&pool).await, [1, 202611282100]);

    // The branch stamped earlier merges second.
    dir.write("202611281500_b.sql", "CREATE TABLE b (x INTEGER);");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("a lower pending version is applied, not rejected");

    assert_eq!(applied(&pool).await, [1, 202611281500, 202611282100]);
    sqlx::query("INSERT INTO b (x) VALUES (1)")
        .execute(&pool)
        .await
        .expect("table b exists");

    // The opposite case does fail: a version recorded as applied that the source no longer
    // has (a migration deleted or renamed after it shipped) stops every start.
    std::fs::remove_file(dir.0.join("202611281500_b.sql")).expect("remove");
    let err = Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect_err("a missing applied version is an error");
    assert!(
        matches!(
            err,
            sqlx::migrate::MigrateError::VersionMissing(202611281500)
        ),
        "{err}"
    );
}

/// The `auto_parent` migration's version: the backfill tests build a database just before it.
const AUTO_PARENT: i64 = 202612010537;

/// A scratch copy of `migrations/<backend>/` holding the versions below `before`.
fn migrations_below(backend: &str, before: i64) -> Scratch {
    let dir = Scratch::new();
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations")
        .join(backend);
    for (version, name) in versions(&format!("migrations/{backend}")) {
        if version < before {
            std::fs::copy(src.join(&name), dir.0.join(&name)).expect("copy migration");
        }
    }
    dir
}

/// Adds the migration of `backend` with `version` to `dir`.
fn add_migration(dir: &Scratch, backend: &str, version: i64) {
    let name = versions(&format!("migrations/{backend}"))
        .remove(&version)
        .expect("migration exists");
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations")
        .join(backend)
        .join(&name);
    std::fs::copy(src, dir.0.join(&name)).expect("copy migration");
}

/// The `auto_parent` backfill marks the parents Axle created before the column existed (their
/// `created` event names the task they were created `above`), and no other task.
#[tokio::test]
async fn auto_parent_backfill_marks_existing_containers() {
    let dir = migrations_below("sqlite", AUTO_PARENT);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("earlier migrations");

    let project = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES (?, 'p', 'p', '2026-11-01T00:00:00.000000Z')",
    )
    .bind(&project)
    .execute(&pool)
    .await
    .expect("project");
    let (auto, plain) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    for (task, payload) in [
        (
            auto,
            Some(format!(r#"{{"above":"{plain}","subtask":"{plain}"}}"#)),
        ),
        (plain, None),
    ] {
        sqlx::query(
            "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
             VALUES (?, ?, 't', 'claimed', '2026-11-20T00:00:00.000000Z',
                     '2026-11-20T00:00:00.000000Z')",
        )
        .bind(task.to_string())
        .bind(&project)
        .execute(&pool)
        .await
        .expect("task");
        sqlx::query(
            "INSERT INTO task_events (id, task_id, kind, payload, created_at)
             VALUES (?, ?, 'created', ?, '2026-11-20T00:00:00.000000Z')",
        )
        .bind(uuid::Uuid::now_v7().to_string())
        .bind(task.to_string())
        .bind(payload)
        .execute(&pool)
        .await
        .expect("event");
    }

    add_migration(&dir, "sqlite", AUTO_PARENT);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("auto_parent migration");
    for (task, expected) in [(auto, true), (plain, false)] {
        let flag: bool = sqlx::query_scalar("SELECT auto_parent FROM tasks WHERE id = ?")
            .bind(task.to_string())
            .fetch_one(&pool)
            .await
            .expect("flag");
        assert_eq!(flag, expected, "{task}");
    }
}

/// `auto_parent_backfill_marks_existing_containers` on Postgres (`payload ? 'above'`).
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn auto_parent_backfill_marks_existing_containers_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", AUTO_PARENT);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("earlier migrations");
            let project = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($1, 'p', 'p', '2026-11-01T00:00:00Z')",
            )
            .bind(project)
            .execute(&pool)
            .await
            .expect("project");
            let (auto, plain) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
            for (task, payload) in [
                (
                    auto,
                    Some(serde_json::json!({ "above": plain.to_string() })),
                ),
                (plain, None),
            ] {
                sqlx::query(
                    "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
                     VALUES ($1, $2, 't', 'claimed', '2026-11-20T00:00:00Z',
                             '2026-11-20T00:00:00Z')",
                )
                .bind(task)
                .bind(project)
                .execute(&pool)
                .await
                .expect("task");
                sqlx::query(
                    "INSERT INTO task_events (id, task_id, kind, payload, created_at)
                     VALUES ($1, $2, 'created', $3, '2026-11-20T00:00:00Z')",
                )
                .bind(uuid::Uuid::now_v7())
                .bind(task)
                .bind(payload)
                .execute(&pool)
                .await
                .expect("event");
            }
            let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/postgres");
            Migrator::new(full.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("auto_parent migration");
            for (task, expected) in [(auto, true), (plain, false)] {
                let flag: bool = sqlx::query_scalar("SELECT auto_parent FROM tasks WHERE id = $1")
                    .bind(task)
                    .fetch_one(&pool)
                    .await
                    .expect("flag");
                assert_eq!(flag, expected, "{task}");
            }
        }
    })
    .await;
    pool.close().await;
    drop(dir);
    schema.drop().await;
    common::resume(outcome);
}

/// The `task_priority` migration's version: its tests build a database just before it.
const TASK_PRIORITY: i64 = 202612020524;

/// Titles the priority backfill reads, the status each task has, and the priority it must
/// get: only a bracketed `[P0]`..`[P3]` at the start (after spaces, any case) counts.
const PRIORITY_TITLES: [(&str, &str, &str); 7] = [
    ("[P0] a", "open", "urgent"),
    ("  [p1] b", "open", "high"),
    ("[P2] c", "open", "normal"),
    ("[P3] d", "open", "low"),
    ("P1: e", "open", "normal"),
    ("fix [P0] later", "open", "normal"),
    ("[P1] finished", "done", "high"),
];

/// The priority backfill maps `[P0]`..`[P3]` title prefixes once, closed tasks too, and
/// changes no title and writes no event.
#[tokio::test]
async fn priority_backfill_from_title_prefix() {
    let dir = migrations_below("sqlite", TASK_PRIORITY);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("earlier migrations");
    let project = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES (?, 'p', 'p', '2026-11-01T00:00:00.000000Z')",
    )
    .bind(&project)
    .execute(&pool)
    .await
    .expect("project");
    let mut ids = Vec::new();
    for (title, status, _) in PRIORITY_TITLES {
        let id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
             VALUES (?, ?, ?, ?, '2026-11-20T00:00:00.000000Z', '2026-11-20T00:00:00.000000Z')",
        )
        .bind(&id)
        .bind(&project)
        .bind(title)
        .bind(status)
        .execute(&pool)
        .await
        .expect("task");
        sqlx::query(
            "INSERT INTO task_events (id, task_id, kind, created_at)
             VALUES (?, ?, 'created', '2026-11-20T00:00:00.000000Z')",
        )
        .bind(uuid::Uuid::now_v7().to_string())
        .bind(&id)
        .execute(&pool)
        .await
        .expect("event");
        ids.push(id);
    }
    let events_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_events")
        .fetch_one(&pool)
        .await
        .expect("count");

    add_migration(&dir, "sqlite", TASK_PRIORITY);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("task_priority migration");
    for (id, (title, _, priority)) in ids.iter().zip(PRIORITY_TITLES) {
        let (got_title, got): (String, String) =
            sqlx::query_as("SELECT title, priority FROM tasks WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("row");
        assert_eq!(got_title, title);
        assert_eq!(got, priority, "{title}");
    }
    let events_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_events")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(events_after, events_before);
}

/// The column's `CHECK` refuses any value but the four words.
#[tokio::test]
async fn priority_check_refuses_other_values() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    sqlx::migrate!("migrations/sqlite")
        .run(&pool)
        .await
        .expect("migrations");
    let project = uuid::Uuid::now_v7().to_string();
    sqlx::query(sqlx::AssertSqlSafe(
        common::scoped_insert(
            &pool,
            "INSERT INTO projects (id, key, display_name, created_at)
             VALUES (?, 'p', 'p', '2026-11-01T00:00:00.000000Z')",
        )
        .await,
    ))
    .bind(&project)
    .execute(&pool)
    .await
    .expect("project");
    let id = uuid::Uuid::now_v7().to_string();
    sqlx::query(sqlx::AssertSqlSafe(
        common::scoped_insert(
            &pool,
            "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
             VALUES (?, ?, 't', 'open', '2026-11-20T00:00:00.000000Z',
                     '2026-11-20T00:00:00.000000Z')",
        )
        .await,
    ))
    .bind(&id)
    .bind(&project)
    .execute(&pool)
    .await
    .expect("task");
    let default: String = sqlx::query_scalar("SELECT priority FROM tasks WHERE id = ?")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .expect("priority");
    assert_eq!(default, "normal");
    let refused = sqlx::query("UPDATE tasks SET priority = 'p1' WHERE id = ?")
        .bind(&id)
        .execute(&pool)
        .await;
    assert!(refused.is_err(), "{refused:?}");
}

/// `priority_backfill_from_title_prefix` and the `CHECK` on Postgres
/// (`upper(left(ltrim(title), 4))`).
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn priority_backfill_from_title_prefix_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", TASK_PRIORITY);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("earlier migrations");
            let project = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($1, 'p', 'p', '2026-11-01T00:00:00Z')",
            )
            .bind(project)
            .execute(&pool)
            .await
            .expect("project");
            let mut ids = Vec::new();
            for (title, status, _) in PRIORITY_TITLES {
                let id = uuid::Uuid::now_v7();
                sqlx::query(
                    "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
                     VALUES ($1, $2, $3, $4, '2026-11-20T00:00:00Z', '2026-11-20T00:00:00Z')",
                )
                .bind(id)
                .bind(project)
                .bind(title)
                .bind(status)
                .execute(&pool)
                .await
                .expect("task");
                sqlx::query(
                    "INSERT INTO task_events (id, task_id, kind, created_at)
                     VALUES ($1, $2, 'created', '2026-11-20T00:00:00Z')",
                )
                .bind(uuid::Uuid::now_v7())
                .bind(id)
                .execute(&pool)
                .await
                .expect("event");
                ids.push(id);
            }
            let events_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_events")
                .fetch_one(&pool)
                .await
                .expect("count");
            let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/postgres");
            Migrator::new(full.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("task_priority migration");
            for (id, (title, _, priority)) in ids.iter().zip(PRIORITY_TITLES) {
                let (got_title, got): (String, String) =
                    sqlx::query_as("SELECT title, priority FROM tasks WHERE id = $1")
                        .bind(id)
                        .fetch_one(&pool)
                        .await
                        .expect("row");
                assert_eq!(got_title, title);
                assert_eq!(got, priority, "{title}");
            }
            let events_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_events")
                .fetch_one(&pool)
                .await
                .expect("count");
            assert_eq!(events_after, events_before);
            let refused = sqlx::query("UPDATE tasks SET priority = 'p1' WHERE id = $1")
                .bind(ids[0])
                .execute(&pool)
                .await;
            assert!(refused.is_err(), "{refused:?}");
        }
    })
    .await;
    pool.close().await;
    drop(dir);
    schema.drop().await;
    common::resume(outcome);
}

/// The `done_stage_backfill` migration's version: its tests build a database just before it.
const DONE_STAGE_BACKFILL: i64 = 202612021500;

/// Tasks the done-stage backfill reads: status, `delivery_stage`, own `task_stages` rows,
/// and the stage it must have after. Only a `done` task below its own furthest row moves.
type StageCase = (
    &'static str,
    Option<&'static str>,
    &'static [&'static str],
    Option<&'static str>,
);
const STAGE_CASES: [StageCase; 6] = [
    // A parent the release closed: shown at its derived Merged.
    (
        "done",
        Some("merged"),
        &["in_pr", "merged", "released"],
        Some("released"),
    ),
    ("done", Some("merged"), &["in_pr", "merged"], Some("merged")),
    ("done", None, &["in_pr", "released"], Some("released")),
    ("done", None, &[], None),
    // Forward only: never lowered.
    ("done", Some("deployed"), &["released"], Some("deployed")),
    // A delivering parent keeps its derived minimum.
    (
        "delivering",
        Some("merged"),
        &["merged", "released"],
        Some("merged"),
    ),
];

/// The done-stage backfill raises a done task to its own furthest stage, and nothing else.
#[tokio::test]
async fn done_stage_backfill_raises_done_tasks() {
    let dir = migrations_below("sqlite", DONE_STAGE_BACKFILL);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("earlier migrations");
    let project = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES (?, 'p', 'p', '2026-11-01T00:00:00.000000Z')",
    )
    .bind(&project)
    .execute(&pool)
    .await
    .expect("project");
    let mut ids = Vec::new();
    for (status, stage, rows, _) in STAGE_CASES {
        let id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO tasks (id, project_id, title, status, delivery_stage, created_at,
                                updated_at)
             VALUES (?, ?, 't', ?, ?, '2026-11-20T00:00:00.000000Z',
                     '2026-11-20T00:00:00.000000Z')",
        )
        .bind(&id)
        .bind(&project)
        .bind(status)
        .bind(stage)
        .execute(&pool)
        .await
        .expect("task");
        for row in rows {
            sqlx::query(
                "INSERT INTO task_stages (task_id, stage, reached_at)
                 VALUES (?, ?, '2026-11-20T00:00:00.000000Z')",
            )
            .bind(&id)
            .bind(row)
            .execute(&pool)
            .await
            .expect("stage");
        }
        ids.push(id);
    }

    add_migration(&dir, "sqlite", DONE_STAGE_BACKFILL);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("done_stage_backfill migration");
    for (id, (status, stage, rows, want)) in ids.iter().zip(STAGE_CASES) {
        let got: Option<String> =
            sqlx::query_scalar("SELECT delivery_stage FROM tasks WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("row");
        assert_eq!(got.as_deref(), want, "{status} {stage:?} {rows:?}");
    }
}

/// `done_stage_backfill_raises_done_tasks` on Postgres.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn done_stage_backfill_raises_done_tasks_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", DONE_STAGE_BACKFILL);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("earlier migrations");
            let project = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($1, 'p', 'p', '2026-11-01T00:00:00Z')",
            )
            .bind(project)
            .execute(&pool)
            .await
            .expect("project");
            let mut ids = Vec::new();
            for (status, stage, rows, _) in STAGE_CASES {
                let id = uuid::Uuid::now_v7();
                sqlx::query(
                    "INSERT INTO tasks (id, project_id, title, status, delivery_stage,
                                        created_at, updated_at)
                     VALUES ($1, $2, 't', $3, $4, '2026-11-20T00:00:00Z',
                             '2026-11-20T00:00:00Z')",
                )
                .bind(id)
                .bind(project)
                .bind(status)
                .bind(stage)
                .execute(&pool)
                .await
                .expect("task");
                for row in rows {
                    sqlx::query(
                        "INSERT INTO task_stages (task_id, stage, reached_at)
                         VALUES ($1, $2, '2026-11-20T00:00:00Z')",
                    )
                    .bind(id)
                    .bind(row)
                    .execute(&pool)
                    .await
                    .expect("stage");
                }
                ids.push(id);
            }
            let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/postgres");
            Migrator::new(full.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("done_stage_backfill migration");
            for (id, (status, stage, rows, want)) in ids.iter().zip(STAGE_CASES) {
                let got: Option<String> =
                    sqlx::query_scalar("SELECT delivery_stage FROM tasks WHERE id = $1")
                        .bind(id)
                        .fetch_one(&pool)
                        .await
                        .expect("row");
                assert_eq!(got.as_deref(), want, "{status} {stage:?} {rows:?}");
            }
        }
    })
    .await;
    pool.close().await;
    drop(dir);
    schema.drop().await;
    common::resume(outcome);
}

/// The `pr_stacks` migration's version.
const PR_STACKS: i64 = 202612020551;

/// `pr_stacks` rebuilds `task_prs` on SQLite: a one-PR row keeps every column and cursor,
/// gains `linked_at` (from `checked_at`, else the task's `updated_at`), and the task can then
/// hold a second PR.
#[tokio::test]
async fn pr_stacks_keeps_rows_and_allows_a_second_pr() {
    let dir = migrations_below("sqlite", PR_STACKS);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("earlier migrations");

    let project = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES (?, 'p', 'p', '2026-11-01T00:00:00.000000Z')",
    )
    .bind(&project)
    .execute(&pool)
    .await
    .expect("project");
    let (checked, unchecked) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    for (task, n, checked_at) in [
        (checked, 1, Some("2026-11-21T00:00:00.000000Z")),
        (unchecked, 2, None),
    ] {
        sqlx::query(
            "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
             VALUES (?, ?, 't', 'claimed', '2026-11-20T00:00:00.000000Z',
                     '2026-11-20T00:00:00.000000Z')",
        )
        .bind(task.to_string())
        .bind(&project)
        .execute(&pool)
        .await
        .expect("task");
        sqlx::query(
            "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, checked_at,
                                   review_cursor, review_comment_cursor, review_rounds)
             VALUES (?, ?, 'o/r', ?, ?, 'agent', ?, 7, 8, 2)",
        )
        .bind(task.to_string())
        .bind(&project)
        .bind(n)
        .bind(format!("https://github.com/o/r/pull/{n}"))
        .bind(checked_at)
        .execute(&pool)
        .await
        .expect("pr");
    }

    add_migration(&dir, "sqlite", PR_STACKS);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("pr_stacks migration");

    for (task, linked_at) in [
        (checked, "2026-11-21T00:00:00.000000Z"),
        (unchecked, "2026-11-20T00:00:00.000000Z"),
    ] {
        let (at, cursor, comments, rounds): (String, i64, i64, i64) = sqlx::query_as(
            "SELECT linked_at, review_cursor, review_comment_cursor, review_rounds
             FROM task_prs WHERE task_id = ?",
        )
        .bind(task.to_string())
        .fetch_one(&pool)
        .await
        .expect("row");
        assert_eq!(
            (at.as_str(), cursor, comments, rounds),
            (linked_at, 7, 8, 2)
        );
    }
    sqlx::query(
        "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, linked_at)
         VALUES (?, ?, 'o/r', 3, 'https://github.com/o/r/pull/3', 'adopted',
                 '2026-11-22T00:00:00.000000Z')",
    )
    .bind(checked.to_string())
    .bind(&project)
    .execute(&pool)
    .await
    .expect("a second PR on the same task");
    let dup = sqlx::query(
        "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, linked_at)
         VALUES (?, ?, 'o/r', 3, 'https://github.com/o/r/pull/3', 'agent',
                 '2026-11-22T00:00:00.000000Z')",
    )
    .bind(unchecked.to_string())
    .bind(&project)
    .execute(&pool)
    .await;
    assert!(dup.is_err(), "a PR still belongs to one task");
}

/// The `pr_reservations` migration's version.
const PR_RESERVATIONS: i64 = 202612021821;

/// `pr_reservations` gives each existing `pr` reservation the PR its last `pr_paths` event
/// recorded it for (the stack's current PR then), not the last-linked PR: here the top PR #3
/// was linked before its parent #1. Declared rows keep no PR.
#[tokio::test]
async fn pr_reservations_backfill_names_the_recorded_pr() {
    let dir = migrations_below("sqlite", PR_RESERVATIONS);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("earlier migrations");
    let project = uuid::Uuid::now_v7().to_string();
    let task = uuid::Uuid::now_v7().to_string();
    for sql in [
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES (?2, 'p', 'p', '2026-11-01T00:00:00.000000Z')",
        "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
         VALUES (?1, ?2, 't', 'claimed', '2026-11-20T00:00:00.000000Z',
                 '2026-11-20T00:00:00.000000Z')",
        "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, head_ref,
                               base_ref, linked_at)
         VALUES (?1, ?2, 'o/r', 3, 'https://github.com/o/r/pull/3', 'agent', 'feat/b',
                 'feat/a', '2026-11-20T01:00:00.000000Z'),
                (?1, ?2, 'o/r', 1, 'https://github.com/o/r/pull/1', 'agent', 'feat/a',
                 'main', '2026-11-20T02:00:00.000000Z')",
        "INSERT INTO task_events (id, task_id, kind, payload, created_at)
         VALUES ('e1', ?1, 'pr_paths', '{\"number\": 3, \"head_sha\": \"c3\"}',
                 '2026-11-20T03:00:00.000000Z')",
        "INSERT INTO file_reservations (task_id, source, glob, agent_id, declared_at)
         VALUES (?1, 'pr', 'src/b.rs', NULL, '2026-11-20T03:00:00.000000Z'),
                (?1, 'declared', 'src/**', NULL, '2026-11-20T03:00:00.000000Z')",
    ] {
        sqlx::query(sql)
            .bind(&task)
            .bind(&project)
            .execute(&pool)
            .await
            .expect(sql);
    }

    add_migration(&dir, "sqlite", PR_RESERVATIONS);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("pr_reservations migration");
    let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT source, glob, pr_repo, pr_number FROM file_reservations ORDER BY source",
    )
    .fetch_all(&pool)
    .await
    .expect("rows");
    assert_eq!(
        rows,
        vec![
            ("declared".into(), "src/**".into(), String::new(), 0),
            ("pr".into(), "src/b.rs".into(), "o/r".into(), 3),
        ]
    );
}

/// `pr_reservations_backfill_names_the_recorded_pr` on Postgres.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn pr_reservations_backfill_names_the_recorded_pr_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", PR_RESERVATIONS);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("earlier migrations");
            let project = uuid::Uuid::now_v7();
            let task = uuid::Uuid::now_v7();
            for sql in [
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($2, 'p', 'p', '2026-11-01T00:00:00Z')",
                "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
                 VALUES ($1, $2, 't', 'claimed', '2026-11-20T00:00:00Z', '2026-11-20T00:00:00Z')",
                "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by,
                                       head_ref, base_ref, linked_at)
                 VALUES ($1, $2, 'o/r', 3, 'https://github.com/o/r/pull/3', 'agent', 'feat/b',
                         'feat/a', '2026-11-20T01:00:00Z'),
                        ($1, $2, 'o/r', 1, 'https://github.com/o/r/pull/1', 'agent', 'feat/a',
                         'main', '2026-11-20T02:00:00Z')",
                "INSERT INTO task_events (id, task_id, kind, payload, created_at)
                 VALUES (gen_random_uuid(), $1, 'pr_paths',
                         '{\"number\": 3, \"head_sha\": \"c3\"}', '2026-11-20T03:00:00Z')",
                "INSERT INTO file_reservations (task_id, source, glob, agent_id, declared_at)
                 VALUES ($1, 'pr', 'src/b.rs', NULL, '2026-11-20T03:00:00Z'),
                        ($1, 'declared', 'src/**', NULL, '2026-11-20T03:00:00Z')",
            ] {
                sqlx::query(sql)
                    .bind(task)
                    .bind(project)
                    .execute(&pool)
                    .await
                    .expect(sql);
            }
            let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/postgres");
            Migrator::new(full.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("pr_reservations migration");
            let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
                "SELECT source, glob, pr_repo, pr_number FROM file_reservations ORDER BY source",
            )
            .fetch_all(&pool)
            .await
            .expect("rows");
            assert_eq!(
                rows,
                vec![
                    ("declared".into(), "src/**".into(), String::new(), 0),
                    ("pr".into(), "src/b.rs".into(), "o/r".into(), 3),
                ]
            );
        }
    })
    .await;
    pool.close().await;
    drop(dir);
    schema.drop().await;
    common::resume(outcome);
}

/// The `harness_channels` migration's version.
const HARNESS_CHANNELS: i64 = 202612030541;

/// `harness_channels` rebuilds SQLite's `sessions` to widen the `wake_channel` CHECK: every
/// existing column keeps its value, other tables' references still bind to the rebuilt
/// table, the new channels are accepted and an unknown one is still refused.
#[tokio::test]
async fn harness_channels_rebuild_keeps_sessions() {
    let dir = migrations_below("sqlite", HARNESS_CHANNELS);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("earlier migrations");

    let at = "2026-11-20T00:00:00.000000Z";
    let (project, token, agent, session, task) = (
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
    );
    for (sql, binds) in [
        (
            "INSERT INTO projects (id, key, display_name, created_at) VALUES (?, 'p', 'p', ?)",
            vec![project.clone(), at.into()],
        ),
        (
            "INSERT INTO tokens (id, label, hash, created_at) VALUES (?, 't', 'h', ?)",
            vec![token.clone(), at.into()],
        ),
        (
            "INSERT INTO agents (id, project_id, host, harness, created_at)
             VALUES (?, ?, 'h', 'codex', ?)",
            vec![agent.clone(), project.clone(), at.into()],
        ),
        (
            "INSERT INTO sessions (id, agent_id, token_id, started_at, last_heartbeat_at,
                                   last_tool_call_at, turn_state, turn_state_at, wake_channel,
                                   turn_reported_at)
             VALUES (?, ?, ?, ?, ?, ?, 'idle', ?, 'codex-app-server', ?)",
            vec![
                session.clone(),
                agent.clone(),
                token.clone(),
                at.into(),
                at.into(),
                at.into(),
                at.into(),
                at.into(),
            ],
        ),
        (
            "INSERT INTO tasks (id, project_id, title, status, owner_session_id, created_at,
                                updated_at)
             VALUES (?, ?, 't', 'claimed', ?, ?, ?)",
            vec![
                task.clone(),
                project.clone(),
                session.clone(),
                at.into(),
                at.into(),
            ],
        ),
    ] {
        let mut q = sqlx::query(sql);
        for b in binds {
            q = q.bind(b);
        }
        q.execute(&pool).await.expect(sql);
    }

    add_migration(&dir, "sqlite", HARNESS_CHANNELS);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("harness_channels migration");

    let row: (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT agent_id, turn_state, wake_channel, turn_reported_at, receiver_id,
                receiver_until
           FROM sessions WHERE id = ?",
    )
    .bind(&session)
    .fetch_one(&pool)
    .await
    .expect("session kept");
    assert_eq!(
        row,
        (
            agent.clone(),
            "idle".into(),
            "codex-app-server".into(),
            at.into(),
            None,
            None
        )
    );
    let owners: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks t JOIN sessions s ON s.id = t.owner_session_id",
    )
    .fetch_one(&pool)
    .await
    .expect("join");
    assert_eq!(owners, 1);
    let fk: Vec<(String, i64, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("fk check");
    assert!(fk.is_empty(), "{fk:?}");
    // References still bind to the rebuilt table, so foreign keys still hold.
    let orphan = sqlx::query(
        "INSERT INTO tasks (id, project_id, title, owner_session_id, created_at, updated_at)
         VALUES (?, ?, 'o', ?, ?, ?)",
    )
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(&project)
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(at)
    .bind(at)
    .execute(&pool)
    .await;
    assert!(
        orphan.is_err(),
        "owner_session_id still references sessions"
    );

    for channel in ["copilot-ui", "monitor", "gateway"] {
        sqlx::query("UPDATE sessions SET wake_channel = ? WHERE id = ?")
            .bind(channel)
            .bind(&session)
            .execute(&pool)
            .await
            .expect(channel);
    }
    let bogus = sqlx::query("UPDATE sessions SET wake_channel = 'bogus' WHERE id = ?")
        .bind(&session)
        .execute(&pool)
        .await;
    assert!(bogus.is_err(), "unknown channels are still refused");
}

/// The `needs_you_hides` migration's version.
const NEEDS_YOU_HIDES: i64 = 202612040432;

/// `needs_you_hides` moves each stall dismissal into a Needs you dismissal of the stalled
/// card (`stalled:<kind>:<id>`, fingerprint `before:<dismissed_at>`) and drops the old table.
#[tokio::test]
async fn needs_you_hides_take_over_stall_dismissals() {
    let dir = migrations_below("sqlite", NEEDS_YOU_HIDES);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("earlier migrations");
    let (d, t) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    sqlx::query(
        "INSERT INTO stall_dismissals (kind, target_id, dismissed_at) VALUES
            ('delegation', ?, '2026-12-01T10:00:00.000000Z'),
            ('task', ?, '2026-12-02T11:30:00.500000Z')",
    )
    .bind(d.to_string())
    .bind(t.to_string())
    .execute(&pool)
    .await
    .expect("dismissals");
    add_migration(&dir, "sqlite", NEEDS_YOU_HIDES);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("needs_you_hides migration");
    let rows: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT card_key, fingerprint, until, created_at FROM needs_you_hides ORDER BY card_key",
    )
    .fetch_all(&pool)
    .await
    .expect("hides");
    assert_eq!(
        rows,
        vec![
            (
                format!("stalled:delegation:{d}"),
                "before:2026-12-01T10:00:00.000000Z".to_string(),
                None,
                "2026-12-01T10:00:00.000000Z".to_string()
            ),
            (
                format!("stalled:task:{t}"),
                "before:2026-12-02T11:30:00.500000Z".to_string(),
                None,
                "2026-12-02T11:30:00.500000Z".to_string()
            ),
        ]
    );
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'stall_dismissals'",
    )
    .fetch_one(&pool)
    .await
    .expect("schema");
    assert_eq!(left, 0, "the old table is gone");
}

/// `needs_you_hides_take_over_stall_dismissals` on Postgres.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn needs_you_hides_take_over_stall_dismissals_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", NEEDS_YOU_HIDES);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("earlier migrations");
            let t = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO stall_dismissals (kind, target_id, dismissed_at)
                 VALUES ('task', $1, '2026-12-02T11:30:00.5Z')",
            )
            .bind(t)
            .execute(&pool)
            .await
            .expect("dismissal");
            let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/postgres");
            Migrator::new(full.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("needs_you_hides migration");
            let rows: Vec<(String, String, Option<time::OffsetDateTime>)> =
                sqlx::query_as("SELECT card_key, fingerprint, until FROM needs_you_hides")
                    .fetch_all(&pool)
                    .await
                    .expect("hides");
            assert_eq!(
                rows,
                vec![(
                    format!("stalled:task:{t}"),
                    "before:2026-12-02T11:30:00.500000Z".to_string(),
                    None
                )]
            );
            let left: Option<String> =
                sqlx::query_scalar("SELECT to_regclass('stall_dismissals')::text")
                    .fetch_one(&pool)
                    .await
                    .expect("schema");
            assert_eq!(left, None, "the old table is gone");
        }
    })
    .await;
    pool.close().await;
    drop(dir);
    schema.drop().await;
    common::resume(outcome);
}

/// The composite scope foreign keys' versions: parents, swap, validate.
const SCOPE_FK_PARENTS: i64 = 202612050229;
const SCOPE_FK_SWAP: i64 = 202612050230;
const SCOPE_FK_VALIDATE: i64 = 202612050231;

/// A row written before the composite keys that names another scope's parent fails the
/// validate step, which names the constraint, and the server does not start: the swap is
/// applied (its keys check new rows), the validate step and nothing after it is. Under a
/// superuser, and under an owner that row-level security applies to (forced), whose check
/// would otherwise see only the scope it bound.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn validate_reports_cross_scope_row() {
    validate_reports_cross_scope_row_as(None).await;
    validate_reports_cross_scope_row_as(Some("axl_test_owner")).await;
}

#[cfg(feature = "pg-tests")]
async fn validate_reports_cross_scope_row_as(owner: Option<&str>) {
    let schema = common::pg_bare_schema().await;
    let admin = schema.admin_pool().await;
    let pool = match owner {
        None => admin.clone(),
        Some(role) => {
            common::ensure_role(&admin, role).await;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER SCHEMA \"{}\" OWNER TO {role}",
                schema.name()
            )))
            .execute(&admin)
            .await
            .expect("schema owner");
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect_with(schema.options_as(role))
                .await
                .expect("connect as the owner")
        }
    };
    let dir = migrations_below("postgres", SCOPE_FK_PARENTS);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("earlier migrations");
            let a: uuid::Uuid = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
                .fetch_one(&pool)
                .await
                .expect("default scope");
            let b = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO scopes (id, name, state, created_at)
                 VALUES ($1, 'b', 'active', '2026-12-04T00:00:00Z')",
            )
            .bind(b)
            .execute(&pool)
            .await
            .expect("scope b");
            let (project, task) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
            // A's project and task, then an event in B on A's task (the single-column key
            // accepts it).
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SELECT set_config('axl.scope_id', $1, true)")
                .bind(a.to_string())
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($1, 'p', 'p', '2026-12-04T00:00:00Z')",
            )
            .bind(project)
            .execute(&mut *tx)
            .await
            .expect("project");
            sqlx::query(
                "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
                 VALUES ($1, $2, 't', 'open', '2026-12-04T00:00:00Z', '2026-12-04T00:00:00Z')",
            )
            .bind(task)
            .bind(project)
            .execute(&mut *tx)
            .await
            .expect("task");
            sqlx::query("SELECT set_config('axl.scope_id', $1, true)")
                .bind(b.to_string())
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO task_events (id, task_id, kind, created_at)
                 VALUES ($1, $2, 'created', '2026-12-04T00:00:00Z')",
            )
            .bind(uuid::Uuid::now_v7())
            .bind(task)
            .execute(&mut *tx)
            .await
            .expect("B's event on A's task");
            tx.commit().await.unwrap();

            let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/postgres");
            let err = Migrator::new(full.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect_err("validation fails");
            let text = err.to_string();
            assert!(
                matches!(err, sqlx::migrate::MigrateError::ExecuteMigration(_, v)
                    if v == SCOPE_FK_VALIDATE),
                "{text}"
            );
            assert!(text.contains("task_events_task_id_fkey"), "{text}");
            let applied: Vec<i64> = sqlx::query_scalar(
                "SELECT version FROM _sqlx_migrations WHERE version >= $1 ORDER BY 1",
            )
            .bind(SCOPE_FK_PARENTS)
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(applied, [SCOPE_FK_PARENTS, SCOPE_FK_SWAP]);
            let valid: bool = sqlx::query_scalar(
                "SELECT convalidated FROM pg_constraint
                  WHERE conname = 'task_events_task_id_fkey'
                    AND connamespace = current_schema()::regnamespace",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(!valid, "the swap's key is in place, not yet validated");
        }
    })
    .await;
    pool.close().await;
    admin.close().await;
    drop(dir);
    schema.drop().await;
    common::resume(outcome);
}
