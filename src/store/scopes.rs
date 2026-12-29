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

/// What one `Storage::purge_scope` call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PurgeProgress {
    /// Rows deleted (and self-references nulled) in scoped tables by this call.
    pub deleted: u64,
    /// The scope is gone: its rows, keys, grants and `scopes` row.
    pub done: bool,
}

/// The order a purge empties the 112 scoped tables in: every table comes before the tables
/// it references (read from the foreign-key graph; `tests/pg_rls.rs` pins it), so no
/// delete waits on a child row or fires an `ON DELETE` action.
pub const PURGE_ORDER: [&str; 112] = [
    // Derived rollups and snapshots: they reference nothing and nothing references them.
    "autonomy_snapshots",
    "rollup_state",
    "usage_rollup",
    "task_flow_rollup",
    "task_flow",
    "ci_episodes",
    "delivery_merge_hunks",
    "delivery_merge_files",
    "delivery_merges",
    "merge_queue_events",
    "delivery_waits",
    // No scoped table references these.
    "account_limits",
    "limit_continuations",
    "limit_stops",
    "admin_grants",
    "agent_cursors",
    "delegations",
    "dependency_notices",
    "effects_queue",
    "delivery_hooks",
    "delivery_signals",
    "delivery_versions",
    "engine_actions",
    "engine_marks",
    "engine_observations",
    "engine_patch_drift",
    "engine_sends",
    "engine_shadow_diffs",
    "engine_work",
    "enrollments",
    "file_reservations",
    "fleet_run_events",
    "fleet_run_github_tokens",
    "fleet_run_logs",
    "forge_accounts",
    "forge_credentials",
    "forge_webhook_deliveries",
    "forge_webhook_health",
    "extension_audit",
    "sources",
    "source_disables",
    "plugin_installs",
    "plugin_answers",
    "github_cache",
    "github_health",
    "extension_approvals",
    "event_sinks",
    "host_aliases",
    "host_releases",
    "message_recipients",
    "needs_you_hides",
    "operator_task_dispatches",
    "outbox",
    "pending_pr_merges",
    "pending_wakes",
    "pr_gone",
    "pr_snapshots",
    "process_observations",
    "project_finding_events",
    "pending_changes",
    "snapshot_files",
    "config_blobs",
    "config_snapshots",
    "config_bindings",
    "extension_registries",
    "rate_buckets",
    "project_aliases",
    "project_delivery",
    "project_forge_repos",
    "task_source_effects",
    "external_refs",
    "project_task_sources",
    "project_wake_settings",
    "review_findings",
    "review_receipts",
    "server_settings",
    "session_handoffs",
    "session_limit_accounts",
    "session_runtime",
    "turn_reminders",
    "session_tools",
    "session_skills",
    "setting_events",
    "settings",
    "task_branch_hunks",
    "task_events",
    "task_links",
    "task_projects",
    "task_spans",
    "task_stages",
    "task_workspaces",
    "ui_sessions",
    "untracked_prs",
    "usage_allocations",
    "wake_attempts",
    "fleet_credential_fetches",
    "fleet_credential_bindings",
    "fleet_credential_audit",
    "fleet_credentials",
    // Referenced only by the tables above.
    "fleet_runs",
    "fleet_nodes",
    "messages",
    "project_findings",
    "review_jobs",
    "runners",
    "task_prs",
    "usage_records",
    // The core, children first.
    "tasks",
    "standing_jobs",
    "sessions",
    "agents",
    "projects",
];

/// Self-references a purge nulls (in batches, counted in `deleted`) before deleting the
/// table's rows, so a row never waits on another row of the same table.
pub const PURGE_SELF_REFS: [(&str, &[&str]); 6] = [
    ("fleet_runs", &["retry_of"]),
    ("messages", &["reply_to"]),
    ("project_findings", &["superseded_by"]),
    ("tasks", &["parent_id", "origin_task_id", "waiting_task_id"]),
    ("agents", &["merged_into"]),
    ("projects", &["merged_into"]),
];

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
    /// `Storage::disable_scope`. On a backend that holds one scope, that scope is `default`
    /// (and the last active one).
    async fn disable_scope_row(&self, scope: ScopeId, _now: OffsetDateTime) -> StoreResult<()> {
        match self.scope_row(scope).await? {
            None => Err(StoreError::NotFound("scope")),
            Some(s) if s.name == DEFAULT_SCOPE_NAME => Err(StoreError::DefaultScope),
            Some(_) => Err(StoreError::LastActiveScope),
        }
    }
    /// `Storage::enable_scope`. On a backend that holds one scope, it is always active.
    async fn enable_scope_row(&self, scope: ScopeId) -> StoreResult<()> {
        match self.scope_row(scope).await? {
            None => Err(StoreError::NotFound("scope")),
            Some(_) => Ok(()),
        }
    }
    /// `Storage::purge_scope`. On a backend that holds one scope, it is always active.
    async fn purge_batch(
        &self,
        scope: ScopeId,
        _batch: u32,
        _now: OffsetDateTime,
    ) -> StoreResult<PurgeProgress> {
        match self.scope_row(scope).await? {
            None => Ok(PurgeProgress {
                deleted: 0,
                done: true,
            }),
            Some(_) => Err(StoreError::ScopeActive),
        }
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

    async fn disable_scope(&self, scope: ScopeId, now: OffsetDateTime) -> StoreResult<()> {
        self.store.disable_scope_row(scope, now).await
    }

    async fn enable_scope(&self, scope: ScopeId) -> StoreResult<()> {
        self.store.enable_scope_row(scope).await
    }

    async fn disabled_scope(&self, scope: ScopeId) -> StoreResult<Option<Arc<dyn Store>>> {
        let disabled = self
            .store
            .scope_row(scope)
            .await?
            .is_some_and(|s| s.state == ScopeState::Disabled);
        if !disabled {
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

    async fn purge_scope(
        &self,
        scope: ScopeId,
        batch: u32,
        now: OffsetDateTime,
    ) -> StoreResult<PurgeProgress> {
        self.store.purge_batch(scope, batch, now).await
    }
}
