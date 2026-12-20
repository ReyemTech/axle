//! The pieces of `/v1/admin/backup` the CLI shares with the server.

use std::path::{Path, PathBuf};

/// The backup's SHA-256, lower-case hex.
pub const SHA256_HEADER: &str = "x-axl-backup-sha256";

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

/// The file a `sqlite:` URL names, read exactly as SQLx opens it (the text after
/// `sqlite://` or `sqlite:` up to `?`, percent-decoded; no host part), or `None` for an
/// in-memory database or a URL SQLx would refuse.
pub fn sqlite_url_file(url: &str) -> Option<std::path::PathBuf> {
    let url = url.trim();
    if !url.starts_with("sqlite:") {
        return None;
    }
    let query = url.split_once('?').map_or("", |(_, q)| q);
    if url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| k == "mode" && v == "memory") {
        return None;
    }
    let opts: sqlx::sqlite::SqliteConnectOptions = url.parse().ok()?;
    let file = opts.get_filename();
    let text = file.to_string_lossy();
    if text.is_empty() || text.starts_with("file:sqlx-in-memory") {
        return None;
    }
    Some(file.to_path_buf())
}

/// Why a PostgreSQL database is not backed up by Axle itself.
pub const BACKUP_USE_PG_DUMP: &str =
    "a PostgreSQL database is backed up with pg_dump as a superuser; see docs/deploy/backup.md";
