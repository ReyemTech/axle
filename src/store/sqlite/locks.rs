//! Cluster locks on SQLite (see `store::locks`). Two processes can serve one file (the
//! supervised `web` and `worker` children of `axl serve --role all`), so each lock is an
//! exclusive OS file lock (`flock` on Unix, held per open file) on `<database>.locks/<kind>-
//! <bucket>.lock`, the bucket a hash of the key modulo [`BUCKETS`]: the directory holds at
//! most `BUCKETS` files per kind however many tasks merge, and two keys in one bucket are
//! one lock (at worst unrelated work serialises, as with Postgres's hashed keys). The files
//! are never deleted, so no process can lock a file another just unlinked. Like the Postgres
//! locks, every key is tried at once; a caller that misses one drops what it got and retries
//! after a short, growing pause, so nobody waits while holding a lock. The locks go when the
//! guard drops, or when the process dies. A lock file that cannot be created, opened or
//! locked is an error (`StoreError::LockFailed`): the caller never runs unlocked. An
//! in-memory database is one process's alone: its guard holds nothing.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::store::{ClusterGuard, ClusterLock, StoreError, StoreResult};

use super::SqliteStore;

/// How long `cluster_lock` keeps trying before `StoreError::LockTimedOut` (as on Postgres).
const LOCK_WAIT: Duration = Duration::from_secs(30);
const FIRST_PAUSE: Duration = Duration::from_millis(5);
const MAX_PAUSE: Duration = Duration::from_millis(100);
/// Lock files per kind.
const BUCKETS: u64 = 256;

fn kind_name(kind: ClusterLock) -> &'static str {
    match kind {
        ClusterLock::WakeRouting => "wake-routing",
        ClusterLock::UiMerge => "ui-merge",
        ClusterLock::FindingsEmbeddings => "findings-embeddings",
    }
}

/// The lock file of `key`: its kind and its bucket (the key's SHA-256 modulo [`BUCKETS`]).
fn lock_file(dir: &Path, kind: ClusterLock, scope: &str, key: &str) -> PathBuf {
    let digest = Sha256::digest(format!("{scope}:{key}").as_bytes());
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    let bucket = u64::from_be_bytes(head) % BUCKETS;
    dir.join(format!("{}-{bucket:03}.lock", kind_name(kind)))
}

/// Every file locked, or `None` when one is held elsewhere (what was taken is released).
fn try_all(paths: &[PathBuf]) -> std::io::Result<Option<Vec<File>>> {
    let mut held = Vec::with_capacity(paths.len());
    for path in paths {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => held.push(file),
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    Ok(Some(held))
}

impl SqliteStore {
    pub(super) async fn cluster_lock(
        &self,
        kind: ClusterLock,
        keys: &[String],
    ) -> StoreResult<ClusterGuard> {
        let Some(dir) = self.db.lock_dir() else {
            return Ok(ClusterGuard::local());
        };
        let mut paths: Vec<PathBuf> = keys
            .iter()
            .map(|key| lock_file(&dir, kind, self.db.scope(), key))
            .collect();
        paths.sort();
        paths.dedup();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Err(StoreError::LockFailed(format!(
                "cannot create {}: {e}",
                dir.display()
            )));
        }
        let deadline = tokio::time::Instant::now() + LOCK_WAIT;
        let mut pause = FIRST_PAUSE;
        loop {
            match try_all(&paths) {
                Ok(Some(files)) => return Ok(ClusterGuard::holding(files)),
                Ok(None) => {}
                Err(e) => {
                    return Err(StoreError::LockFailed(format!(
                        "cannot lock in {}: {e}",
                        dir.display()
                    )));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(StoreError::LockTimedOut);
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }
}
