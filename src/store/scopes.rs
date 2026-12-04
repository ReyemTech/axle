//! Scopes: the types `Storage` shares across backends, and the storage of a database that
//! holds one scope.
//!
//! Every `Store` handle runs in one scope, a row of the unscoped `scopes` table. Every
//! database starts with one, `default`, whose handle is the store `open_store` returns.
//! `scope_of_key` reads `scope_keys`, which the store writes in the same transaction as each
//! token, enrollment and hook.
//!
//! SQLite holds one scope (`create_scope` is refused with `StoreError::SingleScope`).
//! PostgreSQL holds several, each enforced by forced row-level security, but only while the
//! runtime role is subject to it: under a role that bypasses it (`Isolation::Bypassed`),
//! `create_scope` is refused and `open_storage` refuses a database that already holds more
//! than one scope, disabled ones included (their rows remain).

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
    /// Row-level security does not apply to the PostgreSQL runtime role: it is a superuser,
    /// has `BYPASSRLS`, or owns a scoped table whose security is not forced.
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
    /// A handle on the same database bound to `scope`; `None` on a backend that holds one
    /// scope.
    fn rebound(&self, _scope: ScopeId) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }
    /// Adds an active scope named `name`. `StoreError::SingleScope` on a backend that holds
    /// one scope.
    async fn insert_scope(&self, _name: &str, _now: OffsetDateTime) -> StoreResult<ScopeInfo> {
        Err(StoreError::SingleScope)
    }
}

/// The storage of a database, backed by its `scopes` table. `store` is bound to the
/// `default` scope; a handle for another scope is `store` rebound (PostgreSQL only).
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
        let active = self
            .store
            .scope_row(scope)
            .await?
            .is_some_and(|s| s.state == ScopeState::Active);
        if !active {
            return Ok(None);
        }
        if scope == self.store.bound_scope() {
            return Ok(Some(self.store.clone() as Arc<dyn Store>));
        }
        Ok(self
            .store
            .rebound(scope)
            .map(|s| Arc::new(s) as Arc<dyn Store>))
    }

    async fn scope_by_name(&self, name: &str) -> StoreResult<Option<ScopeInfo>> {
        self.store.scope_named(name).await
    }

    async fn create_scope(&self, name: &str, now: OffsetDateTime) -> StoreResult<ScopeInfo> {
        // A role that bypasses row-level security would see every scope's rows: it may serve
        // one scope, never two.
        if let Isolation::Bypassed { role } = self.store.isolation().await? {
            return Err(StoreError::IsolationBypassed { role });
        }
        self.store.insert_scope(name, now).await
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
