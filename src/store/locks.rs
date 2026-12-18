//! Cluster locks: serialise work that spans several transactions (and calls outside the
//! database) across every replica serving one database (`Store::cluster_lock`).
//!
//! On Postgres each is a transaction-level advisory lock held by a transaction on the
//! store's small lock pool (see `postgres::locks`); dropping the guard rolls that
//! transaction back, which releases the locks, so a cancelled request never leaks one. On a
//! SQLite file, which two processes can serve (`axl serve --role all`), each is an OS lock
//! on a file next to the database (see `sqlite::locks`); in-memory SQLite (one process) gets
//! an empty guard, as the callers' in-process locks already serialise everything.

/// What a [`ClusterGuard`] serialises. Each kind is an advisory-lock class of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterLock {
    /// Wake routing that contends for sessions of one project (`WakeService::lock_projects`).
    /// A key is a project id, or `-` for sessions with no project.
    WakeRouting,
    /// One task's **Merge PR** from the UI (`DeliveryService::merge_from_ui`). The key is the
    /// task id.
    UiMerge,
    /// One scope's findings embeddings pass (`service::embeddings::embed_pending`), so
    /// several worker replicas do not pay the provider for the same notes. One key.
    FindingsEmbeddings,
}

/// Holds the cluster locks taken by `Store::cluster_lock` until it is dropped.
#[must_use = "the locks are released when the guard drops"]
pub struct ClusterGuard(Option<Box<dyn std::any::Any + Send>>);

impl ClusterGuard {
    /// A guard holding nothing: the database is one process's alone (in-memory SQLite).
    pub fn local() -> Self {
        Self(None)
    }

    /// A guard that releases its locks when `held` drops.
    pub fn holding(held: impl std::any::Any + Send) -> Self {
        Self(Some(Box::new(held)))
    }

    /// Whether this guard holds locks shared with other processes.
    pub fn is_shared(&self) -> bool {
        self.0.is_some()
    }
}

impl std::fmt::Debug for ClusterGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ClusterGuard")
            .field(&self.is_shared())
            .finish()
    }
}
