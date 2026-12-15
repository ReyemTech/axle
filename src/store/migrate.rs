//! Running the embedded migrations with progress lines.
//!
//! `run_logged` does what `sqlx::migrate::Migrator::run` does (lock, refuse a dirty or
//! changed database, apply every pending up migration in version order, unlock), and says
//! what it is doing: which migrations are pending, each one as it starts and how long it
//! took, and the total. A server whose start is slow then shows which migration it is in,
//! instead of going quiet until a liveness probe kills it. With nothing pending it says
//! nothing, so CLI commands that open the store stay quiet. One migrator runs at a time:
//! Postgres takes sqlx's advisory lock without queueing (`lock_postgres`), SQLite an OS lock
//! on a file next to the database (`lock_sqlite_file`).
//!
//! An applied migration this binary does not know (a newer axl ran it; this is a rollback,
//! or an old pod restarting mid-rollout) is tolerated when it was additive, and refuses the
//! start when its name says `contract` or `rebuild` (`is_breaking_name`): what it dropped or
//! changed is what this binary may still read.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use sqlx::SqlSafeStr;
use sqlx::migrate::{Migrate, MigrateError, Migration, Migrator};

/// A shipped migration whose SQL is replaced at run time by a copy with the same effect but
/// a better plan, under the original's checksum: a database that applied the original still
/// matches, and one where it is pending runs the copy. The copies live in
/// `migrations/patched/<backend>/` under the original's file name; a test proves each one
/// differs from its original only by added `ANALYZE` statements, or writes the same rows.
/// This is the one way to fix a shipped migration's speed (see AGENTS.md, "Migration
/// versions").
#[derive(Debug, Clone, Copy)]
pub struct Patch {
    pub version: i64,
    pub sql: &'static str,
}

/// `delivery_merges` fills two tables and then links fix-forwards with a self-join of
/// them in the same transaction, where the planner has no statistics for the new tables:
/// it estimated one row and scanned every file of the repo for every pair, which ran for
/// more than 16 minutes on a production database of 257 merges (#429). The copy runs
/// `ANALYZE` on both tables before that `UPDATE`; it then takes well under a second.
pub const POSTGRES_PATCHES: &[Patch] = &[Patch {
    version: 202612132230,
    sql: include_str!("../../migrations/patched/postgres/202612132230_delivery_merges.sql"),
}];

/// `delivery_merges` asked, for each merge, whether an `auto_merged` event of its repo's
/// tasks names it, reading every such event's `numbers` array: quadratic, about 200 s at
/// 16,000 merges. The copy expands the numbers once into an indexed temp table and looks
/// each merge up in it; `patched_delivery_merges_writes_identical_rows` proves the rows
/// are the same.
pub const SQLITE_PATCHES: &[Patch] = &[Patch {
    version: 202612132230,
    sql: include_str!("../../migrations/patched/sqlite/202612132230_delivery_merges.sql"),
}];

/// The Postgres migrations, patched, tolerating a newer axl's additive ones.
pub static POSTGRES: LazyLock<Migrator> = LazyLock::new(|| Migrator {
    ignore_missing: true,
    ..patched(&sqlx::migrate!("migrations/postgres"), POSTGRES_PATCHES)
});

/// The SQLite migrations, patched, tolerating a newer axl's additive ones.
pub static SQLITE: LazyLock<Migrator> = LazyLock::new(|| Migrator {
    ignore_missing: true,
    ..patched(&sqlx::migrate!("migrations/sqlite"), SQLITE_PATCHES)
});

/// Whether a migration's file name or description (`contract_drop_x`, `contract drop x`)
/// names it a contract or rebuild step: a word `contract` or `rebuild`. A migration marked
/// `-- axl:contract` or `-- axl:rebuild` must be named so (`tests/migrations.rs`), because an
/// older axl sees only the description sqlx records in `_sqlx_migrations`.
pub fn is_breaking_name(name: &str) -> bool {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("contract") || word.eq_ignore_ascii_case("rebuild"))
}

/// `migrator` with each patch's SQL in place of its version's, keeping that version's
/// checksum. Panics on a patch whose version `migrator` lacks: a patch of nothing is a bug.
pub fn patched(migrator: &Migrator, patches: &[Patch]) -> Migrator {
    for patch in patches {
        assert!(
            migrator.iter().any(|m| m.version == patch.version),
            "patch for unknown migration {}",
            patch.version
        );
    }
    let migrations: Vec<Migration> = migrator
        .iter()
        .map(|m| {
            let patch = patches
                .iter()
                .find(|p| p.version == m.version && !m.migration_type.is_down_migration());
            match patch {
                Some(patch) => Migration {
                    sql: patch.sql.into_sql_str(),
                    ..m.clone()
                },
                None => m.clone(),
            }
        })
        .collect();
    Migrator {
        migrations: Cow::Owned(migrations),
        ignore_missing: migrator.ignore_missing,
        locking: migrator.locking,
        no_tx: migrator.no_tx,
        table_name: migrator.table_name.clone(),
        create_schemas: migrator.create_schemas.clone(),
    }
}

/// Who takes the migrator's lock around a `run_logged`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationLock {
    /// `run_logged` takes and releases it, as `Migrator::run` does (when the migrator locks).
    Take,
    /// The caller holds it already and releases it after (Postgres: `lock_postgres`).
    Held,
}

/// One migration `run_logged` applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    pub version: i64,
    pub description: String,
    pub took: Duration,
}

/// What `run_logged` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// The migrations applied, in the order they ran.
    pub applied: Vec<AppliedMigration>,
    /// The whole run, lock and checks included.
    pub took: Duration,
}

/// Runs `migrator` on `conn` with `Migrator::run`'s semantics, passing a progress line to
/// `log` before and after each migration it applies (nothing when none is pending). An
/// applied migration `migrator` lacks is an error unless `ignore_missing`, and always when
/// `is_breaking_name` says it was a contract or rebuild step.
pub async fn run_logged<C, DB>(
    migrator: &Migrator,
    conn: &mut C,
    lock: MigrationLock,
    mut log: impl FnMut(&str),
) -> Result<MigrationReport, MigrateError>
where
    C: Migrate + ?Sized,
    DB: sqlx::Database,
    for<'c> &'c mut C: sqlx::Executor<'c, Database = DB>,
    for<'r> (i64, String): sqlx::FromRow<'r, DB::Row>,
    DB::Arguments: sqlx::IntoArguments<DB>,
{
    let started = Instant::now();
    let locking = migrator.locking && lock == MigrationLock::Take;
    if locking {
        conn.lock().await?;
    }
    for schema in migrator.create_schemas.iter() {
        conn.create_schema_if_not_exists(schema).await?;
    }
    conn.ensure_migrations_table(&migrator.table_name).await?;
    if let Some(version) = conn.dirty_version(&migrator.table_name).await? {
        return Err(MigrateError::Dirty(version));
    }
    let applied = conn.list_applied_migrations(&migrator.table_name).await?;
    let known: HashSet<i64> = migrator.iter().map(|m| m.version).collect();
    if applied.iter().any(|m| !known.contains(&m.version)) {
        // sqlx's `AppliedMigration` has no description: read it.
        let unknown: Vec<(i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT version, description FROM {} ORDER BY version",
            migrator.table_name
        )))
        .fetch_all(&mut *conn)
        .await?;
        let mut unknown = unknown.into_iter().filter(|(v, _)| !known.contains(v));
        if let Some((version, name)) = unknown.clone().find(|(_, d)| is_breaking_name(d)) {
            return Err(MigrateError::Source(
                format!(
                    "the database was migrated by a newer axl with a breaking step \
                     {version} {name}; upgrade axl, or restore the database backup taken \
                     before that upgrade"
                )
                .into(),
            ));
        }
        if let Some((version, _)) = unknown.next().filter(|_| !migrator.ignore_missing) {
            return Err(MigrateError::VersionMissing(version));
        }
    }
    let applied: HashMap<i64, _> = applied.into_iter().map(|m| (m.version, m)).collect();
    let up = || {
        migrator
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
    };
    let pending = up().filter(|m| !applied.contains_key(&m.version)).count();
    if pending > 0 {
        log(&format!(
            "axl: migrating the database: {pending} pending, {} already applied",
            applied.len()
        ));
    }
    let mut report = MigrationReport::default();
    for migration in up() {
        match applied.get(&migration.version) {
            Some(done) if done.checksum != migration.checksum => {
                return Err(MigrateError::VersionMismatch(migration.version));
            }
            Some(_) => {}
            None => {
                log(&format!(
                    "axl: migration {} {}…",
                    migration.version, migration.description
                ));
                let took = conn.apply(&migrator.table_name, migration).await?;
                log(&format!(
                    "axl: migration {} {} done in {:.2}s",
                    migration.version,
                    migration.description,
                    took.as_secs_f64()
                ));
                report.applied.push(AppliedMigration {
                    version: migration.version,
                    description: migration.description.to_string(),
                    took,
                });
            }
        }
    }
    if locking {
        conn.unlock().await?;
    }
    report.took = started.elapsed();
    if !report.applied.is_empty() {
        log(&format!(
            "axl: migrations done in {:.1}s ({} applied)",
            report.took.as_secs_f64(),
            report.applied.len()
        ));
    }
    Ok(report)
}

/// The advisory lock key sqlx's Postgres migrator takes for `database` (`pg_advisory_lock`
/// on `0x3d32ad9e * crc32(database)`), so `lock_postgres` excludes every sqlx migrator of
/// the same database, an older axl's included.
pub fn postgres_lock_id(database: &str) -> i64 {
    0x3d32ad9e * i64::from(crc32(database.as_bytes()))
}

/// CRC-32 (ISO-HDLC, the zlib one), bit by bit: a lock key needs no table.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// How long `lock_postgres` waits between tries, at most.
const LOCK_RETRY_MAX: Duration = Duration::from_secs(10);

/// Takes the migrator's advisory lock on `conn` without queueing behind it.
///
/// sqlx's own `pg_advisory_lock` waits in the server until the lock is free. A process killed
/// while it waits (a liveness restart) leaves that backend waiting: Postgres only notices
/// the client is gone when it next talks to it. Every restart then adds one more stranded
/// waiter. Here the session first sets `client_connection_check_interval` (Postgres 14+;
/// older servers ignore it), so the backend of a process killed mid-migration notices
/// within seconds, rolls back and frees the lock; then it tries the lock with
/// `pg_try_advisory_lock`, which never waits in the server, and retries from here with
/// backoff, logging who holds it.
pub async fn lock_postgres(
    conn: &mut sqlx::PgConnection,
    mut log: impl FnMut(&str),
) -> Result<i64, sqlx::Error> {
    // Not every server has it (before 14, or an OS without the kernel support): best effort.
    let _ = sqlx::query("SET client_connection_check_interval = '5s'")
        .execute(&mut *conn)
        .await;
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&mut *conn)
        .await?;
    let id = postgres_lock_id(&database);
    let started = Instant::now();
    let mut wait = Duration::from_millis(500);
    loop {
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
        if locked {
            return Ok(id);
        }
        // The holder, for the log: an advisory lock's 64-bit key is split in classid/objid.
        let holder: Option<(i32, Option<String>, Option<f64>)> = sqlx::query_as(
            "SELECT a.pid, a.application_name,
                    extract(epoch FROM now() - a.xact_start)::float8
               FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
              WHERE l.locktype = 'advisory' AND l.granted
                AND l.classid::bigint = ($1 >> 32) & 4294967295
                AND l.objid::bigint = $1 & 4294967295
              LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .ok()
        .flatten();
        let who = match holder {
            Some((pid, app, xact)) => format!(
                "held by backend {pid}{}{}",
                app.filter(|a| !a.is_empty())
                    .map(|a| format!(" ({a})"))
                    .unwrap_or_default(),
                xact.map(|s| format!(", in a transaction for {s:.0}s"))
                    .unwrap_or_default()
            ),
            None => "held by another session".into(),
        };
        log(&format!(
            "axl: waiting for another migrator: the migration lock is {who}; waited {:.0}s, \
             trying again in {:.1}s",
            started.elapsed().as_secs_f64(),
            wait.as_secs_f64()
        ));
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LOCK_RETRY_MAX);
    }
}

/// How long `lock_sqlite_file` waits between tries, at most.
const FILE_LOCK_RETRY_MAX: Duration = Duration::from_secs(2);

/// Takes an exclusive OS lock on `<database>.migrate.lock` next to a SQLite database file,
/// retrying with backoff while another process holds it (and logging so): one migrator per
/// file at a time, and a second finds nothing pending. The lock lasts as long as the
/// returned file. `None` for an in-memory database (nothing to share) and, after a warning,
/// when the lock file cannot be opened: SQLite then migrates unlocked, as sqlx does.
pub async fn lock_sqlite_file(
    database: &std::path::Path,
    mut log: impl FnMut(&str),
) -> Option<std::fs::File> {
    let name = database.to_string_lossy();
    if name.is_empty() || name == ":memory:" || name.starts_with("file:") {
        return None;
    }
    let mut path = database.as_os_str().to_owned();
    path.push(".migrate.lock");
    let path = std::path::PathBuf::from(path);
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) => {
            log(&format!(
                "axl: cannot open the migration lock {}: {e}; migrating without it",
                path.display()
            ));
            return None;
        }
    };
    let started = Instant::now();
    let mut wait = Duration::from_millis(100);
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                log(&format!(
                    "axl: waiting for another migrator: {} is locked; waited {:.0}s, \
                     trying again in {:.1}s",
                    path.display(),
                    started.elapsed().as_secs_f64(),
                    wait.as_secs_f64()
                ));
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(FILE_LOCK_RETRY_MAX);
            }
            Err(std::fs::TryLockError::Error(e)) => {
                log(&format!(
                    "axl: cannot lock {}: {e}; migrating without it",
                    path.display()
                ));
                return None;
            }
        }
    }
}

/// Releases the lock `lock_postgres` took.
pub async fn unlock_postgres(conn: &mut sqlx::PgConnection, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The log sink the stores use: standard error, like every other startup line.
pub fn to_stderr(line: &str) {
    eprintln!("{line}");
}
