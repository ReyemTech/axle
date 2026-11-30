//! Scopes: the types `Storage` shares across backends, and the storage of a database that
//! holds one scope.
//!
//! Every `Store` handle runs in one scope. Today a database holds exactly one, kept in
//! memory: its handles are the store `open_store` returns, `create_scope` is refused with
//! `StoreError::SingleScope`, and `scope_of_key` maps every key the database knows to it.

use std::sync::Arc;

use async_trait::async_trait;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Storage, Store, StoreError, StoreResult};
use crate::domain::{ScopeId, ScopeInfo, ScopeState};

/// The kinds of key an unauthenticated request carries, which `Storage::scope_of_key` maps
/// to a scope before any scoped query runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeKeyKind {
    /// A bearer token's hash.
    Token,
    /// An enrollment's secret hash.
    EnrollSecret,
    /// A device enrollment's user-code hash.
    EnrollUserCode,
    /// A deploy hook's id.
    Hook,
}

/// Whether the database enforces the scope boundary for the runtime role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Isolation {
    Enforced,
    /// The PostgreSQL runtime role is a superuser or has `BYPASSRLS`, so row-level security
    /// does not apply to it.
    Bypassed {
        role: String,
    },
}

/// The name of the scope a single-scope database runs in.
pub const DEFAULT_SCOPE_NAME: &str = "default";

/// The id of the one scope of a single-scope database.
pub(crate) fn single_scope_id() -> ScopeId {
    ScopeId::from(Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0001))
}

/// What `SingleScope` asks of a backend beyond `Store`.
#[async_trait]
pub(crate) trait ScopeBackend: Store + 'static {
    /// Whether the database holds the key `hash` of `kind`.
    async fn has_key(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<bool>;
    async fn isolation(&self) -> StoreResult<Isolation>;
}

/// The storage of a database that holds one scope: every handle is the one store.
pub(crate) struct SingleScope<S> {
    info: ScopeInfo,
    store: Arc<S>,
}

impl<S: ScopeBackend> SingleScope<S> {
    /// `store` must be bound to `single_scope_id()`.
    pub(crate) fn new(store: S) -> Self {
        Self {
            info: ScopeInfo {
                id: single_scope_id(),
                name: DEFAULT_SCOPE_NAME.to_string(),
                state: ScopeState::Active,
                created_at: OffsetDateTime::UNIX_EPOCH,
            },
            store: Arc::new(store),
        }
    }
}

#[async_trait]
impl<S: ScopeBackend> Storage for SingleScope<S> {
    async fn scope(&self, scope: ScopeId) -> StoreResult<Option<Arc<dyn Store>>> {
        Ok((scope == self.info.id).then(|| self.store.clone() as Arc<dyn Store>))
    }

    async fn scope_by_name(&self, name: &str) -> StoreResult<Option<ScopeInfo>> {
        Ok((name == self.info.name).then(|| self.info.clone()))
    }

    async fn create_scope(&self, _name: &str, _now: OffsetDateTime) -> StoreResult<ScopeInfo> {
        Err(StoreError::SingleScope)
    }

    async fn list_scopes(&self, after: Option<ScopeId>, limit: u32) -> StoreResult<Vec<ScopeInfo>> {
        let past = after.is_some_and(|a| a >= self.info.id);
        Ok(if past || limit == 0 {
            vec![]
        } else {
            vec![self.info.clone()]
        })
    }

    async fn scope_of_key(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<Option<ScopeId>> {
        Ok(self
            .store
            .has_key(kind, hash)
            .await?
            .then_some(self.info.id))
    }

    async fn isolation(&self) -> StoreResult<Isolation> {
        self.store.isolation().await
    }
}
