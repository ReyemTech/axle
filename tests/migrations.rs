//! The migration directories' rules, and the sqlx behaviour they rely on.
//!
//! - `migrations/sqlite/` and `migrations/postgres/` hold the same set of versions.
//! - `0001`–`0015` are the historical sequential versions and never change. Every newer
//!   migration is named `YYYYMMDDHHMM_name.sql` (UTC), so two branches adding one each
//!   cannot pick the same number.
//! - sqlx applies every pending migration in version order, even one lower than a version
//!   already applied (proved below), so two PRs merging in the other order than their
//!   timestamps still migrate every database.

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
