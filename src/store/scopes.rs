//! Scopes: the types `Storage` shares across backends, and the storage of a database that
//! holds one scope.
//!
//! Every `Store` handle runs in one scope, a row of the unscoped `scopes` table. Every
//! database starts with one, `default`, and today holds exactly one: its handle is the store
//! `open_store` returns, `create_scope` is refused with `StoreError::SingleScope`, and
//! `scope_of_key` reads `scope_keys`, which the store writes in the same transaction as each
//! token, enrollment and hook.

use std::sync::Arc;

use async_trait::async_trait;
use time::OffsetDateTime;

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

/// The name of the scope every database starts with (created by migration, its id a random
/// UUIDv7).
pub const DEFAULT_SCOPE_NAME: &str = "default";

impl ScopeKeyKind {
    /// The `scope_keys.kind` text.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::EnrollSecret => "enroll_secret",
            Self::EnrollUserCode => "enroll_user_code",
            Self::Hook => "hook",
        }
    }
}

/// What `TableScopes` asks of a backend beyond `Store`: reads of the unscoped `scopes` and
/// `scope_keys` tables.
#[async_trait]
pub(crate) trait ScopeBackend: Store + 'static {
    /// The scope this handle is bound to.
    fn bound_scope(&self) -> ScopeId;
    /// At most `limit` scopes whose id is after `after`, ordered by id.
    async fn scope_rows(&self, after: Option<ScopeId>, limit: u32) -> StoreResult<Vec<ScopeInfo>>;
    async fn scope_named(&self, name: &str) -> StoreResult<Option<ScopeInfo>>;
    async fn scope_row(&self, id: ScopeId) -> StoreResult<Option<ScopeInfo>>;
    /// The scope `scope_keys` maps the key `hash` of `kind` to.
    async fn key_scope(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<Option<ScopeId>>;
    async fn isolation(&self) -> StoreResult<Isolation>;
}

/// The storage of a database, backed by its `scopes` table. Both backends serve one scope
/// today, the one the handle was bound to at connect: `create_scope` is refused with
/// `StoreError::SingleScope` (on PostgreSQL until row-level security lands).
pub(crate) struct TableScopes<S> {
    store: Arc<S>,
}

impl<S: ScopeBackend> TableScopes<S> {
    pub(crate) fn new(store: S) -> Self {
        Self {
            store: Arc::new(store),
        }
    }
}

#[async_trait]
impl<S: ScopeBackend> Storage for TableScopes<S> {
    async fn scope(&self, scope: ScopeId) -> StoreResult<Option<Arc<dyn Store>>> {
        if scope != self.store.bound_scope() {
            return Ok(None);
        }
        let active = self
            .store
            .scope_row(scope)
            .await?
            .is_some_and(|s| s.state == ScopeState::Active);
        Ok(active.then(|| self.store.clone() as Arc<dyn Store>))
    }

    async fn scope_by_name(&self, name: &str) -> StoreResult<Option<ScopeInfo>> {
        self.store.scope_named(name).await
    }

    async fn create_scope(&self, _name: &str, _now: OffsetDateTime) -> StoreResult<ScopeInfo> {
        Err(StoreError::SingleScope)
    }

    async fn list_scopes(&self, after: Option<ScopeId>, limit: u32) -> StoreResult<Vec<ScopeInfo>> {
        if limit == 0 {
            return Ok(vec![]);
        }
        self.store.scope_rows(after, limit).await
    }

    async fn scope_of_key(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<Option<ScopeId>> {
        self.store.key_scope(kind, hash).await
    }

    async fn isolation(&self) -> StoreResult<Isolation> {
        self.store.isolation().await
    }
}
