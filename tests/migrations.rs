//! The migration directories' rules, and the sqlx behaviour they rely on.
//!
//! - `migrations/sqlite/` and `migrations/postgres/` hold the same set of versions.
//! - `0001`–`0015` are the historical sequential versions and never change. Every newer
//!   migration is named `YYYYMMDDHHMM_name.sql` (UTC), so two branches adding one each
//!   cannot pick the same number.
//! - sqlx applies every pending migration in version order, even one lower than a version
//!   already applied (proved below), so two PRs merging in the other order than their
//!   timestamps still migrate every database.

use crate::common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axle::store::migrate::is_breaking_name;
use sqlx::SqlSafeStr;
use sqlx::migrate::Migrator;
use sqlx::sqlite::SqlitePoolOptions;

/// The last sequential version; everything after it is a timestamp.
const LAST_SEQUENTIAL: i64 = 15;
const REMOVE_FINDINGS_SETTINGS: i64 = 202612280353;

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

/// The newest migration when the expand/contract rule (AGENTS.md, "Expand and contract")
/// was written; it applies to every later version.
const LAST_BEFORE_EXPAND_CONTRACT: i64 = 202612150346;

/// What in `sql` an older axl, still serving during a rollout, would break on: a dropped or
/// renamed table or column, a changed column type, or a new `NOT NULL` without a default
/// (its inserts leave the column out). Comments are ignored.
fn breaking_changes(sql: &str) -> Vec<&'static str> {
    let code: String = sql
        .lines()
        .map(|l| l.split_once("--").map_or(l, |(code, _)| code))
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase();
    let mut found = Vec::new();
    for statement in code.split(';') {
        let s = format!(
            " {} ",
            statement.split_whitespace().collect::<Vec<_>>().join(" ")
        );
        let checks = [
            (s.contains(" DROP TABLE "), "DROP TABLE"),
            (s.contains(" DROP COLUMN "), "DROP COLUMN"),
            (s.contains(" RENAME "), "RENAME"),
            (
                s.contains(" ALTER COLUMN ") && s.contains(" TYPE "),
                "ALTER COLUMN … TYPE",
            ),
            (s.contains(" SET NOT NULL "), "SET NOT NULL"),
            (
                // Each added column on its own: one statement may add several.
                s.split(" ADD COLUMN ")
                    .skip(1)
                    .any(|c| c.contains(" NOT NULL ") && !c.contains(" DEFAULT ")),
                "ADD COLUMN … NOT NULL without DEFAULT",
            ),
        ];
        found.extend(
            checks
                .into_iter()
                .filter(|(hit, _)| *hit)
                .map(|(_, what)| what),
        );
    }
    found
}

#[test]
fn breaking_changes_finds_each_kind() {
    assert!(breaking_changes("CREATE TABLE t (x TEXT NOT NULL); -- DROP TABLE t").is_empty());
    assert!(breaking_changes("ALTER TABLE t ADD COLUMN y TEXT NOT NULL DEFAULT ''").is_empty());
    assert_eq!(
        breaking_changes(
            "ALTER TABLE t ADD COLUMN a TEXT NOT NULL DEFAULT '', ADD COLUMN b TEXT NOT NULL"
        ),
        ["ADD COLUMN … NOT NULL without DEFAULT"]
    );
    assert_eq!(
        breaking_changes(
            "DROP TABLE a; ALTER TABLE b DROP COLUMN c;\nALTER TABLE b\n  RENAME TO d;
             ALTER TABLE e ALTER COLUMN f TYPE BIGINT; ALTER TABLE e ALTER COLUMN g SET NOT NULL;
             ALTER TABLE e ADD COLUMN h TEXT NOT NULL"
        ),
        [
            "DROP TABLE",
            "DROP COLUMN",
            "RENAME",
            "ALTER COLUMN … TYPE",
            "SET NOT NULL",
            "ADD COLUMN … NOT NULL without DEFAULT"
        ]
    );
}

#[test]
fn breaking_names_are_words() {
    for name in [
        "202612200000_contract_drop_x.sql",
        "contract drop x",
        "tasks_rebuild",
        "Rebuild-it",
    ] {
        assert!(is_breaking_name(name), "{name}");
    }
    for name in [
        "202612200000_contracts.sql",
        "add contractor",
        "rebuilds",
        "x",
    ] {
        assert!(!is_breaking_name(name), "{name}");
    }
}

/// Old and new pods share the schema during a rollout, so a new migration only expands it.
/// A statement the older axl would break on belongs to a contract step (its last reader
/// shipped a release ago) or a SQLite rebuild that keeps every column, and says so with a
/// `-- axl:contract` or `-- axl:rebuild` comment and why; review checks the claim.
#[test]
fn new_migrations_only_expand_unless_marked() {
    for dir in ["migrations/sqlite", "migrations/postgres"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(dir);
        for (version, name) in versions(dir) {
            if version <= LAST_BEFORE_EXPAND_CONTRACT {
                continue;
            }
            let sql = std::fs::read_to_string(path.join(&name)).expect("read migration");
            let marked = sql.contains("-- axl:contract") || sql.contains("-- axl:rebuild");
            assert_eq!(
                marked,
                is_breaking_name(&name),
                "{dir}/{name}: a migration marked `-- axl:contract` or `-- axl:rebuild` has \
                 `contract` or `rebuild` as a word in its file name, and only such a one: an \
                 older axl refuses a database with an unknown migration named so, and \
                 tolerates any other (AGENTS.md, \"Expand and contract\")"
            );
            if marked {
                continue;
            }
            let found = breaking_changes(&sql);
            assert!(
                found.is_empty(),
                "{dir}/{name}: {found:?} breaks the axl still serving during a rollout. \
                 Expand first; drop or rename only one release after the last reader is gone, \
                 marked `-- axl:contract <why>` (AGENTS.md, \"Expand and contract\")"
            );
        }
    }
}

#[tokio::test]
async fn findings_setting_contract_migration_removes_only_old_keys() {
    let dir = migrations_below("sqlite", REMOVE_FINDINGS_SETTINGS);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("previous migrations")
        .run(&pool)
        .await
        .expect("previous schema");
    let default_scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .expect("default scope");
    for (scope, key) in [
        ("user", "findings.embeddings_provider"),
        ("user", "findings.embeddings_endpoint"),
        ("user", "findings.embeddings_model"),
        ("user", "findings.embeddings_region"),
        ("user", "knowledge.embeddings_model"),
        ("project-1", "findings.embeddings_model"),
        ("project-1", "knowledge.embeddings_model"),
    ] {
        sqlx::query(
            "INSERT INTO settings (scope_id, scope, key, value, updated_at, updated_by) \
             VALUES (?, ?, ?, 'null', '2026-12-27T00:00:00Z', 'test')",
        )
        .bind(&default_scope)
        .bind(scope)
        .bind(key)
        .execute(&pool)
        .await
        .expect("setting row");
    }
    add_migration(&dir, "sqlite", REMOVE_FINDINGS_SETTINGS);
    Migrator::new(dir.0.as_path())
        .await
        .expect("contract migration")
        .run(&pool)
        .await
        .expect("contract migration applies");
    let keys: Vec<(String, String)> =
        sqlx::query_as("SELECT scope, key FROM settings ORDER BY scope, key")
            .fetch_all(&pool)
            .await
            .expect("remaining settings");
    assert_eq!(
        keys,
        [
            (
                "project-1".to_string(),
                "knowledge.embeddings_model".to_string()
            ),
            ("user".to_string(), "knowledge.embeddings_model".to_string()),
        ]
    );
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn findings_setting_contract_migration_cleans_every_scope_under_rls() {
    const OWNER: &str = "axl_test_findings_settings_owner";
    let schema = common::pg_bare_schema().await;
    let admin = schema.admin_pool().await;
    common::ensure_role(&admin, OWNER).await;
    let name = schema.name().to_string();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER SCHEMA \"{name}\" OWNER TO {OWNER}"
    )))
    .execute(&admin)
    .await
    .expect("schema owner");
    let owner = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(schema.options_as(OWNER))
        .await
        .expect("connect as the forced-RLS owner");
    let dir = migrations_below("postgres", REMOVE_FINDINGS_SETTINGS);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let owner = owner.clone();
        let admin = admin.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("previous migrations")
                .run(&owner)
                .await
                .expect("previous schema under RLS");
            let first: uuid::Uuid =
                sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
                    .fetch_one(&owner)
                    .await
                    .expect("default scope");
            let second = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO scopes (id, name, state, created_at) \
                 VALUES ($1, 'second', 'active', '2026-12-28T00:00:00Z')",
            )
            .bind(second)
            .execute(&owner)
            .await
            .expect("second scope");
            let old_keys = [
                "findings.embeddings_provider",
                "findings.embeddings_endpoint",
                "findings.embeddings_model",
                "findings.embeddings_region",
            ];
            for scope in [first, second] {
                let mut tx = owner.begin().await.expect("seed transaction");
                sqlx::query("SELECT set_config('axl.scope_id', $1, true)")
                    .bind(scope.to_string())
                    .execute(&mut *tx)
                    .await
                    .expect("bind seed scope");
                for key in old_keys.into_iter().chain(["knowledge.embeddings_model"]) {
                    sqlx::query(
                        "INSERT INTO settings (scope_id, scope, key, value, updated_at, updated_by) \
                         VALUES ($1, 'user', $2, 'null', '2026-12-28T00:00:00Z', 'test')",
                    )
                    .bind(scope)
                    .bind(key)
                    .execute(&mut *tx)
                    .await
                    .expect("setting row");
                }
                tx.commit().await.expect("seed commit");
            }
            add_migration(&dir, "postgres", REMOVE_FINDINGS_SETTINGS);
            Migrator::new(dir.0.as_path())
                .await
                .expect("contract migration")
                .run(&owner)
                .await
                .expect("contract migration runs under forced RLS");
            let remaining: Vec<(uuid::Uuid, String)> = sqlx::query_as(
                "SELECT scope_id, key FROM settings WHERE key LIKE '%embeddings_%' \
                 ORDER BY scope_id, key",
            )
            .fetch_all(&admin)
            .await
            .expect("remaining settings");
            assert_eq!(remaining.len(), 2);
            assert!(remaining.iter().all(|(_, key)| key == "knowledge.embeddings_model"));
            assert_eq!(
                remaining.into_iter().map(|(scope, _)| scope).collect::<std::collections::BTreeSet<_>>(),
                [first, second].into_iter().collect()
            );
        }
    })
    .await;
    owner.close().await;
    admin.close().await;
    schema.drop().await;
    common::resume(outcome);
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

/// `store::migrate::run_logged` (what the stores run at every start) keeps `Migrator::run`'s
/// rules (a lower pending version is applied, a missing or changed applied one is an
/// error) and says which migration it is in, and how long each took; with nothing pending
/// it says nothing.
#[tokio::test]
async fn run_logged_keeps_the_rules_and_logs_each_migration() {
    use axle::store::migrate::{MigrationLock, run_logged};
    let dir = Scratch::new();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    let run = |pool: sqlx::SqlitePool, path: PathBuf| async move {
        let migrator = Migrator::new(path.as_path()).await.expect("source");
        let mut conn = pool.acquire().await.expect("conn");
        let mut lines = Vec::new();
        let report = run_logged(&migrator, &mut *conn, MigrationLock::Take, |l| {
            lines.push(l.to_string())
        })
        .await;
        (report, lines)
    };

    dir.write("0001_a.sql", "CREATE TABLE a (x INTEGER);");
    dir.write("202611282100_c.sql", "CREATE TABLE c (x INTEGER);");
    let (report, lines) = run(pool.clone(), dir.0.clone()).await;
    let report = report.expect("first run");
    assert_eq!(applied(&pool).await, [1, 202611282100]);
    let versions: Vec<i64> = report.applied.iter().map(|m| m.version).collect();
    assert_eq!(versions, [1, 202611282100]);
    assert_eq!(report.applied[1].description, "c");
    assert_eq!(
        lines[0],
        "axl: migrating the database: 2 pending, 0 already applied"
    );
    assert_eq!(lines[1], "axl: migration 1 a…");
    assert!(
        lines[2].starts_with("axl: migration 1 a done in "),
        "{lines:?}"
    );
    assert_eq!(lines[3], "axl: migration 202611282100 c…");
    assert!(
        lines[5].starts_with("axl: migrations done in ") && lines[5].ends_with("s (2 applied)"),
        "{lines:?}"
    );
    assert_eq!(lines.len(), 6, "{lines:?}");

    // Nothing pending: no line at all, so CLI commands that open the store stay quiet.
    let (report, lines) = run(pool.clone(), dir.0.clone()).await;
    assert!(report.expect("second run").applied.is_empty());
    assert!(lines.is_empty(), "{lines:?}");

    // A lower pending version is applied, not skipped.
    dir.write("202611281500_b.sql", "CREATE TABLE b (x INTEGER);");
    let (report, lines) = run(pool.clone(), dir.0.clone()).await;
    assert_eq!(report.expect("lower version").applied.len(), 1);
    assert_eq!(
        lines[0],
        "axl: migrating the database: 1 pending, 2 already applied"
    );
    assert_eq!(applied(&pool).await, [1, 202611281500, 202611282100]);

    // An applied migration whose file changed is an error.
    dir.write(
        "202611281500_b.sql",
        "CREATE TABLE b (x INTEGER, y INTEGER);",
    );
    let (report, _) = run(pool.clone(), dir.0.clone()).await;
    let err = report.expect_err("a changed applied migration is an error");
    assert!(
        matches!(
            err,
            sqlx::migrate::MigrateError::VersionMismatch(202611281500)
        ),
        "{err}"
    );

    // A version recorded as applied that the source no longer has is an error.
    std::fs::remove_file(dir.0.join("202611281500_b.sql")).expect("remove");
    let (report, _) = run(pool.clone(), dir.0.clone()).await;
    let err = report.expect_err("a missing applied version is an error");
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

/// The `delivery_merges` migration's version: its backfill reads every merged PR snapshot.
const DELIVERY_MERGES: i64 = 202612132230;

/// Times the `delivery_merges` backfill on Postgres at several sizes (comma-separated
/// `AXL_BENCH_SNAPSHOTS`, default `1000,2000,4000,8000` merged PRs, each with a snapshot of
/// eight changed files, a `task_prs` row and six task events), migrating once as the
/// superuser (no row-level security) and once as a role row-level security applies to,
/// as a deployment with a separate owner runs it.
///
/// `AXL_TEST_PG_URL=… cargo test --features pg-tests --test store
///  migrations::delivery_merges_backfill_timing -- --ignored --nocapture`
#[cfg(feature = "pg-tests")]
#[tokio::test]
#[ignore = "a timing run, not a check"]
async fn delivery_merges_backfill_timing() {
    let sizes: Vec<i64> = std::env::var("AXL_BENCH_SNAPSHOTS")
        .unwrap_or_else(|_| "1000,2000,4000,8000".into())
        .split(',')
        .map(|n| n.trim().parse().expect("AXL_BENCH_SNAPSHOTS: numbers"))
        .collect();
    for n in sizes {
        for rls in [false, true] {
            let (took, merges, files, followups) = time_delivery_merges(n, rls).await;
            println!(
                "delivery_merges backfill: {n} snapshots, {}: {:.2}s ({merges} merges, \
                 {files} merge files, {followups} fix-forwards)",
                if rls {
                    "row-level security"
                } else {
                    "superuser"
                },
                took.as_secs_f64()
            );
        }
    }
}

/// #429: the shipped `delivery_merges` linked fix-forwards with a plan that read every file
/// of the repo for every pair (the new tables had no statistics), more than 16 minutes for
/// a production database of 257 merges. The patched copy the server runs analyzes them
/// first. 1,000 merges and 8,000 files must migrate in seconds, as superuser and under
/// row-level security.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn delivery_merges_backfill_is_fast_postgres() {
    for rls in [false, true] {
        let (took, merges, files, followups) = time_delivery_merges(1000, rls).await;
        assert_eq!((merges, files), (1000, 8000), "rls {rls}");
        assert!(followups > 100, "fix-forwards linked: {followups}");
        assert!(
            took < std::time::Duration::from_secs(10),
            "delivery_merges took {took:?} (rls {rls})"
        );
    }
}

/// Patched copies that restructure their original's queries, each with a test proving it
/// writes the same rows as the original (`patched_delivery_merges_writes_identical_rows`).
const EQUIVALENCE_TESTED: &[(&str, i64)] = &[("sqlite", DELIVERY_MERGES)];

/// The patched copies (`store::migrate::*_PATCHES`) keep their originals' checksums, so a
/// database that applied the original still matches, and either differ from the originals
/// only by `ANALYZE` lines (and the blank line after them) or are in `EQUIVALENCE_TESTED`,
/// so their effect is the same.
#[test]
fn patched_migrations_only_add_analyze() {
    use axle::store::migrate::{POSTGRES, POSTGRES_PATCHES, SQLITE, SQLITE_PATCHES};
    for (backend, migrator, patches) in [
        ("postgres", &*POSTGRES, POSTGRES_PATCHES),
        ("sqlite", &*SQLITE, SQLITE_PATCHES),
    ] {
        for patch in patches {
            let name = versions(&format!("migrations/{backend}"))
                .remove(&patch.version)
                .expect("the patched version is shipped");
            let original = std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("migrations")
                    .join(backend)
                    .join(&name),
            )
            .expect("original");
            let copy = std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("migrations/patched")
                    .join(backend)
                    .join(&name),
            )
            .expect("patched copy under the same name");
            assert_eq!(copy, patch.sql, "{backend} {name}: the embedded copy");
            assert_ne!(
                copy, original,
                "{backend} {name}: a patch changes something"
            );
            let restructured = EQUIVALENCE_TESTED.contains(&(backend, patch.version));
            let mut kept = Vec::new();
            let mut lines = copy.lines().peekable();
            while let Some(line) = lines.next() {
                if line.trim_start().starts_with("ANALYZE ") {
                    // An added ANALYZE block may end with one blank line.
                    if !lines
                        .peek()
                        .is_some_and(|l| l.trim_start().starts_with("ANALYZE "))
                        && lines.peek().is_some_and(|l| l.trim().is_empty())
                    {
                        lines.next();
                    }
                    continue;
                }
                kept.push(line);
            }
            if !restructured {
                assert_eq!(
                    kept,
                    original.lines().collect::<Vec<_>>(),
                    "{backend} {name}: the copy only adds ANALYZE lines"
                );
            }
            let migration = migrator
                .iter()
                .find(|m| m.version == patch.version)
                .expect("patched migration");
            assert_eq!(
                migration.sql.as_str(),
                copy,
                "{backend} {name}: runs the copy"
            );
            assert_eq!(
                &*migration.checksum,
                &*sqlx::migrate::Migration::new(
                    0,
                    "".into(),
                    sqlx::migrate::MigrationType::Simple,
                    sqlx::AssertSqlSafe(original).into_sql_str(),
                    false
                )
                .checksum,
                "{backend} {name}: keeps the shipped file's checksum"
            );
        }
        // Every other migration is the shipped file, unchanged.
        let shipped = versions(&format!("migrations/{backend}"));
        assert_eq!(migrator.iter().count(), shipped.len(), "{backend}");
    }
}

/// The SQLite patched `delivery_merges` (an indexed temp table of the `auto_merged` numbers
/// instead of a scan of the repo's events per merge) writes exactly the rows the shipped
/// file writes: both run on the same seeded database of two scopes, 300 tasks each, with
/// auto-merges naming one PR, several (one in another repo, one as text) or a scalar,
/// merges from the UI, `numbers` on other kinds, a task with PRs in two repos, PRs without
/// a snapshot and snapshots without a `task_prs` row.
#[tokio::test]
async fn patched_delivery_merges_writes_identical_rows() {
    const SEED: &str = "
        INSERT INTO scopes (id, name, created_at)
        VALUES ('00000000-0000-0000-0000-000000000002', 'second', '2026-01-01T00:00:00Z');
        CREATE TEMP TABLE sc AS SELECT id, row_number() OVER (ORDER BY id) AS k FROM scopes;
        CREATE TEMP TABLE seq AS WITH RECURSIVE r(i) AS
            (SELECT 1 UNION ALL SELECT i + 1 FROM r WHERE i < 300) SELECT i FROM r;
        INSERT INTO projects (id, key, display_name, created_at, scope_id)
        SELECT 'proj-' || k || '-' || i, 'p' || k || '-' || i, 'P', '2026-01-01T00:00:00Z', id
          FROM sc, seq WHERE i <= 4;
        INSERT INTO project_delivery (project_id, repo, updated_at, scope_id)
        SELECT 'proj-' || k || '-' || i, 'Org/Repo' || i, '2026-01-01T00:00:00Z', id
          FROM sc, seq WHERE i <= 3;
        INSERT INTO tasks (id, project_id, title, created_at, updated_at, status, scope_id)
        SELECT 'task-' || k || '-' || i, 'proj-' || k || '-' || (i % 4 + 1), 't',
               '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'done', id
          FROM sc, seq;
        INSERT INTO task_events (id, task_id, kind, payload, created_at, scope_id)
        SELECT 'ev-' || k || '-' || i, 'task-' || k || '-' || i,
               CASE WHEN i % 3 = 1 THEN 'merged_from_ui' WHEN i % 5 = 2 THEN 'posted'
                    ELSE 'auto_merged' END,
               CASE WHEN i % 3 = 1 THEN json_object('number', i)
                    WHEN i % 11 = 2 THEN NULL
                    WHEN i % 9 = 0 THEN json_object('numbers',
                        json_array(i, i + 1, i + 4, CAST(i + 8 AS TEXT)))
                    WHEN i % 15 = 0 THEN json_object('numbers', i)
                    ELSE json_object('numbers', json_array(i)) END,
               '2026-06-01T00:00:00.000000Z', id
          FROM sc, seq;
        INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, head_ref,
                              base_ref, title, state, merged_at, merge_commit_sha, linked_at,
                              default_branch, scope_id)
        SELECT 'task-' || k || '-' || i, 'proj-' || k || '-' || (i % 4 + 1),
               'org/repo' || (i % 4 + 1), i, 'https://x/' || (i % 4 + 1) || '/' || i, 'agent',
               CASE WHEN i % 50 = 0 THEN 'release-plz-x' ELSE 'b' || i END,
               CASE WHEN i % 13 = 0 THEN 'master' ELSE 'main' END,
               CASE WHEN i % 3 = 1 THEN 'fix: thing ' || i ELSE 'feat: thing ' || i END,
               CASE WHEN i % 17 = 0 THEN 'open' ELSE 'merged' END,
               strftime('%Y-%m-%dT%H:%M:%f000Z', '2026-01-01', '+' || i || ' hours'), hex(i),
               '2026-01-01T00:00:00Z', CASE WHEN i % 13 = 0 THEN NULL ELSE 'main' END, id
          FROM sc, seq WHERE i % 10 <> 7;
        INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, base_ref,
                              title, state, merged_at, linked_at, default_branch, scope_id)
        SELECT 'task-' || k || '-' || i, 'proj-' || k || '-1', 'org/other', i + 1,
               'https://x/other/' || i, 'agent', 'main', 'feat: other', 'merged',
               strftime('%Y-%m-%dT%H:%M:%f000Z', '2026-01-01', '+' || i || ' hours'),
               '2026-01-01T00:00:00Z', 'main', id
          FROM sc, seq WHERE i % 18 = 0;
        INSERT INTO pr_snapshots (forge, host, repo_path, number, head_sha, base_sha, state,
                                  draft, ci, merge_state, snapshot, credential, taken_at,
                                  scope_id)
        SELECT 'github', 'github.com', 'Org/Repo' || (i % 4 + 1), i, 'h', 'b', 'merged', 0,
               'passing', 'clean',
               json_object('change', json_object(
                   'title', CASE WHEN i % 3 = 1 THEN 'fix: thing ' || i
                                 ELSE 'feat: thing ' || i END,
                   'merge_commit_sha', hex(i),
                   'merged_at', strftime('%Y-%m-%dT%H:%M:%SZ', '2026-01-01',
                                         '+' || i || ' hours'),
                   'source_branch', CASE WHEN i % 50 = 0 THEN 'release-plz-x' ELSE 'b' || i END,
                   'target_branch', 'main', 'default_branch', 'main',
                   'files', json_array(
                       json_object('path', 'src/m' || ((i * 7) % 40) || '.rs'),
                       json_object('path', 'src/m' || ((i * 7 + 13) % 40) || '.rs'),
                       json_object('path', 'Cargo.lock')))),
               'c', '2026-06-01T00:00:00Z', id
          FROM sc, seq WHERE i % 4 <> 0;
    ";
    let name = versions("migrations/sqlite")
        .remove(&DELIVERY_MERGES)
        .expect("delivery_merges");
    let original = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("migrations/sqlite")
            .join(name),
    )
    .expect("original");
    let patch = axle::store::migrate::SQLITE_PATCHES
        .iter()
        .find(|p| p.version == DELIVERY_MERGES)
        .expect("patched");
    let dir = migrations_below("sqlite", DELIVERY_MERGES);
    let mut written = Vec::new();
    for sql in [original.as_str(), patch.sql] {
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
        sqlx::raw_sql(SEED).execute(&pool).await.expect("seed");
        let mut tx = pool.begin().await.expect("begin");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await
            .expect("delivery_merges");
        tx.commit().await.expect("commit");
        let kinds: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT scope_id, merged_by_kind, count(*) FROM delivery_merges GROUP BY 1, 2",
        )
        .fetch_all(&pool)
        .await
        .expect("kinds");
        assert_eq!(kinds.len(), 6, "every kind in both scopes: {kinds:?}");
        // Each database creates its own default scope: compare it by name.
        let default: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
            .fetch_one(&pool)
            .await
            .expect("default scope");
        let mut rows = Vec::new();
        for table in ["delivery_merges", "delivery_merge_files"] {
            let columns: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT 'quote(' || name || ')' FROM pragma_table_info('{table}') ORDER BY cid"
            )))
            .fetch_all(&pool)
            .await
            .expect("columns");
            let row = columns.join(" || ',' || ");
            let mut written: Vec<String> = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(
                format!("SELECT {row} FROM {table}"),
            ))
            .fetch_all(&pool)
            .await
            .expect("rows")
            .into_iter()
            .map(|r| r.replace(&default, "default"))
            .collect();
            written.sort();
            rows.push(written);
        }
        pool.close().await;
        written.push(rows);
    }
    let [merges, files] = &written[0][..] else {
        unreachable!()
    };
    assert!(
        merges
            .iter()
            .filter(|r| r.contains("'fix_forward'"))
            .count()
            > 10,
        "fix-forwards linked"
    );
    assert!(files.len() > 500, "merge files: {}", files.len());
    assert_eq!(
        written[0], written[1],
        "the patched copy writes the same rows"
    );
}

/// One `delivery_merges` run over `n` merged PRs: the time it took and the rows it wrote.
#[cfg(feature = "pg-tests")]
async fn time_delivery_merges(n: i64, rls: bool) -> (std::time::Duration, i64, i64, i64) {
    const BENCH_ROLE: &str = "axl_bench_rls";
    let schema = common::pg_bare_schema().await;
    let dir = migrations_below("postgres", DELIVERY_MERGES);
    let path = dir.0.clone();
    let name = schema.name().to_string();
    let admin = schema.admin_pool().await;
    Migrator::new(path.as_path())
        .await
        .expect("source")
        .run(&admin)
        .await
        .expect("earlier migrations");
    // A fresh pool: its connections bind the default scope now that `scopes` exists.
    let pool = schema.pool().await;
    let project = uuid::Uuid::now_v7();
    let seed = [
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES ($1, 'bench', 'bench', '2026-09-01T00:00:00Z')",
        "INSERT INTO project_delivery (project_id, repo, updated_at)
         VALUES ($1, 'acme/r0', '2026-09-01T00:00:00Z')",
        "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
         SELECT md5('t' || i)::uuid, $1, 'task ' || i, 'done', ts, ts
           FROM generate_series(1, $2) i,
                LATERAL (SELECT timestamptz '2026-09-01' + i * interval '13 minutes' ts) x",
        "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, head_ref,
                               base_ref, default_branch, title, state, merged_at,
                               merge_commit_sha, linked_at)
         SELECT md5('t' || i)::uuid, $1, 'acme/r' || (i % 5), i,
                'https://github.com/acme/r' || (i % 5) || '/pull/' || i, 'agent',
                CASE WHEN i % 50 = 0 THEN 'release-plz-' || i ELSE 'feat/' || i END,
                'main', 'main',
                CASE WHEN i % 5 = 0 THEN 'fix: thing ' || i
                     WHEN i % 97 = 0 THEN 'Revert \"thing\"' ELSE 'feat: thing ' || i END,
                'merged', ts, md5('s' || i), ts
           FROM generate_series(1, $2) i,
                LATERAL (SELECT timestamptz '2026-09-01' + i * interval '13 minutes' ts) x",
        "INSERT INTO task_events (id, task_id, kind, payload, created_at)
         SELECT md5('e' || i || '-' || k)::uuid, md5('t' || i)::uuid,
                CASE k WHEN 1 THEN 'created' WHEN 2 THEN 'claimed' WHEN 3 THEN 'posted'
                       WHEN 4 THEN 'pr_linked' WHEN 5 THEN 'completed'
                       ELSE CASE WHEN i % 10 < 3 THEN 'auto_merged'
                                 WHEN i % 10 = 3 THEN 'merged_from_ui' ELSE 'posted' END END,
                CASE WHEN k = 6 AND i % 10 < 3 THEN jsonb_build_object('numbers', jsonb_build_array(i))
                     WHEN k = 6 AND i % 10 = 3 THEN jsonb_build_object('number', i)
                     ELSE NULL END,
                ts
           FROM generate_series(1, $2) i, generate_series(1, 6) k,
                LATERAL (SELECT timestamptz '2026-09-01' + i * interval '13 minutes' ts) x",
        "INSERT INTO pr_snapshots (forge, host, repo_path, number, head_sha, base_sha, state,
                                   draft, ci, merge_state, snapshot, credential, taken_at)
         SELECT 'github', 'github.com', 'Acme/r' || (i % 5), i, md5('h' || i), md5('b' || i),
                'merged', false, 'passing', 'clean',
                jsonb_build_object(
                    'change', jsonb_build_object(
                        'title', CASE WHEN i % 5 = 0 THEN 'fix: thing ' || i
                                      WHEN i % 97 = 0 THEN 'Revert \"thing\"'
                                      ELSE 'feat: thing ' || i END,
                        'merge_commit_sha', md5('s' || i),
                        'merged_at', ts,
                        'source_branch', CASE WHEN i % 50 = 0 THEN 'release-plz-' || i
                                              ELSE 'feat/' || i END,
                        'target_branch', 'main',
                        'default_branch', 'main',
                        'files', (SELECT jsonb_agg(jsonb_build_object(
                                      'path', 'src/f' || ((i * 7 + j * 13) % 200) || '.rs'))
                                    FROM generate_series(1, 8) j),
                        'pad', repeat(md5(i::text), 64))),
                'read', ts
           FROM generate_series(1, $2) i,
                LATERAL (SELECT timestamptz '2026-09-01' + i * interval '13 minutes' ts) x",
    ];
    for sql in seed {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(project)
            .bind(n)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("seed: {e}\n{sql}"));
    }
    sqlx::query("ANALYZE")
        .execute(&admin)
        .await
        .expect("analyze");
    add_migration(&dir, "postgres", DELIVERY_MERGES);
    let runner = if rls {
        common::ensure_role(&admin, BENCH_ROLE).await;
        for grant in [
            format!("GRANT USAGE, CREATE ON SCHEMA \"{name}\" TO {BENCH_ROLE}"),
            format!("GRANT ALL ON ALL TABLES IN SCHEMA \"{name}\" TO {BENCH_ROLE}"),
            format!("GRANT ALL ON ALL SEQUENCES IN SCHEMA \"{name}\" TO {BENCH_ROLE}"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(grant))
                .execute(&admin)
                .await
                .expect("grant");
        }
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(schema.options_as(BENCH_ROLE))
            .await
            .expect("bench role pool")
    } else {
        schema.admin_pool().await
    };
    // As the server runs it: with the patched copy (`store::migrate::POSTGRES_PATCHES`),
    // unless `AXL_BENCH_PATCHED=0` asks for the shipped file.
    let source = Migrator::new(path.as_path()).await.expect("source");
    let mut migrator = if std::env::var("AXL_BENCH_PATCHED").as_deref() == Ok("0") {
        source
    } else {
        axle::store::migrate::patched(&source, axle::store::migrate::POSTGRES_PATCHES)
    };
    // The schema is this test's own: time the migration, not a wait for the per-database
    // lock behind other tests' migrations.
    migrator.set_locking(false);
    let started = std::time::Instant::now();
    migrator
        .run(&runner)
        .await
        .expect("delivery_merges migration");
    let took = started.elapsed();
    let merges: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_merges")
        .fetch_one(&pool)
        .await
        .expect("merges");
    let files: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_merge_files")
        .fetch_one(&pool)
        .await
        .expect("files");
    let followups: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM delivery_merges WHERE followup_kind = 'fix_forward'",
    )
    .fetch_one(&pool)
    .await
    .expect("fix-forwards");
    runner.close().await;
    pool.close().await;
    admin.close().await;
    drop(dir);
    if std::env::var_os("AXL_BENCH_KEEP").is_some() {
        // For EXPLAIN by hand; drop it yourself.
        println!("kept schema {}", schema.name());
    } else {
        schema.drop().await;
    }
    (took, merges, files, followups)
}

/// #429: a migrator never queues inside Postgres behind the migration lock. While another
/// session holds it, `lock_postgres` logs who holds it and retries from the client (its
/// session is never an ungranted waiter, so a killed migrator leaves nothing behind), and
/// its session checks for a dead client every 5 s; once the lock is free it takes it.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn migration_lock_is_tried_not_queued() {
    use axle::store::migrate::{lock_postgres, postgres_lock_id, unlock_postgres};
    use std::sync::{Arc, Mutex};
    let schema = common::pg_bare_schema().await;
    let admin = schema.admin_pool().await;
    let options = schema.options();
    let outcome = common::catch_body({
        let admin = admin.clone();
        async move {
            let database: String = sqlx::query_scalar("SELECT current_database()")
                .fetch_one(&admin)
                .await
                .unwrap();
            let id = postgres_lock_id(&database);
            // Its own connection: a panic below closes it, and the lock with it.
            let mut holder = <sqlx::PgConnection as sqlx::Connection>::connect_with(&options)
                .await
                .unwrap();
            // Another migrator (a parallel test) may hold it for a moment: wait our turn.
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(id)
                .execute(&mut holder)
                .await
                .unwrap();
            let lines = Arc::new(Mutex::new(Vec::<String>::new()));
            let mut waiter = admin.acquire().await.unwrap();
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *waiter)
                .await
                .unwrap();
            let task = tokio::spawn({
                let lines = lines.clone();
                async move {
                    let got =
                        lock_postgres(&mut waiter, |l| lines.lock().unwrap().push(l.to_string()))
                            .await
                            .expect("lock");
                    (got, waiter)
                }
            });
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            let queued: i64 =
                sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted")
                    .bind(pid)
                    .fetch_one(&admin)
                    .await
                    .unwrap();
            assert_eq!(queued, 0, "the migrator never waits inside Postgres");
            {
                let lines = lines.lock().unwrap();
                assert!(!lines.is_empty(), "it says it waits");
                assert!(
                    lines[0].starts_with(
                        "axl: waiting for another migrator: the migration lock is held by backend "
                    ),
                    "{lines:?}"
                );
            }
            assert!(!task.is_finished(), "it does not take a held lock");
            sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(id)
                .execute(&mut holder)
                .await
                .unwrap();
            // Other tests migrate under the same per-database lock and may take it first.
            let (got, mut waiter) = tokio::time::timeout(std::time::Duration::from_secs(120), task)
                .await
                .expect("takes the lock once free")
                .unwrap();
            assert_eq!(got, id);
            let interval: String = sqlx::query_scalar("SHOW client_connection_check_interval")
                .fetch_one(&mut *waiter)
                .await
                .unwrap();
            assert_eq!(interval, "5s", "a dead client is noticed");
            unlock_postgres(&mut waiter, id).await.unwrap();
        }
    })
    .await;
    admin.close().await;
    schema.drop().await;
    common::resume(outcome);
}

/// `axl migrate` (the chart's init container) migrates a database whatever scopes it holds:
/// `open_store` refuses one with several, which would keep the pod from ever starting.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn migrating_a_database_with_several_scopes_succeeds() {
    let (storage, _a, _b, schema) = common::pg_two_scopes_storage().await;
    drop(storage);
    let backend = schema.backend();
    let outcome = common::catch_body(async move {
        axle::store::run_migrations(&backend)
            .await
            .expect("migrates with two scopes");
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

/// Pods starting at once on one Postgres database (each init container's `axl migrate`,
/// then each server) with a migrate/runtime role split: the migrations run once, and the
/// runtime grants run under the same lock, so concurrent `GRANT`s never collide
/// ("tuple concurrently updated"). The later rounds are restarts on a migrated schema,
/// where only the grants run.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_postgres_migrators_take_turns() {
    use common::pg::{APP_ROLE, ensure_role};
    let schema = common::pg_bare_schema().await;
    let admin = schema.admin_pool().await;
    ensure_role(&admin, APP_ROLE).await;
    let backend = schema.backend_as(APP_ROLE);
    let outcome = common::catch_body({
        let admin = admin.clone();
        async move {
            for round in 0..3 {
                let runs: Vec<_> = (0..4)
                    .map(|_| {
                        let backend = backend.clone();
                        tokio::spawn(async move { axle::store::run_migrations(&backend).await })
                    })
                    .collect();
                for run in runs {
                    run.await
                        .unwrap()
                        .unwrap_or_else(|e| panic!("round {round}: {e}"));
                }
            }
            let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
                .fetch_one(&admin)
                .await
                .unwrap();
            let known = axle::store::migrate::POSTGRES
                .iter()
                .filter(|m| !m.migration_type.is_down_migration())
                .count();
            assert_eq!(applied as usize, known, "each migration ran once");
            // The runtime role got its grants.
            axle::store::open_storage(&backend)
                .await
                .expect("serves as the runtime role");
        }
    })
    .await;
    admin.close().await;
    schema.drop().await;
    common::resume(outcome);
}

/// Two processes opening one fresh SQLite file at once (`axl serve` migrating while
/// `axl token create` starts) take turns on the migration lock: both succeed, and the
/// second finds nothing pending instead of racing the first ("table already exists").
#[tokio::test]
async fn concurrent_sqlite_migrators_take_turns() {
    let dir = Scratch::new();
    let url = format!("sqlite://{}", dir.0.join("axl.db").display());
    for round in 0..3 {
        let path = dir.0.join(format!("axl-{round}.db"));
        let url = format!("sqlite://{}", path.display());
        let backend = axle::config::Backend::Sqlite(url);
        let (a, b) = tokio::join!(
            axle::store::run_migrations(&backend),
            axle::store::run_migrations(&backend),
        );
        a.expect("first migrator");
        b.expect("second migrator");
    }
    // And a lock held elsewhere makes a migrator wait, then go on.
    let path = dir.0.join("axl.db");
    let mut lock = path.as_os_str().to_owned();
    lock.push(".migrate.lock");
    let held = std::fs::File::create(&lock).expect("lock file");
    held.lock().expect("hold the lock");
    let migrating = tokio::spawn({
        let url = url.clone();
        async move { axle::store::run_migrations(&axle::config::Backend::Sqlite(url)).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(!migrating.is_finished(), "waits while the lock is held");
    drop(held);
    tokio::time::timeout(std::time::Duration::from_secs(10), migrating)
        .await
        .expect("goes on once the lock is free")
        .unwrap()
        .expect("migrates");
}

/// Records `version` as applied under `description` in a store's `_sqlx_migrations`, as a
/// newer axl would have.
fn newer_axl_row(version: i64, description: &str) -> String {
    format!(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ({version}, '{description}', TRUE, X'00', 0)"
    )
}

/// Runs `sql` on `backend`'s database (`X'00'` is a one-byte checksum on either).
async fn exec(backend: &axle::config::Backend, sql: &str) {
    match backend {
        axle::config::Backend::Sqlite(url) => {
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(url)
                .await
                .expect("sqlite");
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
                .execute(&pool)
                .await
                .expect(sql);
            pool.close().await;
        }
        axle::config::Backend::Postgres(urls) => {
            let pool = sqlx::PgPool::connect(&urls.url).await.expect("postgres");
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql.replace("X'00'", "'\\x00'")))
                .execute(&pool)
                .await
                .expect(sql);
            pool.close().await;
        }
    }
}

/// Rolling back to an older axl, or an old pod restarting mid-rollout: a database a newer
/// axl migrated with an additive step still starts; one with a contract (or rebuild) step
/// refuses, naming it; a known migration whose checksum changed still refuses.
async fn tolerates_newer_additive_migrations(backend: axle::config::Backend) {
    axle::store::run_migrations(&backend).await.expect("fresh");
    exec(&backend, &newer_axl_row(999912312358, "add thing")).await;
    axle::store::run_migrations(&backend)
        .await
        .expect("an unknown additive migration is tolerated");

    exec(
        &backend,
        &newer_axl_row(999912312359, "contract drop thing"),
    )
    .await;
    let err = axle::store::run_migrations(&backend)
        .await
        .expect_err("an unknown contract step refuses the start")
        .to_string();
    assert!(
        err.contains(
            "migrated by a newer axl with a breaking step 999912312359 contract drop thing"
        ) && err.contains("upgrade axl, or restore the database backup"),
        "{err}"
    );
    exec(
        &backend,
        "DELETE FROM _sqlx_migrations WHERE version = 999912312359",
    )
    .await;

    exec(
        &backend,
        "UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = 1",
    )
    .await;
    let err = axle::store::run_migrations(&backend)
        .await
        .expect_err("a changed known migration still refuses the start")
        .to_string();
    assert!(
        err.contains("migration 1 was previously applied but has been modified"),
        "{err}"
    );
}

#[tokio::test]
async fn tolerates_newer_additive_migrations_sqlite() {
    let dir = Scratch::new();
    let url = format!("sqlite://{}", dir.0.join("axl.db").display());
    tolerates_newer_additive_migrations(axle::config::Backend::Sqlite(url)).await;
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn tolerates_newer_additive_migrations_postgres() {
    let schema = common::pg_bare_schema().await;
    let outcome = common::catch_body(tolerates_newer_additive_migrations(schema.backend())).await;
    schema.drop().await;
    common::resume(outcome);
}

/// The `rebuild_tasks_backlog` migration's version.
const TASKS_BACKLOG: i64 = 202612200510;

/// `rebuild_tasks_backlog` rebuilds SQLite's `tasks` to widen the `status` CHECK with
/// `backlog`: every row keeps every column, every index and both scope triggers come back,
/// references from other tables still bind, `backlog` is accepted and an unknown status is
/// still refused.
#[tokio::test]
async fn tasks_backlog_rebuild_keeps_every_row() {
    let dir = migrations_below("sqlite", TASKS_BACKLOG);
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

    let at = "2026-12-20T00:00:00.000000Z";
    let id = || uuid::Uuid::now_v7().to_string();
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .expect("the default scope");
    let (project, token, agent, session, parent, child) = (id(), id(), id(), id(), id(), id());
    for (sql, binds) in [
        (
            "INSERT INTO projects (scope_id, id, key, display_name, created_at)
             VALUES (?, ?, 'p', 'p', ?)",
            vec![scope.clone(), project.clone(), at.into()],
        ),
        (
            "INSERT INTO tokens (id, label, hash, created_at) VALUES (?, 't', 'h', ?)",
            vec![token.clone(), at.into()],
        ),
        (
            "INSERT INTO agents (scope_id, id, project_id, host, harness, created_at)
             VALUES (?, ?, ?, 'h', 'codex', ?)",
            vec![scope.clone(), agent.clone(), project.clone(), at.into()],
        ),
        (
            "INSERT INTO sessions (scope_id, id, agent_id, token_id, started_at,
                                   last_heartbeat_at, last_tool_call_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                scope.clone(),
                session.clone(),
                agent.clone(),
                token.clone(),
                at.into(),
                at.into(),
                at.into(),
            ],
        ),
        (
            "INSERT INTO tasks (scope_id, id, project_id, title, body, status, owner_session_id,
                                owner_agent_id, lease_expires_at, lease_ttl_secs, lease_epoch,
                                eligible_harness, eligible_host, created_by_agent_id,
                                created_by_session_id, token_id, created_at, updated_at,
                                version, requires_plan, plan_state, sanctioned, request_depth,
                                request_chain, request_dedupe_key, delivery_stage, auto_parent,
                                priority, pushed_branch, pushed_head, pushed_unpushed,
                                pushed_session, pushed_at, rank, size, requirements_json)
             VALUES (?, ?, ?, 'parent', 'b', 'claimed', ?, ?, ?, 60, 3, 'codex', 'h', ?, ?, ?,
                     ?, ?, 7, 1, 'approved', 1, 2, '[\"x\"]', 'k', 'in_pr', 1, 'high',
                     'feat/x', 'abc', 0, 's', ?, 'V', 'L', '[\"rust\"]')",
            vec![
                scope.clone(),
                parent.clone(),
                project.clone(),
                session.clone(),
                agent.clone(),
                at.into(),
                agent.clone(),
                session.clone(),
                token.clone(),
                at.into(),
                at.into(),
                at.into(),
            ],
        ),
        (
            "INSERT INTO tasks (scope_id, id, project_id, parent_id, title, status, created_at,
                                updated_at, block_reason, blocked_at, waiting_kind,
                                waiting_task_id, waiting_text, unblock_text, waiting_until,
                                origin_task_id, done_at, acked_at)
             VALUES (?, ?, ?, ?, 'child', 'blocked', ?, ?, 'r', ?, 'task', ?, NULL, 'u',
                     'released', ?, NULL, NULL)",
            vec![
                scope.clone(),
                child.clone(),
                project.clone(),
                parent.clone(),
                at.into(),
                at.into(),
                at.into(),
                parent.clone(),
                parent.clone(),
            ],
        ),
        (
            "INSERT INTO task_events (scope_id, id, task_id, kind, created_at)
             VALUES (?, ?, ?, 'created', ?)",
            vec![scope.clone(), id(), child.clone(), at.into()],
        ),
    ] {
        let mut q = sqlx::query(sql);
        for b in binds {
            q = q.bind(b);
        }
        q.execute(&pool).await.expect(sql);
    }

    // Every column of every row, as SQL literals, and the table's indexes and triggers.
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('tasks')")
        .fetch_all(&pool)
        .await
        .expect("columns");
    let rows_sql = format!(
        "SELECT {} FROM tasks ORDER BY id",
        columns
            .iter()
            .map(|c| format!("quote({c})"))
            .collect::<Vec<_>>()
            .join(" || '|' || ")
    );
    let schema_sql = "SELECT type || ' ' || name FROM sqlite_master
                       WHERE tbl_name = 'tasks' AND type IN ('index', 'trigger') ORDER BY name";
    let rows_before: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(rows_sql.clone()))
        .fetch_all(&pool)
        .await
        .expect("rows");
    let schema_before: Vec<String> = sqlx::query_scalar(schema_sql)
        .fetch_all(&pool)
        .await
        .expect("schema");

    add_migration(&dir, "sqlite", TASKS_BACKLOG);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("rebuild migration");

    let columns_after: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('tasks')")
            .fetch_all(&pool)
            .await
            .expect("columns");
    assert_eq!(
        columns_after, columns,
        "a pure copy: the same columns, in order"
    );
    let rows_after: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(rows_sql.clone()))
        .fetch_all(&pool)
        .await
        .expect("rows");
    assert_eq!(rows_after, rows_before);
    assert_eq!(rows_after.len(), 2);
    let schema_after: Vec<String> = sqlx::query_scalar(schema_sql)
        .fetch_all(&pool)
        .await
        .expect("schema");
    assert_eq!(
        schema_after, schema_before,
        "every index and trigger is back"
    );
    let fk: Vec<(String, i64, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("fk check");
    assert!(fk.is_empty(), "{fk:?}");
    let joined: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM task_events e JOIN tasks t ON t.id = e.task_id")
            .fetch_one(&pool)
            .await
            .expect("join");
    assert_eq!(joined, 1);

    sqlx::query("UPDATE tasks SET status = 'backlog' WHERE id = ?")
        .bind(&child)
        .execute(&pool)
        .await
        .expect("backlog is a status");
    assert!(
        sqlx::query("UPDATE tasks SET status = 'parked' WHERE id = ?")
            .bind(&child)
            .execute(&pool)
            .await
            .is_err(),
        "an unknown status is still refused"
    );
    assert!(
        sqlx::query(
            "INSERT INTO tasks (id, project_id, title, created_at, updated_at)
             VALUES ('x', ?, 't', ?, ?)",
        )
        .bind(&project)
        .bind(at)
        .bind(at)
        .execute(&pool)
        .await
        .is_err(),
        "the scope trigger still requires a scope"
    );
}

/// The `project_findings_doc_rebuild` migration's version.
const FINDINGS_DOC_REBUILD: i64 = 202612200514;

/// Every row of `table`, each as its columns `quote()`d (blobs too), in rowid order: what a
/// rebuild must keep.
async fn rows_of(pool: &sqlx::SqlitePool, table: &str) -> Vec<String> {
    let cols: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
    )))
    .fetch_all(pool)
    .await
    .expect("columns");
    let expr = cols
        .iter()
        .map(|c| format!("quote({c})"))
        .collect::<Vec<_>>()
        .join(" || ',' || ");
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {expr} FROM {table} ORDER BY rowid"
    )))
    .fetch_all(pool)
    .await
    .expect("rows")
}

/// `project_findings_doc_rebuild` rebuilds SQLite's `project_findings` to widen the kind
/// CHECK to `doc`: every row keeps every column, the history still references the rebuilt
/// table, both scope triggers and both indexes are back, `doc` is accepted and an unknown
/// kind still refused.
#[tokio::test]
async fn findings_doc_rebuild_keeps_every_row() {
    let dir = migrations_below("sqlite", FINDINGS_DOC_REBUILD);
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
    let at = "2026-12-18T09:00:00.000000Z";
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes")
        .fetch_one(&pool)
        .await
        .expect("the default scope");
    let (project, agent, a, b) = (
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
    );
    for (sql, binds) in [
        (
            "INSERT INTO projects (scope_id, id, key, display_name, created_at)
             VALUES (?, ?, 'p', 'p', ?)",
            vec![scope.clone(), project.clone(), at.into()],
        ),
        (
            "INSERT INTO agents (scope_id, id, project_id, host, harness, created_at)
             VALUES (?, ?, ?, 'h', 'codex', ?)",
            vec![scope.clone(), agent.clone(), project.clone(), at.into()],
        ),
        (
            "INSERT INTO project_findings
                    (scope_id, id, project_id, kind, title, body, evidence, paths, symbol,
                     fold_key, tags, status, pinned, author_agent_id, created_at, updated_at,
                     search, embedding, embedding_model, embedding_dim)
             VALUES (?, ?, ?, 'patch_summary', 't', 'b', '#1', '[\"a.rs\"]', 's', 'a.rs#s',
                     '[\"ci\"]', 'open', 1, ?, ?, ?, 't\nb', X'0000803F', 'openai:m', 1)",
            vec![
                scope.clone(),
                a.clone(),
                project.clone(),
                agent.clone(),
                at.into(),
                at.into(),
            ],
        ),
        (
            "INSERT INTO project_findings
                    (scope_id, id, project_id, kind, title, status, superseded_by, created_at,
                     updated_at)
             VALUES (?, ?, ?, 'failed', 'f', 'superseded', ?, ?, ?)",
            vec![
                scope.clone(),
                b.clone(),
                project.clone(),
                a.clone(),
                at.into(),
                at.into(),
            ],
        ),
        (
            "INSERT INTO project_finding_events (scope_id, finding_id, seq, event, previous,
                                                 agent_id, at)
             VALUES (?, ?, 1, 'posted', NULL, ?, ?)",
            vec![scope.clone(), a.clone(), agent.clone(), at.into()],
        ),
    ] {
        let mut q = sqlx::query(sql);
        for v in binds {
            q = q.bind(v);
        }
        q.execute(&pool).await.expect(sql);
    }
    let findings = rows_of(&pool, "project_findings").await;
    let events = rows_of(&pool, "project_finding_events").await;
    assert_eq!(findings.len(), 2);

    add_migration(&dir, "sqlite", FINDINGS_DOC_REBUILD);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("project_findings_doc_rebuild migration");

    assert_eq!(rows_of(&pool, "project_findings").await, findings);
    assert_eq!(rows_of(&pool, "project_finding_events").await, events);
    let objects: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE tbl_name = 'project_findings'
            AND type IN ('index', 'trigger') AND sql IS NOT NULL ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .expect("schema");
    assert_eq!(
        objects,
        [
            "project_findings_list",
            "project_findings_open_fold",
            "project_findings_scope_fixed",
            "project_findings_scope_required",
        ]
    );
    let fk: Vec<(String, i64, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("fk check");
    assert!(fk.is_empty(), "{fk:?}");
    // The history still references the rebuilt table.
    let orphan = sqlx::query(
        "INSERT INTO project_finding_events (scope_id, finding_id, seq, event, at)
         VALUES (?, ?, 1, 'posted', ?)",
    )
    .bind(&scope)
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(at)
    .execute(&pool)
    .await;
    assert!(
        orphan.is_err(),
        "finding_id still references project_findings"
    );
    let insert = |kind: &'static str, scope: String| {
        let pool = pool.clone();
        let project = project.clone();
        async move {
            sqlx::query(
                "INSERT INTO project_findings (scope_id, id, project_id, kind, title, status,
                                               created_at, updated_at)
                 VALUES (?, ?, ?, ?, 'd', 'open', ?, ?)",
            )
            .bind(scope)
            .bind(uuid::Uuid::now_v7().to_string())
            .bind(project)
            .bind(kind)
            .bind(at)
            .bind(at)
            .execute(&pool)
            .await
        }
    };
    insert("doc", scope.clone()).await.expect("a doc");
    assert!(
        insert("bogus", scope.clone()).await.is_err(),
        "unknown kinds are still refused"
    );
    assert!(
        insert("doc", String::new()).await.is_err(),
        "the scope is still required"
    );
}

/// The `rebuild_token_kinds` migration's version.
const TOKEN_KINDS_REBUILD: i64 = 202612232350;

/// `rebuild_token_kinds` rebuilds SQLite's `tokens` and `enrollments` to widen the kind and
/// purpose CHECKs with `operator`: every row of both (and of the tables that reference
/// them) keeps every column, the indexes and both enrollment scope triggers are back, the
/// references still bind, `operator` is accepted and an unknown kind is still refused.
#[tokio::test]
async fn token_kinds_rebuild_keeps_every_row() {
    let dir = migrations_below("sqlite", TOKEN_KINDS_REBUILD);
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

    let at = "2026-12-23T00:00:00.000000Z";
    let later = "2026-12-24T00:00:00.000000Z";
    let id = || uuid::Uuid::now_v7().to_string();
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .expect("the default scope");
    let (project, old, new, node, run, agent, session) = (id(), id(), id(), id(), id(), id(), id());
    for (sql, binds) in [
        (
            "INSERT INTO projects (scope_id, id, key, display_name, created_at)
             VALUES (?, ?, 'p', 'p', ?)",
            vec![scope.clone(), project.clone(), at.into()],
        ),
        (
            "INSERT INTO tokens (id, label, hash, created_at, last_used_at, revoked_at, kind)
             VALUES (?, 'old', 'h1', ?, ?, ?, 'agent')",
            vec![old.clone(), at.into(), at.into(), later.into()],
        ),
        (
            "INSERT INTO tokens (id, label, hash, created_at) VALUES (?, 'new', 'h2', ?)",
            vec![new.clone(), at.into()],
        ),
        (
            "UPDATE tokens SET replaced_by = ? WHERE id = ?",
            vec![new.clone(), old.clone()],
        ),
        (
            "INSERT INTO tokens (id, label, hash, created_at, kind) VALUES (?, 'n', 'h3', ?, 'node')",
            vec![node.clone(), at.into()],
        ),
        (
            "INSERT INTO tokens (id, label, hash, created_at, kind, expires_at)
             VALUES (?, 'r', 'h4', ?, 'run', ?)",
            vec![run.clone(), at.into(), later.into()],
        ),
        (
            "INSERT INTO token_grants (token_id, scope_id, granted_at) VALUES (?, ?, ?)",
            vec![new.clone(), scope.clone(), at.into()],
        ),
        (
            "INSERT INTO token_grants (token_id, scope_id, granted_at) VALUES (?, ?, ?)",
            vec![node.clone(), scope.clone(), at.into()],
        ),
        (
            "INSERT INTO enrollments (scope_id, id, kind, secret_hash, user_code_hash, label,
                                      host, status, token_id, created_at, expires_at,
                                      approved_at, requester_ip, last_polled_at, purpose)
             VALUES (?, ?, 'device', 's1', 'u1', 'mac', 'mac', 'consumed', ?, ?, ?, ?,
                     '10.0.0.1', ?, 'agent')",
            vec![
                scope.clone(),
                id(),
                new.clone(),
                at.into(),
                later.into(),
                at.into(),
                at.into(),
            ],
        ),
        (
            "INSERT INTO enrollments (scope_id, id, kind, secret_hash, label, host, status,
                                      token_id, created_at, expires_at, purpose)
             VALUES (?, ?, 'code', 's2', 'mini', 'mini', 'consumed', ?, ?, ?, 'node')",
            vec![scope.clone(), id(), node.clone(), at.into(), later.into()],
        ),
        (
            "INSERT INTO enrollments (scope_id, id, kind, secret_hash, label, host, status,
                                      created_at, expires_at)
             VALUES (?, ?, 'code', 's3', 'spare', '', 'pending', ?, ?)",
            vec![scope.clone(), id(), at.into(), later.into()],
        ),
        (
            "INSERT INTO agents (scope_id, id, project_id, host, harness, created_at)
             VALUES (?, ?, ?, 'h', 'codex', ?)",
            vec![scope.clone(), agent.clone(), project.clone(), at.into()],
        ),
        (
            "INSERT INTO sessions (scope_id, id, agent_id, token_id, started_at,
                                   last_heartbeat_at, last_tool_call_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                scope.clone(),
                session.clone(),
                agent.clone(),
                new.clone(),
                at.into(),
                at.into(),
                at.into(),
            ],
        ),
        (
            "INSERT INTO fleet_nodes (scope_id, id, name, token_id, created_at)
             VALUES (?, ?, 'mini', ?, ?)",
            vec![scope.clone(), id(), node.clone(), at.into()],
        ),
    ] {
        let mut q = sqlx::query(sql);
        for b in binds {
            q = q.bind(b);
        }
        q.execute(&pool).await.expect(sql);
    }

    const TABLES: [&str; 5] = [
        "tokens",
        "enrollments",
        "token_grants",
        "sessions",
        "fleet_nodes",
    ];
    let columns = |table: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
                "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
            )))
            .fetch_all(&pool)
            .await
            .expect("columns")
        }
    };
    let schema_sql = "SELECT type || ' ' || name || ' ' || COALESCE(sql, '') FROM sqlite_master
                       WHERE tbl_name IN ('tokens', 'enrollments') AND type IN ('index', 'trigger')
                       ORDER BY name";
    let mut before = Vec::new();
    for t in TABLES {
        before.push((columns(t).await, rows_of(&pool, t).await));
    }
    let schema_before: Vec<String> = sqlx::query_scalar(schema_sql)
        .fetch_all(&pool)
        .await
        .expect("schema");

    add_migration(&dir, "sqlite", TOKEN_KINDS_REBUILD);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("rebuild migration");

    for (t, (cols, rows)) in TABLES.iter().zip(&before) {
        assert_eq!(
            &columns(t).await,
            cols,
            "{t}: a pure copy, columns in order"
        );
        assert_eq!(&rows_of(&pool, t).await, rows, "{t}: every row kept");
    }
    assert_eq!(before[0].1.len(), 4);
    assert_eq!(before[1].1.len(), 3);
    let schema_after: Vec<String> = sqlx::query_scalar(schema_sql)
        .fetch_all(&pool)
        .await
        .expect("schema");
    assert_eq!(
        schema_after, schema_before,
        "every index and trigger is back"
    );
    let fk: Vec<(String, i64, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("fk check");
    assert!(fk.is_empty(), "{fk:?}");
    let joined: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sessions s JOIN tokens t ON t.id = s.token_id
          JOIN enrollments e ON e.token_id = t.id",
    )
    .fetch_one(&pool)
    .await
    .expect("join");
    assert_eq!(joined, 1);

    sqlx::query(
        "INSERT INTO tokens (id, label, hash, created_at, kind) VALUES (?, 'p', 'h5', ?, 'operator')",
    )
    .bind(id())
    .bind(at)
    .execute(&pool)
    .await
    .expect("operator is a kind");
    assert!(
        sqlx::query(
            "INSERT INTO tokens (id, label, hash, created_at, kind) VALUES (?, 'x', 'h6', ?, 'robot')",
        )
        .bind(id())
        .bind(at)
        .execute(&pool)
        .await
        .is_err(),
        "an unknown kind is still refused"
    );
    sqlx::query(
        "INSERT INTO enrollments (scope_id, id, kind, secret_hash, label, host, status,
                                  created_at, expires_at, purpose)
         VALUES (?, ?, 'code', 's4', 'phone', '', 'pending', ?, ?, 'operator')",
    )
    .bind(&scope)
    .bind(id())
    .bind(at)
    .bind(later)
    .execute(&pool)
    .await
    .expect("operator is a purpose");
    assert!(
        sqlx::query(
            "INSERT INTO enrollments (id, kind, secret_hash, label, host, status, created_at,
                                      expires_at)
             VALUES (?, 'code', 's5', 'x', '', 'pending', ?, ?)",
        )
        .bind(id())
        .bind(at)
        .bind(later)
        .execute(&pool)
        .await
        .is_err(),
        "the scope trigger still requires a scope"
    );
}

/// The `task_sizing` migration's version: its tests build a database just before it.
const TASK_SIZING: i64 = 202612171130;

/// Tasks written before `task_sizing` read as size `M` with no requirements once it runs
/// (spec acceptance 2), through the store as well as in SQL, and stay claimable.
#[tokio::test]
async fn task_sizing_defaults_existing_tasks_to_m() {
    let dir = migrations_below("sqlite", TASK_SIZING);
    let file = common::sqlite_file();
    let url = format!("sqlite://{}", file.path().display());
    let options = <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(&url)
        .expect("url")
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("earlier migrations");
    let at = "2026-12-17T00:00:00.000000Z";
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .expect("the default scope");
    let (project, task) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    sqlx::query(
        "INSERT INTO projects (scope_id, id, key, display_name, created_at)
         VALUES (?, ?, 'p', 'p', ?)",
    )
    .bind(&scope)
    .bind(project.to_string())
    .bind(at)
    .execute(&pool)
    .await
    .expect("project");
    sqlx::query(
        "INSERT INTO tasks (scope_id, id, project_id, title, status, created_at, updated_at)
         VALUES (?, ?, ?, 'legacy', 'open', ?, ?)",
    )
    .bind(&scope)
    .bind(task.to_string())
    .bind(project.to_string())
    .bind(at)
    .bind(at)
    .execute(&pool)
    .await
    .expect("task");
    pool.close().await;

    // Opening the store runs `task_sizing` and every later migration.
    let store = axle::store::sqlite::SqliteStore::connect(&url)
        .await
        .expect("store");
    let read = axle::store::Store::get_task(&store, task.into())
        .await
        .expect("read")
        .expect("the legacy task");
    assert_eq!(read.size, axle::store::TaskSize::M);
    assert!(read.requirements.is_empty());
    assert_eq!(read.status, axle::domain::TaskStatus::Open);
}

/// `task_sizing_defaults_existing_tasks_to_m` on Postgres: the same defaults in SQL.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn task_sizing_defaults_existing_tasks_to_m_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", TASK_SIZING);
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
            let scope: uuid::Uuid =
                sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
                    .fetch_one(&pool)
                    .await
                    .expect("default scope");
            let (project, task) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SELECT set_config('axl.scope_id', $1, true)")
                .bind(scope.to_string())
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($1, 'p', 'p', '2026-12-17T00:00:00Z')",
            )
            .bind(project)
            .execute(&mut *tx)
            .await
            .expect("project");
            sqlx::query(
                "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at)
                 VALUES ($1, $2, 'legacy', 'open', '2026-12-17T00:00:00Z',
                         '2026-12-17T00:00:00Z')",
            )
            .bind(task)
            .bind(project)
            .execute(&mut *tx)
            .await
            .expect("task");
            tx.commit().await.unwrap();

            let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/postgres");
            Migrator::new(full.as_path())
                .await
                .expect("source")
                .run(&pool)
                .await
                .expect("task_sizing migration");
            let (size, requirements): (String, serde_json::Value) =
                sqlx::query_as("SELECT size, requirements_json FROM tasks WHERE id = $1")
                    .bind(task)
                    .fetch_one(&pool)
                    .await
                    .expect("row");
            assert_eq!(size, "M");
            assert_eq!(requirements, serde_json::json!([]));
        }
    })
    .await;
    pool.close().await;
    drop(dir);
    schema.drop().await;
    common::resume(outcome);
}

const DELIVERY_MERGE_SIZE: i64 = 202612290330;

/// The size backfill's three cases, as `MergeRecord::write` reads a snapshot: an empty file
/// list never read (`files_complete: false`) is no size; an empty list read is zero lines;
/// a partial list sums its counted files (the lockfile left out). The opened time comes
/// from the snapshot. `{scope}` is the scope's id, `{f}`/`{t}` the backend's false/true.
const MERGE_SIZE_SEED: &str = "
    INSERT INTO delivery_merges (scope_id, repo, number, title, merged_at, merged_by_kind)
    VALUES ('{scope}', 'acme/web', 1, 'feat: a', '2026-12-20T00:00:00.000000Z', 'forge'),
           ('{scope}', 'acme/web', 2, 'feat: b', '2026-12-20T00:00:00.000000Z', 'forge'),
           ('{scope}', 'acme/web', 3, 'feat: c', '2026-12-20T00:00:00.000000Z', 'forge');
    INSERT INTO pr_snapshots (scope_id, forge, host, repo_path, number, head_sha, base_sha,
                              state, draft, ci, merge_state, snapshot, credential, taken_at)
    VALUES ('{scope}', 'github', 'github.com', 'Acme/Web', 1, 'h', 'b', 'merged', {f},
            'passing', 'clean',
            '{\"change\": {\"files\": [], \"files_complete\": false,
                          \"opened_at\": \"2026-12-19T00:00:00Z\"}}',
            'c', '2026-12-20T00:00:00.000000Z'),
           ('{scope}', 'github', 'github.com', 'Acme/Web', 2, 'h', 'b', 'merged', {f},
            'passing', 'clean', '{\"change\": {\"files\": [], \"files_complete\": true}}',
            'c', '2026-12-20T00:00:00.000000Z'),
           ('{scope}', 'github', 'github.com', 'Acme/Web', 3, 'h', 'b', 'merged', {f},
            'passing', 'clean',
            '{\"change\": {\"files_complete\": false, \"files\": [
                {\"path\": \"src/a.rs\", \"additions\": 3, \"deletions\": 1},
                {\"path\": \"Cargo.lock\", \"additions\": 100, \"deletions\": 90}]}}',
            'c', '2026-12-20T00:00:00.000000Z');
";

type SizeRow = (i64, Option<i64>, Option<i64>, bool);

fn merge_size_want() -> Vec<SizeRow> {
    vec![
        (1, None, None, true),
        (2, Some(0), Some(0), false),
        (3, Some(3), Some(1), false),
    ]
}

#[tokio::test]
async fn delivery_merge_size_backfill_needs_a_read_file_list_sqlite() {
    let dir = migrations_below("sqlite", DELIVERY_MERGE_SIZE);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("previous migrations")
        .run(&pool)
        .await
        .expect("previous schema");
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .expect("default scope");
    let seed = MERGE_SIZE_SEED
        .replace("{scope}", &scope)
        .replace("{f}", "0");
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
        .execute(&pool)
        .await
        .expect("seed");
    add_migration(&dir, "sqlite", DELIVERY_MERGE_SIZE);
    Migrator::new(dir.0.as_path())
        .await
        .expect("size migration")
        .run(&pool)
        .await
        .expect("size migration applies");
    let rows: Vec<SizeRow> = sqlx::query_as(
        "SELECT number, additions, deletions, opened_at IS NOT NULL FROM delivery_merges
          ORDER BY number",
    )
    .fetch_all(&pool)
    .await
    .expect("rows");
    assert_eq!(rows, merge_size_want());
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn delivery_merge_size_backfill_needs_a_read_file_list_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", DELIVERY_MERGE_SIZE);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("previous migrations")
                .run(&pool)
                .await
                .expect("previous schema");
            let scope: uuid::Uuid =
                sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
                    .fetch_one(&pool)
                    .await
                    .expect("default scope");
            let seed = MERGE_SIZE_SEED
                .replace("{scope}", &scope.to_string())
                .replace("{f}", "false");
            let mut tx = pool.begin().await.expect("seed transaction");
            sqlx::query("SELECT set_config('axl.scope_id', $1, true)")
                .bind(scope.to_string())
                .execute(&mut *tx)
                .await
                .expect("bind scope");
            sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
                .execute(&mut *tx)
                .await
                .expect("seed");
            tx.commit().await.expect("seed commit");
            add_migration(&dir, "postgres", DELIVERY_MERGE_SIZE);
            Migrator::new(dir.0.as_path())
                .await
                .expect("size migration")
                .run(&pool)
                .await
                .expect("size migration applies");
            let mut tx = pool.begin().await.expect("read transaction");
            sqlx::query("SELECT set_config('axl.scope_id', $1, true)")
                .bind(scope.to_string())
                .execute(&mut *tx)
                .await
                .expect("bind scope");
            let rows: Vec<SizeRow> = sqlx::query_as(
                "SELECT number, additions, deletions, opened_at IS NOT NULL FROM delivery_merges
                  ORDER BY number",
            )
            .fetch_all(&mut *tx)
            .await
            .expect("rows");
            assert_eq!(rows, merge_size_want());
        }
    })
    .await;
    pool.close().await;
    schema.drop().await;
    common::resume(outcome);
}

const DELIVERY_MERGE_SIZE_UNZERO: i64 = 202612301845;

/// (0, 0) with files (the REST list's false zeros), (5, 2) with files, (0, 0) with no
/// files, and (0, 0) with files merged after the migration's timestamp (an old binary
/// during the rollout), which is cleared too. `{scope}` is the scope's id.
const MERGE_UNZERO_SEED: &str = "
    INSERT INTO delivery_merges (scope_id, repo, number, title, merged_at, merged_by_kind,
                                 additions, deletions)
    VALUES ('{scope}', 'acme/web', 1, 'feat: a', '2026-12-20T00:00:00.000000Z', 'forge', 0, 0),
           ('{scope}', 'acme/web', 2, 'feat: b', '2026-12-20T00:00:00.000000Z', 'forge', 5, 2),
           ('{scope}', 'acme/web', 3, 'feat: c', '2026-12-20T00:00:00.000000Z', 'forge', 0, 0),
           ('{scope}', 'acme/web', 4, 'feat: d', '2026-12-31T00:00:00.000000Z', 'forge', 0, 0);
    INSERT INTO delivery_merge_files (scope_id, repo, number, path, merged_at)
    VALUES ('{scope}', 'acme/web', 1, 'src/a.rs', '2026-12-20T00:00:00.000000Z'),
           ('{scope}', 'acme/web', 2, 'src/a.rs', '2026-12-20T00:00:00.000000Z'),
           ('{scope}', 'acme/web', 4, 'src/a.rs', '2026-12-31T00:00:00.000000Z');
";

type UnzeroRow = (i64, Option<i64>, Option<i64>);

fn merge_unzero_want() -> Vec<UnzeroRow> {
    vec![
        (1, None, None),
        (2, Some(5), Some(2)),
        (3, Some(0), Some(0)),
        (4, None, None),
    ]
}

/// The unzero migration's own SQL, to run it a second time.
fn merge_unzero_sql(backend: &str) -> String {
    let name = versions(&format!("migrations/{backend}"))
        .remove(&DELIVERY_MERGE_SIZE_UNZERO)
        .expect("migration exists");
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("migrations")
            .join(backend)
            .join(name),
    )
    .expect("read migration")
}

const UNZERO_ROWS: &str =
    "SELECT number, additions, deletions FROM delivery_merges ORDER BY number";

#[tokio::test]
async fn delivery_merge_size_unzero_sqlite() {
    let dir = migrations_below("sqlite", DELIVERY_MERGE_SIZE_UNZERO);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("previous migrations")
        .run(&pool)
        .await
        .expect("previous schema");
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .expect("default scope");
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        MERGE_UNZERO_SEED.replace("{scope}", &scope),
    ))
    .execute(&pool)
    .await
    .expect("seed");
    add_migration(&dir, "sqlite", DELIVERY_MERGE_SIZE_UNZERO);
    Migrator::new(dir.0.as_path())
        .await
        .expect("unzero migration")
        .run(&pool)
        .await
        .expect("unzero migration applies");
    let rows: Vec<UnzeroRow> = sqlx::query_as(UNZERO_ROWS)
        .fetch_all(&pool)
        .await
        .expect("rows");
    assert_eq!(rows, merge_unzero_want());
    let rerun = sqlx::raw_sql(sqlx::AssertSqlSafe(merge_unzero_sql("sqlite")))
        .execute(&pool)
        .await
        .expect("rerun");
    assert_eq!(rerun.rows_affected(), 0, "a rerun matches nothing");
    let rows: Vec<UnzeroRow> = sqlx::query_as(UNZERO_ROWS)
        .fetch_all(&pool)
        .await
        .expect("rows");
    assert_eq!(rows, merge_unzero_want());
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn delivery_merge_size_unzero_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", DELIVERY_MERGE_SIZE_UNZERO);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("previous migrations")
                .run(&pool)
                .await
                .expect("previous schema");
            let scope: uuid::Uuid =
                sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
                    .fetch_one(&pool)
                    .await
                    .expect("default scope");
            let bind = "SELECT set_config('axl.scope_id', $1, true)";
            let mut tx = pool.begin().await.expect("seed transaction");
            sqlx::query(bind)
                .bind(scope.to_string())
                .execute(&mut *tx)
                .await
                .expect("bind scope");
            sqlx::raw_sql(sqlx::AssertSqlSafe(
                MERGE_UNZERO_SEED.replace("{scope}", &scope.to_string()),
            ))
            .execute(&mut *tx)
            .await
            .expect("seed");
            tx.commit().await.expect("seed commit");
            add_migration(&dir, "postgres", DELIVERY_MERGE_SIZE_UNZERO);
            Migrator::new(dir.0.as_path())
                .await
                .expect("unzero migration")
                .run(&pool)
                .await
                .expect("unzero migration applies");
            let read = async || {
                let mut tx = pool.begin().await.expect("read transaction");
                sqlx::query(bind)
                    .bind(scope.to_string())
                    .execute(&mut *tx)
                    .await
                    .expect("bind scope");
                let rows: Vec<UnzeroRow> = sqlx::query_as(UNZERO_ROWS)
                    .fetch_all(&mut *tx)
                    .await
                    .expect("rows");
                rows
            };
            assert_eq!(read().await, merge_unzero_want());
            let mut tx = pool.begin().await.expect("rerun transaction");
            sqlx::raw_sql(sqlx::AssertSqlSafe(merge_unzero_sql("postgres")))
                .execute(&mut *tx)
                .await
                .expect("rerun");
            tx.commit().await.expect("rerun commit");
            assert_eq!(read().await, merge_unzero_want());
        }
    })
    .await;
    pool.close().await;
    schema.drop().await;
    common::resume(outcome);
}

/// The migration that moved engine sends into `effects_queue` (it missed `manual@<digest>`
/// rules), and the one that caps those manual sends at one attempt.
const ENGINE_SENDS_QUEUE: i64 = 202612231900;
const MANUAL_SEND_MAX_ATTEMPTS: i64 = 202612310539;

/// Engine sends as v0.3.5 found them: three manual ones (failed, sending, sent) and a failed
/// rule send. `{s}` is the scope id.
const MANUAL_SEND_SEED: &str = "INSERT INTO engine_sends
    (scope_id, send_key, forge, host, repo_path, number, head_sha, rule, action_kind, state,
     attempts, lease_until, next_attempt_at, created_at, updated_at)
VALUES
 ('{s}', 'manual:failed', 'github', 'github.com', 'a/b', 1, 'aaa', 'manual@abc', 'acme.ping',
  'failed', 1, NULL, '2026-12-20T00:00:00Z', '2026-12-20T00:00:00Z', '2026-12-20T00:00:00Z'),
 ('{s}', 'manual:sending', 'github', 'github.com', 'a/b', 1, 'aaa', 'manual@abc', 'acme.ping',
  'sending', 1, '2026-12-20T00:05:00Z', NULL, '2026-12-20T00:00:00Z', '2026-12-20T00:00:00Z'),
 ('{s}', 'manual:sent', 'github', 'github.com', 'a/b', 1, 'aaa', 'manual@abc', 'acme.ping',
  'sent', 1, NULL, NULL, '2026-12-20T00:00:00Z', '2026-12-20T00:00:00Z'),
 ('{s}', 't/rule-failed', 'github', 'github.com', 'a/b', 1, 'aaa', 'ci_note',
  'note_ci_failing', 'failed', 1, NULL, '2026-12-20T00:00:00Z', '2026-12-20T00:00:00Z',
  '2026-12-20T00:00:00Z')";

/// What the fix leaves: manual sends allow one attempt (a failed one is dead), a rule send
/// keeps its six.
const MANUAL_SEND_EXPECTED: [(&str, &str, i64); 4] = [
    ("manual:failed", "dead", 1),
    ("manual:sending", "leased", 1),
    ("manual:sent", "done", 1),
    ("t/rule-failed", "pending", 6),
];

const MANUAL_SEND_ROWS: &str = "SELECT effect_key, state, CAST(max_attempts AS BIGINT)
    FROM effects_queue WHERE kind = 'engine_send' ORDER BY effect_key";

fn manual_send_sql(backend: &str) -> String {
    let name = versions(&format!("migrations/{backend}"))
        .remove(&MANUAL_SEND_MAX_ATTEMPTS)
        .expect("migration exists");
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("migrations")
            .join(backend)
            .join(name),
    )
    .expect("read migration")
}

#[tokio::test]
async fn manual_send_max_attempts_caps_migrated_manual_sends() {
    let dir = migrations_below("sqlite", ENGINE_SENDS_QUEUE);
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
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .expect("default scope");
    sqlx::raw_sql(sqlx::AssertSqlSafe(MANUAL_SEND_SEED.replace("{s}", &scope)))
        .execute(&pool)
        .await
        .expect("seed");
    add_migration(&dir, "sqlite", ENGINE_SENDS_QUEUE);
    add_migration(&dir, "sqlite", MANUAL_SEND_MAX_ATTEMPTS);
    Migrator::new(dir.0.as_path())
        .await
        .expect("source")
        .run(&pool)
        .await
        .expect("queue and fix migrations");
    let rows = || async {
        sqlx::query_as::<_, (String, String, i64)>(MANUAL_SEND_ROWS)
            .fetch_all(&pool)
            .await
            .expect("queue rows")
    };
    let after = rows().await;
    let expected: Vec<_> = MANUAL_SEND_EXPECTED
        .iter()
        .map(|(k, s, m)| (k.to_string(), s.to_string(), *m))
        .collect();
    assert_eq!(after, expected);
    sqlx::raw_sql(sqlx::AssertSqlSafe(manual_send_sql("sqlite")))
        .execute(&pool)
        .await
        .expect("second run");
    assert_eq!(rows().await, after, "a second run changes nothing");
}

/// `manual_send_max_attempts_caps_migrated_manual_sends` on Postgres, as a forced-RLS owner
/// with two scopes, so the per-scope loop reaches both.
#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn manual_send_max_attempts_caps_migrated_manual_sends_postgres() {
    const OWNER: &str = "axl_test_manual_send_owner";
    let schema = common::pg_bare_schema().await;
    let admin = schema.admin_pool().await;
    common::ensure_role(&admin, OWNER).await;
    let name = schema.name().to_string();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER SCHEMA \"{name}\" OWNER TO {OWNER}"
    )))
    .execute(&admin)
    .await
    .expect("schema owner");
    let owner = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(schema.options_as(OWNER))
        .await
        .expect("connect as the forced-RLS owner");
    let dir = migrations_below("postgres", ENGINE_SENDS_QUEUE);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let owner = owner.clone();
        let admin = admin.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("source")
                .run(&owner)
                .await
                .expect("earlier migrations");
            let first: uuid::Uuid =
                sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
                    .fetch_one(&owner)
                    .await
                    .expect("default scope");
            let second = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO scopes (id, name, state, created_at) \
                 VALUES ($1, 'second', 'active', '2026-12-20T00:00:00Z')",
            )
            .bind(second)
            .execute(&owner)
            .await
            .expect("second scope");
            for scope in [first, second] {
                let mut tx = owner.begin().await.expect("seed transaction");
                sqlx::query("SELECT set_config('axl.scope_id', $1, true)")
                    .bind(scope.to_string())
                    .execute(&mut *tx)
                    .await
                    .expect("bind seed scope");
                sqlx::raw_sql(sqlx::AssertSqlSafe(
                    MANUAL_SEND_SEED.replace("{s}", &scope.to_string()),
                ))
                .execute(&mut *tx)
                .await
                .expect("seed");
                tx.commit().await.expect("seed commit");
            }
            add_migration(&dir, "postgres", ENGINE_SENDS_QUEUE);
            add_migration(&dir, "postgres", MANUAL_SEND_MAX_ATTEMPTS);
            Migrator::new(dir.0.as_path())
                .await
                .expect("source")
                .run(&owner)
                .await
                .expect("queue and fix migrations run under forced RLS");
            let rows = |scope: uuid::Uuid| {
                let admin = admin.clone();
                async move {
                    sqlx::query_as::<_, (String, String, i64)>(sqlx::AssertSqlSafe(
                        MANUAL_SEND_ROWS.replace("ORDER BY", "AND scope_id = $1 ORDER BY"),
                    ))
                    .bind(scope)
                    .fetch_all(&admin)
                    .await
                    .expect("queue rows")
                }
            };
            let expected: Vec<_> = MANUAL_SEND_EXPECTED
                .iter()
                .map(|(k, s, m)| (k.to_string(), s.to_string(), *m))
                .collect();
            for scope in [first, second] {
                assert_eq!(rows(scope).await, expected, "{scope}");
            }
            let mut tx = owner.begin().await.expect("second run transaction");
            sqlx::raw_sql(sqlx::AssertSqlSafe(manual_send_sql("postgres")))
                .execute(&mut *tx)
                .await
                .expect("second run");
            tx.commit().await.expect("second run commit");
            for scope in [first, second] {
                assert_eq!(rows(scope).await, expected, "a second run changes nothing");
            }
        }
    })
    .await;
    owner.close().await;
    admin.close().await;
    schema.drop().await;
    common::resume(outcome);
}

/// The Release and deploy settings backfill's version.
const DELIVERY_SETTINGS_BACKFILL: i64 = 202701020435;

/// A project with every field off its default, one at the defaults on a `github.com` key, one
/// at the defaults elsewhere, and a setting the first already has of its own.
const DELIVERY_SETTINGS_SEED: &str = "
    INSERT INTO projects (scope_id, id, key, display_name, created_at)
    VALUES ('{scope}', '0190b3a0-0000-7000-8000-00000000000a', 'github.com/acme/web', 'web',
            '2026-12-20T00:00:00.000000Z'),
           ('{scope}', '0190b3a0-0000-7000-8000-00000000000b', 'github.com/acme/api', 'api',
            '2026-12-20T00:00:00.000000Z'),
           ('{scope}', '0190b3a0-0000-7000-8000-00000000000c', 'local/mac/notes', 'notes',
            '2026-12-20T00:00:00.000000Z');
    INSERT INTO project_delivery (scope_id, project_id, stages, repo, github_enabled,
                                  release_source, tag_pattern, deploy_source,
                                  required_environment, updated_at)
    VALUES ('{scope}', '0190b3a0-0000-7000-8000-00000000000a', '[\"in_pr\",\"merged\"]',
            'acme/web', TRUE, 'github_tags', 'v*', 'none', 'staging',
            '2026-12-21T00:00:00.000000Z'),
           ('{scope}', '0190b3a0-0000-7000-8000-00000000000b', '[]', 'acme/api', TRUE,
            'github_releases', NULL, 'github_deployments', 'production',
            '2026-12-21T00:00:00.000000Z'),
           ('{scope}', '0190b3a0-0000-7000-8000-00000000000c', '[]', NULL, FALSE,
            'generic', NULL, 'generic', 'production', '2026-12-21T00:00:00.000000Z');
    INSERT INTO settings (scope_id, scope, key, value, updated_at, updated_by)
    VALUES ('{scope}', '0190b3a0-0000-7000-8000-00000000000a',
            'delivery.required_environment', '\"qa\"', '2026-12-22T00:00:00.000000Z', 'human');
";

const DELIVERY_SETTINGS_ROWS: &str =
    "SELECT scope, key, CAST(value AS TEXT) FROM settings ORDER BY scope, key";

/// Only the first project's values that differ from the defaults, and its own setting kept.
fn delivery_settings_want() -> Vec<(String, String, serde_json::Value)> {
    let a = "0190b3a0-0000-7000-8000-00000000000a".to_string();
    vec![
        (
            a.clone(),
            "delivery.deploy_source".into(),
            serde_json::json!("none"),
        ),
        (
            a.clone(),
            "delivery.release_source".into(),
            serde_json::json!("github_tags"),
        ),
        (
            a.clone(),
            "delivery.required_environment".into(),
            serde_json::json!("qa"),
        ),
        (
            a.clone(),
            "delivery.stages".into(),
            serde_json::json!(["in_pr", "merged"]),
        ),
        (a, "delivery.tag_pattern".into(), serde_json::json!("v*")),
    ]
}

fn delivery_settings_rows(
    rows: Vec<(String, String, String)>,
) -> Vec<(String, String, serde_json::Value)> {
    rows.into_iter()
        .map(|(s, k, v)| (s, k, serde_json::from_str(&v).expect("json value")))
        .collect()
}

/// The backfill's own SQL, to run it a second time.
fn delivery_settings_sql(backend: &str) -> String {
    let name = versions(&format!("migrations/{backend}"))
        .remove(&DELIVERY_SETTINGS_BACKFILL)
        .expect("migration exists");
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("migrations")
            .join(backend)
            .join(name),
    )
    .expect("read migration")
}

#[tokio::test]
async fn delivery_settings_backfill_sqlite() {
    let dir = migrations_below("sqlite", DELIVERY_SETTINGS_BACKFILL);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    Migrator::new(dir.0.as_path())
        .await
        .expect("previous migrations")
        .run(&pool)
        .await
        .expect("previous schema");
    let scope: String = sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
        .fetch_one(&pool)
        .await
        .expect("default scope");
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        DELIVERY_SETTINGS_SEED.replace("{scope}", &scope),
    ))
    .execute(&pool)
    .await
    .expect("seed");
    add_migration(&dir, "sqlite", DELIVERY_SETTINGS_BACKFILL);
    Migrator::new(dir.0.as_path())
        .await
        .expect("backfill migration")
        .run(&pool)
        .await
        .expect("backfill applies");
    let read = async || {
        delivery_settings_rows(
            sqlx::query_as(DELIVERY_SETTINGS_ROWS)
                .fetch_all(&pool)
                .await
                .expect("rows"),
        )
    };
    assert_eq!(read().await, delivery_settings_want());
    let rerun = sqlx::raw_sql(sqlx::AssertSqlSafe(delivery_settings_sql("sqlite")))
        .execute(&pool)
        .await
        .expect("rerun");
    assert_eq!(rerun.rows_affected(), 0, "a rerun writes nothing");
    assert_eq!(read().await, delivery_settings_want());
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn delivery_settings_backfill_postgres() {
    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_below("postgres", DELIVERY_SETTINGS_BACKFILL);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let pool = pool.clone();
        async move {
            Migrator::new(path.as_path())
                .await
                .expect("previous migrations")
                .run(&pool)
                .await
                .expect("previous schema");
            let scope: uuid::Uuid =
                sqlx::query_scalar("SELECT id FROM scopes WHERE name = 'default'")
                    .fetch_one(&pool)
                    .await
                    .expect("default scope");
            let bind = "SELECT set_config('axl.scope_id', $1, true)";
            let mut tx = pool.begin().await.expect("seed transaction");
            sqlx::query(bind)
                .bind(scope.to_string())
                .execute(&mut *tx)
                .await
                .expect("bind scope");
            sqlx::raw_sql(sqlx::AssertSqlSafe(
                DELIVERY_SETTINGS_SEED.replace("{scope}", &scope.to_string()),
            ))
            .execute(&mut *tx)
            .await
            .expect("seed");
            tx.commit().await.expect("seed commit");
            add_migration(&dir, "postgres", DELIVERY_SETTINGS_BACKFILL);
            Migrator::new(dir.0.as_path())
                .await
                .expect("backfill migration")
                .run(&pool)
                .await
                .expect("backfill applies");
            let read = async || {
                let mut tx = pool.begin().await.expect("read transaction");
                sqlx::query(bind)
                    .bind(scope.to_string())
                    .execute(&mut *tx)
                    .await
                    .expect("bind scope");
                delivery_settings_rows(
                    sqlx::query_as(DELIVERY_SETTINGS_ROWS)
                        .fetch_all(&mut *tx)
                        .await
                        .expect("rows"),
                )
            };
            assert_eq!(read().await, delivery_settings_want());
            let mut tx = pool.begin().await.expect("rerun transaction");
            sqlx::raw_sql(sqlx::AssertSqlSafe(delivery_settings_sql("postgres")))
                .execute(&mut *tx)
                .await
                .expect("rerun");
            tx.commit().await.expect("rerun commit");
            assert_eq!(read().await, delivery_settings_want());
        }
    })
    .await;
    pool.close().await;
    schema.drop().await;
    common::resume(outcome);
}
