//! `axl db backup <path>`: a consistent copy of a SQLite Axle database in one file.
//!
//! - With `DATABASE_URL` set, local mode: `VACUUM INTO` straight from that database (a
//!   PostgreSQL URL is refused: back it up with `pg_dump`).
//! - Otherwise remote mode: download `GET /v1/admin/backup` from the current server (`axl
//!   --server`, `AXL_SERVER_URL`, `axl server use`) as the owner (`AXL_ADMIN_SECRET`, or a
//!   `backup` owner grant approved in the browser), checking its size and SHA-256.
//!
//! Either way the copy is written to `<path>.part` and renamed to `<path>` only once it is
//! complete; on any failure the `.part` file is removed. An existing `<path>` is never
//! overwritten. The finished copy is opened and checked with `PRAGMA integrity_check`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::ConnectOptions;
use sqlx::sqlite::SqliteConnectOptions;

use super::flow::Level;
use super::host::{Credential, GrantAsk, HostEnv, owner_credential_for, server_error};
use crate::client::{AxlDir, ClientError, resolve_host, resolve_server_url};
use crate::shared::backup::BACKUP_USE_PG_DUMP;
use crate::shared::backup::{PrivateDir, SHA256_HEADER, restrict};

const BACKUP_ASK: GrantAsk = GrantAsk {
    purpose: "backup",
    what: "this database backup",
    rerun: "axl db backup",
    noun: "backup",
};

pub struct BackupArgs {
    pub path: PathBuf,
    /// `DATABASE_URL`: back up this database directly instead of asking a server.
    pub database_url: Option<String>,
    /// `AXL_SERVER_URL`, which overrides the configured server.
    pub server_url: Option<String>,
    /// Print the owner-approval URL instead of opening a browser.
    pub no_browser: bool,
}

/// A finished backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupOutcome {
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
    /// The highest migration version in the copy.
    pub schema_version: i64,
}

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

/// Removes the `.part` file unless disarmed.
struct Part {
    path: PathBuf,
    armed: bool,
}

impl Drop for Part {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn part_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn refuse_existing(path: &Path) -> Result<(), ClientError> {
    if path.exists() {
        return Err(usage(format!(
            "{} already exists; axl db backup will not overwrite it, so choose a new name",
            path.display()
        )));
    }
    Ok(())
}

fn sha256_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((size, hex(&hasher.finalize())))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Opens the copy read-only: `PRAGMA integrity_check` must say `ok`; returns its schema
/// version.
async fn check_copy(path: &Path) -> Result<i64, ClientError> {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .connect()
        .await
        .map_err(|e| usage(format!("cannot open the backup {}: {e}", path.display())))?;
    let ok: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| usage(format!("cannot check the backup: {e}")))?;
    if ok != "ok" {
        return Err(usage(format!(
            "the backup failed its integrity check: {ok}"
        )));
    }
    let version: Option<i64> =
        sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success")
            .fetch_one(&mut conn)
            .await
            .map_err(|e| usage(format!("the backup holds no Axle schema: {e}")))?;
    let _ = sqlx::Connection::close(conn).await;
    Ok(version.unwrap_or(0))
}

pub async fn backup(env: &mut HostEnv<'_>, args: BackupArgs) -> Result<BackupOutcome, ClientError> {
    refuse_existing(&args.path)?;
    let part_file = part_path(&args.path);
    // Creating `.part` claims this backup's ownership of it; only then may it be removed.
    let mut create = std::fs::OpenOptions::new();
    create.write(true).create_new(true);
    // The backup holds every message, task and token hash: owner-only from the start.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut create, 0o600);
    match create.open(&part_file) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(usage(format!(
                "{} exists, perhaps from a backup that is still running; remove it if not",
                part_file.display()
            )));
        }
        Err(e) => return Err(e.into()),
    }
    let mut part = Part {
        path: part_file,
        armed: true,
    };
    let database_url = args
        .database_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());
    let f = super::flow::current();
    let (size, sha256) = match database_url {
        Some(url) => {
            let spinner = f.spinner("Copying the database");
            let r = local(url, &part.path).await?;
            spinner.stop("Database copied");
            r
        }
        None => remote(env, &args, &part.path).await?,
    };
    let spinner = f.spinner("Checking the copy's integrity");
    let schema_version = check_copy(&part.path).await?;
    spinner.stop("Integrity check: ok");
    publish(&part.path, &args.path)?;
    part.armed = false;
    f.say(
        env.out,
        Level::Success,
        format!(
            "Backed up to {}: {size} bytes, sha256 {sha256}, schema version {schema_version}. \
             Integrity check: ok.",
            args.path.display()
        ),
    );
    Ok(BackupOutcome {
        path: args.path,
        size,
        sha256,
        schema_version,
    })
}

/// Moves the finished `part` to `dest` without ever replacing a `dest` that appeared
/// meanwhile: a hard link (which fails when `dest` exists), then `part` is removed. On a
/// file system without hard links it falls back to a checked rename. `part` stays in place
/// on failure; the caller removes it.
pub fn publish(part: &Path, dest: &Path) -> Result<(), ClientError> {
    match std::fs::hard_link(part, dest) {
        Ok(()) => {
            let _ = std::fs::remove_file(part);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            refuse_existing(dest)?;
            Err(e.into())
        }
        Err(_) => {
            refuse_existing(dest)?;
            std::fs::rename(part, dest)?;
            Ok(())
        }
    }
}

/// `VACUUM INTO` from the database at `url` (no migrations run, nothing is created).
async fn local(url: &str, part: &Path) -> Result<(u64, String), ClientError> {
    let scheme = url.split_once(':').map_or(url, |(s, _)| s);
    if scheme == "postgres" || scheme == "postgresql" {
        return Err(usage(format!(
            "DATABASE_URL is PostgreSQL: {BACKUP_USE_PG_DUMP}"
        )));
    }
    if scheme != "sqlite" {
        return Err(usage(format!(
            "DATABASE_URL must be a sqlite: URL for axl db backup, not {scheme}:"
        )));
    }
    if crate::shared::backup::sqlite_url_file(url).is_none() {
        return Err(usage(
            "DATABASE_URL names an in-memory database; nothing to back up",
        ));
    }
    let dest = part
        .to_str()
        .ok_or_else(|| usage(format!("{} is not a UTF-8 path", part.display())))?;
    let mut conn = SqliteConnectOptions::from_str(url)
        .map_err(|e| usage(format!("bad DATABASE_URL: {e}")))?
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(5))
        .connect()
        .await
        .map_err(|e| usage(format!("cannot open the database in DATABASE_URL: {e}")))?;
    // VACUUM INTO refuses any existing file, even the empty `.part` this backup owns, and
    // creates its file with the umask, so it writes into a private directory of its own;
    // the copy is made owner-only, then replaces `.part`.
    let scratch = PrivateDir::create(PathBuf::from(format!(
        "{dest}.vacuum-{}",
        uuid::Uuid::now_v7()
    )))?;
    let copy = scratch.file();
    let result = sqlx::query("VACUUM INTO ?1")
        .bind(copy.to_string_lossy().into_owned())
        .execute(&mut conn)
        .await;
    let _ = sqlx::Connection::close(conn).await;
    result.map_err(|e| usage(format!("the backup failed: {e}")))?;
    restrict(&copy)?;
    std::fs::rename(&copy, part)?;
    Ok(sha256_file(part)?)
}

/// Downloads the server's backup into `part`, checking its size and SHA-256.
async fn remote(
    env: &mut HostEnv<'_>,
    args: &BackupArgs,
    part: &Path,
) -> Result<(u64, String), ClientError> {
    let dir = AxlDir::new(&env.home);
    let base = resolve_server_url(args.server_url.as_deref(), &dir);
    let (host, _) = resolve_host(None, Some(&dir));
    let grant_client = super::host::http()?;
    let cred = owner_credential_for(
        env,
        &grant_client,
        &base,
        &host,
        args.no_browser,
        &BACKUP_ASK,
    )
    .await?;
    let spinner = super::flow::current().spinner(format!("Downloading the backup from {base}"));
    // No overall timeout: a large database takes as long as it takes.
    let client = reqwest::Client::builder()
        .default_headers(crate::version::client_headers())
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| ClientError::Http(e.to_string()))?;
    let url = format!("{base}/v1/admin/backup");
    let mut req = client.get(&url);
    req = match &cred {
        Credential::Grant(g) => req.bearer_auth(g),
        Credential::Secret(s) => req.header(crate::shared::protocol::SECRET_HEADER, s),
    };
    let mut res = req
        .send()
        .await
        .map_err(|e| ClientError::Http(format!("cannot reach {url}: {e}")))?;
    crate::version::notice_once(&base, res.headers());
    let status = res.status();
    if !status.is_success() {
        let body = res.json().await.unwrap_or(serde_json::Value::Null);
        return Err(server_error(status, &body));
    }
    let header = |name: &str| {
        res.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_string())
    };
    let want_sha = header(SHA256_HEADER)
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| ClientError::Server(format!("the server sent no {SHA256_HEADER}")))?;
    let want_size: Option<u64> = header("content-length").and_then(|v| v.parse().ok());
    // `.part` was created (and is owned) by `backup`.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(part)?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|e| ClientError::Http(format!("the download broke off: {e}")))?
    {
        file.write_all(&chunk)?;
        hasher.update(&chunk);
        size += chunk.len() as u64;
    }
    file.sync_all()?;
    drop(file);
    spinner.stop(format!("Downloaded {size} bytes"));
    if let Some(want) = want_size
        && want != size
    {
        return Err(ClientError::Server(format!(
            "the download is {size} bytes, the server announced {want}; nothing was kept"
        )));
    }
    let sha = hex(&hasher.finalize());
    if sha != want_sha {
        return Err(ClientError::Server(format!(
            "the download's sha256 {sha} does not match the server's {want_sha}; nothing was \
             kept"
        )));
    }
    Ok((size, sha))
}
