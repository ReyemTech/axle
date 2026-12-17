//! `GET /v1/admin/backup`: a consistent copy of the SQLite database, for `axl db backup`.
//!
//! The server writes the copy with `VACUUM INTO` into a private temp directory next to the
//! database (`<db>.axl-backup-<uuid>.tmp/`, 0700; the copy 0600), then streams it with its size, SHA-256 and schema version
//! in the headers. The temp file is removed when the response body is dropped: after the last
//! byte, on an error, or when the client goes away. A crash can still leave one behind, so
//! `serve` sweeps them at start ([`sweep_stale`]). One backup runs at a time (409 for a
//! second). PostgreSQL answers 501: `pg_dump` backs it up (`docs/deploy/backup.md`).

use std::io::Read;
use std::path::{Path, PathBuf};

use axum::Extension;
use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::admin::Owner;
use super::enroll::client_ip;
use super::{ApiError, AppState};
use crate::config::Backend;
use crate::store::{BACKUP_USE_PG_DUMP, StoreError};

/// The backup's SHA-256, lower-case hex.
pub const SHA256_HEADER: &str = "x-axl-backup-sha256";
/// The highest migration version applied to the backed-up database.
pub const SCHEMA_HEADER: &str = "x-axl-schema-version";
/// The backup's media type.
pub const CONTENT_TYPE: &str = "application/vnd.sqlite3";
/// What every temp file's name holds after the database's file name.
const TEMP_MARK: &str = ".axl-backup-";
const TEMP_SUFFIX: &str = ".tmp";
const CHUNK: usize = 64 * 1024;

/// A directory only its owner can enter (0700 on Unix), removed with everything in it when
/// dropped. `VACUUM INTO` creates its file with the process umask (often 0644), so it writes
/// inside one of these and nobody else can open the copy while it is written; the copy is
/// then made owner-only ([`restrict`]).
pub struct PrivateDir(PathBuf);

impl PrivateDir {
    /// Creates `path` (which must not exist) as a private directory.
    pub fn create(path: PathBuf) -> std::io::Result<Self> {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }

    /// The backup file's path inside it.
    pub fn file(&self) -> PathBuf {
        self.0.join("backup.db")
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Makes `path` readable and writable by its owner only (0600 on Unix; nothing elsewhere).
pub fn restrict(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// The directory and base name temp files use: next to the database file, or the system temp
/// dir for an in-memory database.
fn temp_base(backend: &Backend) -> (PathBuf, String) {
    match backend.sqlite_file() {
        Some(file) => {
            let dir = match file.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => PathBuf::from("."),
            };
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "axl.db".into());
            (dir, name)
        }
        None => (std::env::temp_dir(), "axl-memory.db".into()),
    }
}

/// A fresh temp path for one backup (a [`PrivateDir`] holding the copy).
pub fn temp_path(backend: &Backend) -> PathBuf {
    let (dir, name) = temp_base(backend);
    dir.join(format!(
        "{name}{TEMP_MARK}{}{TEMP_SUFFIX}",
        uuid::Uuid::now_v7()
    ))
}

/// Leftovers younger than this are kept: a backup may still be writing them (another
/// process on the same file, such as the web process beside a restarting worker).
pub const SWEEP_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Removes the backup temp files a crashed server left next to a SQLite database file, if
/// last modified at least [`SWEEP_MIN_AGE`] ago; the number removed. Nothing for PostgreSQL
/// or an in-memory database.
pub fn sweep_stale(backend: &Backend) -> usize {
    sweep_older_than(backend, SWEEP_MIN_AGE)
}

/// [`sweep_stale`] with another minimum age.
pub fn sweep_older_than(backend: &Backend, min_age: std::time::Duration) -> usize {
    if backend.sqlite_file().is_none() {
        return 0;
    }
    let (dir, name) = temp_base(backend);
    let prefix = format!("{name}{TEMP_MARK}");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with(&prefix) && n.ends_with(TEMP_SUFFIX)
        })
        .filter(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= min_age)
        })
        .filter(|e| {
            let p = e.path();
            if p.is_dir() {
                std::fs::remove_dir_all(&p).is_ok()
            } else {
                std::fs::remove_file(&p).is_ok()
            }
        })
        .count()
}

fn sha256_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    let hex = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((size, hex))
}

fn error(status: StatusCode, code: &str, detail: &str) -> Response {
    (status, Json(json!({ "error": code, "detail": detail }))).into_response()
}

pub async fn backup(
    State(state): State<AppState>,
    Extension(_): Extension<Owner>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Response {
    if matches!(state.config.backend, Backend::Postgres(_)) {
        return error(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported",
            BACKUP_USE_PG_DUMP,
        );
    }
    let ip = client_ip(
        &headers,
        &extensions,
        state.config.trusted_proxy_header.as_deref(),
    );
    if let Err(retry_after) = state
        .enroll_limit
        .check(state.store.as_ref(), &ip.to_string(), state.clock.now())
        .await
    {
        return super::rate_limited(retry_after);
    }
    let Ok(permit) = state.backup_lock.clone().try_acquire_owned() else {
        return error(
            StatusCode::CONFLICT,
            "backup_running",
            "another backup is running; try again when it has finished",
        );
    };
    let temp = match PrivateDir::create(temp_path(&state.config.backend)) {
        Ok(d) => d,
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let copy = temp.file();
    match state.store.sqlite_backup_into(&copy).await {
        Ok(()) => {
            if let Err(e) = restrict(&copy) {
                return ApiError::internal(e).into_response();
            }
        }
        Err(StoreError::Unsupported(why)) => {
            return error(StatusCode::NOT_IMPLEMENTED, "unsupported", why);
        }
        Err(e) => {
            eprintln!("axl: backup failed: {e}");
            return ApiError::internal(e).into_response();
        }
    }
    let schema = match state.store.archive_schema().await {
        Ok(s) => s.migrations.last().copied().unwrap_or(0),
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let path = copy.clone();
    let (size, sha) = match tokio::task::spawn_blocking(move || sha256_file(&path)).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return ApiError::internal(e).into_response(),
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let file = match std::fs::File::open(&copy) {
        Ok(f) => f,
        Err(e) => return ApiError::internal(e).into_response(),
    };
    eprintln!("axl: backup: sending {size} bytes (sha256 {sha}, schema {schema}) to {ip}");
    // The reader thread stops when the client goes away (the send fails); the stream owns the
    // temp file and the permit, so both are released when the body is dropped.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(8);
    tokio::task::spawn_blocking(move || {
        let mut file = file;
        loop {
            let mut buf = vec![0u8; CHUNK];
            match file.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    buf.truncate(n);
                    if tx.blocking_send(Ok(Bytes::from(buf))).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
            }
        }
    });
    let held = (temp, permit);
    let stream = futures_util::stream::poll_fn(move |cx| {
        let _ = &held;
        rx.poll_recv(cx)
    });
    let mut res = Body::from_stream(stream).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"axl-backup.db\""),
    );
    if let Ok(v) = HeaderValue::from_str(&sha) {
        h.insert(SHA256_HEADER, v);
    }
    h.insert(SCHEMA_HEADER, HeaderValue::from(schema));
    res
}
