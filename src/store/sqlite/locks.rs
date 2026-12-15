//! Cluster locks on SQLite (see `store::locks`): one process serves the database, so the
//! callers' in-process locks already serialise and the guard holds nothing.

use crate::store::{ClusterGuard, ClusterLock, StoreResult};

use super::SqliteStore;

impl SqliteStore {
    pub(super) async fn cluster_lock(
        &self,
        _kind: ClusterLock,
        _keys: &[String],
    ) -> StoreResult<ClusterGuard> {
        Ok(ClusterGuard::local())
    }
}
