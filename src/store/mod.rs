//! Persistence: the `Store` trait and its SQLite / Postgres implementations.
//!
//! Every timestamp written is supplied by the caller (computed from a `Clock`); queries
//! never call `now()` / `CURRENT_TIMESTAMP`.
//!
//! Layout, one module per area (`tasks`, `messages`, `delivery`, `wake`, …): the `Store`
//! trait lives here; the request and outcome types and the rules both backends share live in
//! `store/<area>.rs`, re-exported from here, so callers name them `store::X` as before. Each
//! backend directory has the same areas as inherent methods (`sqlite/<area>.rs`,
//! `postgres/<area>.rs`), helpers several areas use in its `common.rs`, and a `mod.rs` whose
//! `impl Store` only delegates to those methods.

pub mod archive;
pub mod cache;
pub mod metered;
pub mod migrate;
pub mod postgres;
pub mod rollup;
pub mod sqlite;

mod admin_grants;
mod auth;
mod autonomy;
mod branch_hunks;
mod capabilities;
mod delegations;
mod delivery;
mod delivery_merges;
mod delivery_waits;
mod effects;
mod engine;
mod events;
mod fleet;
mod fleet_credentials;
mod forge;
mod github;
mod handoffs;
mod hosts;
mod knowledge;
mod leader;
mod limit_stops;
mod links;
mod locks;
mod messages;
mod metrics;
mod needs_you;
mod notices;
mod operator_dispatch;
mod options;
mod patch_drift;
mod plugin_installs;
mod process_metrics;
mod projects;
mod registry;
mod reservations;
mod review_jobs;
mod scopes;
mod sessions;
mod signals;
mod source_updates;
mod standing_jobs;
mod task_sources;
mod task_spans;
mod tasks;
mod ui_sessions;
mod untracked;
mod velocity;
mod wake;
mod wake_queue;
mod webhooks;
mod workspace;

pub use crate::shared::account_limits::*;
pub use crate::shared::models::*;
pub use crate::shared::usage::*;
pub use admin_grants::*;
pub use auth::*;
pub use autonomy::*;
pub use branch_hunks::*;
pub use capabilities::*;
pub use delegations::*;
pub use delivery::*;
pub use delivery_merges::*;
pub use delivery_waits::*;
pub use effects::*;
pub use engine::*;
pub use events::*;
pub use fleet::*;
pub use fleet_credentials::*;
pub use forge::*;
pub use github::*;
pub use handoffs::*;
pub use hosts::*;
pub use knowledge::*;
pub use leader::*;
pub use limit_stops::stop_id;
pub use links::*;
pub use locks::*;
pub use messages::*;
pub use metrics::*;
pub use needs_you::*;
pub use notices::*;
pub use operator_dispatch::*;
pub use options::*;
pub use patch_drift::*;
pub use plugin_installs::*;
pub use process_metrics::*;
pub use projects::*;
pub use registry::*;
pub use reservations::*;
pub use review_jobs::*;
pub use scopes::{
    DEFAULT_SCOPE_NAME, Isolation, PURGE_ORDER, PURGE_SELF_REFS, PurgeProgress, ScopeKeyKind,
};
pub use sessions::*;
pub use signals::*;
pub use source_updates::*;
pub use standing_jobs::*;
pub use task_sources::*;
pub use task_spans::*;
pub use tasks::*;
pub use ui_sessions::*;
pub use untracked::*;
pub use velocity::*;
pub use wake::*;
pub use wake_queue::*;
pub use webhooks::*;
pub use workspace::*;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use time::{Duration, OffsetDateTime};

use crate::config::Backend;
use crate::domain::{
    Actor, Adoption, Agent, AgentId, Billing, DelegationId, DeliverySignal, DeliveryVersion,
    DependUntil, Enrollment, EnrollmentId, FindingId, FleetNodeId, FleetRunId, GithubHealth,
    HealthState, Importance, InboxItem, Message, MessageId, Project, ProjectDelivery, ProjectId,
    ProjectWakeSettings, ScopeId, ScopeInfo, ServerSettings, Session, SessionId, Task, TaskEvent,
    TaskEventKind, TaskId, TaskLink, TaskPr, TaskStageRow, TokenId, TokenInfo, TurnState, UsageId,
    WakeAttempt, WakeChannel, Workspace,
};
use crate::settings::{SettingEvent, SettingScope, StoredSetting};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("invalid source configuration: {0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// `Store::cluster_lock` could not take its locks within the wait it allows: another
    /// replica held one throughout.
    #[error("timed out waiting for a cluster lock")]
    LockTimedOut,
    /// `Store::cluster_lock` could not take its locks at all (on SQLite, its lock files
    /// cannot be created or locked): the caller does not proceed unlocked.
    #[error("cannot take a cluster lock: {0}")]
    LockFailed(String),
    /// A stored value could not be decoded (bad uuid / timestamp text).
    #[error("corrupt stored value: {0}")]
    Corrupt(String),
    /// An archive could not be imported (or written); nothing was committed.
    #[error(transparent)]
    Archive(#[from] archive::ArchiveFault),
    /// `Storage::create_scope` on a database that holds one scope.
    #[error("SQLite holds one scope; use PostgreSQL for several")]
    SingleScope,
    /// `Store::revoke_token_scope` on a token's only grant.
    #[error("this is the token's last scope; revoke the token instead")]
    LastGrant,
    /// A new task's `blocked-by` link would give this blocker more than `MAX_LINKS` links:
    /// the insert was rolled back.
    #[error("task {0} already has the most links allowed ({max})", max = MAX_LINKS)]
    TooManyLinks(crate::domain::TaskId),
    /// Several scopes under a PostgreSQL role that bypasses row-level security: refused by
    /// `create_scope`, and by `open_storage` when the database already holds them.
    #[error(
        "the PostgreSQL role {role} bypasses row-level security (a superuser, BYPASSRLS, or \
         the owner of a table whose security is not forced), so it cannot serve several \
         scopes; connect DATABASE_URL as a NOSUPERUSER NOBYPASSRLS role that owns nothing, \
         and run migrations as the owner with AXL_MIGRATE_DATABASE_URL"
    )]
    IsolationBypassed { role: String },
    /// `open_store` on a database that holds several scopes.
    #[error("the database holds several scopes; open it with open_storage")]
    SeveralScopes,
    /// `Storage::disable_scope` on the only active scope.
    #[error("the last active scope cannot be disabled")]
    LastActiveScope,
    /// `Storage::disable_scope` on the `default` scope, which every storage binds at open.
    #[error("the default scope cannot be disabled")]
    DefaultScope,
    /// `Storage::purge_scope` on a scope that is still active.
    #[error("disable the scope before purging it")]
    ScopeActive,
    /// The backend cannot do this (`Store::sqlite_backup_into` on PostgreSQL).
    #[error("{0}")]
    Unsupported(&'static str),
}

pub type StoreResult<T> = Result<T, StoreError>;

/// Maximum number of outbox rows deleted per retention statement.
pub const OUTBOX_PRUNE_BATCH: u32 = 5_000;

pub use crate::shared::backup::BACKUP_USE_PG_DUMP;

/// A stored count or limit as `u32`.
fn to_u32(n: i64) -> StoreResult<u32> {
    u32::try_from(n).map_err(|_| StoreError::Corrupt(format!("{n} out of range")))
}

#[async_trait]
pub trait Store: Send + Sync {
    /// A trivial round trip, for the readiness probe.
    async fn ping(&self) -> StoreResult<()>;

    /// The scope every operation of this handle runs in.
    fn scope_id(&self) -> ScopeId;

    // ---- tokens ----

    /// Stores a new token by the hex SHA-256 `hash` of its plaintext.
    async fn insert_token(
        &self,
        id: TokenId,
        label: &str,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// Read only: the unrevoked token whose hash is `hash` and which is granted this
    /// handle's scope, while that scope is active. Every request runs it, so a revocation
    /// (by any process on the database) refuses the very next request.
    /// A token whose `expires_at` is at or before `now` is refused like a revoked one.
    async fn check_token(&self, hash: &str, now: OffsetDateTime) -> StoreResult<Option<TokenId>>;
    /// Sets the token's `last_used_at = now` (never moving it back), if it is unrevoked and
    /// granted this handle's scope; otherwise does nothing.
    async fn stamp_token_used(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()>;
    /// Sets `revoked_at` (once; revoking again is a no-op). `NotFound` for an unknown token
    /// or one not granted this handle's scope.
    async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()>;
    /// Every agent token granted this handle's scope (revoked ones too), oldest first; node
    /// and run tokens are listed on the Fleet page instead. Tokens are
    /// server-level; `token_grants` says which scopes each may act in.
    async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>>;
    /// The active scopes `token` is granted, by name. A request runs in one of them
    /// (`X-Axl-Scope`, or the only one).
    async fn token_scopes(&self, token: TokenId) -> StoreResult<Vec<ScopeInfo>>;
    /// `token_scopes` of every unrevoked token `list_tokens` returns, in one read: the
    /// active scopes each is granted, by name. A token with no active scope is absent.
    async fn listed_token_scopes(&self) -> StoreResult<HashMap<TokenId, Vec<ScopeInfo>>>;
    /// `check_token` and `token_scopes` in one read: the unrevoked token whose hash is
    /// `hash`, granted this handle's scope while that scope is active, with the active scopes
    /// it is granted (by name). `None` exactly when `check_token` is. Every request runs it,
    /// so like `check_token` it is never cached.
    /// Also returns the token's label, kind and role.
    async fn check_token_scopes(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<VerifiedToken>>;
    /// Every unrevoked operator token granted this handle's scope (the paired devices),
    /// oldest first.
    async fn list_operator_tokens(&self) -> StoreResult<Vec<OperatorToken>>;
    /// Grants `token` the scope `scope`: `true` when newly granted, `false` when it already
    /// was. `NotFound` for an unknown token or scope.
    async fn grant_token_scope(
        &self,
        token: TokenId,
        scope: ScopeId,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Takes `scope` from `token`: `true` when it was granted. Taking a token's last grant is
    /// refused with `StoreError::LastGrant` (revoke the token instead), so a live token can
    /// always act somewhere and is still listed.
    async fn revoke_token_scope(&self, token: TokenId, scope: ScopeId) -> StoreResult<bool>;

    // ---- enrollments ----

    /// Stores a new enrollment. In the same transaction, `pending` / `approved` rows whose
    /// `expires_at <= now` become `expired` and rows expired more than a day ago are deleted.
    async fn insert_enrollment(&self, e: &NewEnrollment<'_>) -> StoreResult<()>;
    /// Redeems a one-time code: one transaction that moves the `code` enrollment from
    /// `pending` to `consumed` (recording `host`) and inserts `token`, labelled from the row
    /// (see `enrollment_token_label`). `None` when the code is unknown, used or expired; no
    /// token is created then.
    async fn consume_code(
        &self,
        secret_hash: &str,
        host: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<Option<Enrollment>>;
    /// The pending, unexpired device enrollment with this user-code hash.
    async fn device_by_user_code(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>>;
    /// Approves or denies a pending, unexpired device enrollment; `None` if it is neither.
    /// Approving an operator enrollment records `role` (`device` when `None`) for the token
    /// its poll mints; any other purpose ignores it.
    async fn decide_device(
        &self,
        id: EnrollmentId,
        approve: bool,
        role: Option<crate::domain::OperatorRole>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>>;
    /// The device flow's poll: an `approved`, unexpired enrollment is consumed and `token`
    /// inserted in one transaction; otherwise the row's state is reported. A poll less than
    /// `interval` after one that answered `Pending` answers `SlowDown` and changes nothing.
    async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        interval: time::Duration,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome>;
    /// Moves a `pending`, unexpired enrollment to `denied` (the UI's Revoke); `false` if it
    /// was not pending.
    async fn cancel_enrollment(&self, id: EnrollmentId, now: OffsetDateTime) -> StoreResult<bool>;
    /// Pending, unexpired enrollments, newest first.
    async fn list_pending_enrollments(&self, now: OffsetDateTime) -> StoreResult<Vec<Enrollment>>;

    // ---- events ----

    /// Appends an event to the outbox. The MVP's one replica delivers it in-process right
    /// after the insert, so the row is written as published (`published_at = now`); a
    /// multi-replica relay would insert it unpublished instead.
    async fn insert_outbox(
        &self,
        kind: &str,
        project: Option<ProjectId>,
        payload: &serde_json::Value,
        now: OffsetDateTime,
    ) -> StoreResult<i64>;
    /// The greatest outbox sequence committed in this scope, or zero when empty.
    async fn outbox_high_watermark(&self) -> StoreResult<i64>;
    /// A consistent startup watermark and the recent committed sequences at that snapshot.
    async fn outbox_start_cursor(&self, lookback: i64) -> StoreResult<OutboxCursor>;
    /// This scope's outbox rows with `seq > after`, ascending and capped by `limit`.
    async fn relay_outbox_since(&self, after: i64, limit: u32) -> StoreResult<Vec<OutboxRow>>;
    /// A listener subscribed to this store's scoped event channel on PostgreSQL. SQLite has
    /// no cross-process notification listener and returns `None`.
    async fn outbox_listener(&self) -> StoreResult<Option<sqlx::postgres::PgListener>>;
    /// Deletes this scope's outbox rows created before `before`, at most `batch` per
    /// statement (each its own short write), until none is left; returns how many it deleted.
    async fn prune_outbox(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64>;
    /// This scope's outbox rows of the given `kinds` whose payload names `session`, that
    /// were created at or after `since` and come after `after_seq` (0: from the start),
    /// oldest first, at most `limit`: one page of a bridge's replay of what it missed while
    /// switching binaries.
    async fn outbox_since(
        &self,
        session: SessionId,
        kinds: &[&str],
        since: OffsetDateTime,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<OutboxEvent>>;

    // ---- projects ----

    /// Creates the project on first contact; an existing project is returned unchanged
    /// (its display name is never overwritten).
    async fn upsert_project(
        &self,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project>;
    async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>>;
    async fn get_project(&self, id: ProjectId) -> StoreResult<Option<Project>>;
    /// All projects ordered by key.
    async fn list_projects(&self) -> StoreResult<Vec<Project>>;
    // ---- task sources ----

    async fn set_task_source_config(&self, config: &TaskSourceConfig) -> StoreResult<()>;
    async fn get_task_source_config(
        &self,
        project: ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<TaskSourceConfig>>;
    /// Lists this scope's source bindings for a source and host, including disabled bindings.
    async fn list_task_source_configs(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Vec<TaskSourceConfig>>;
    /// All task-source bindings in the current scope, for bounded source reconciliation.
    async fn list_all_task_source_configs(&self) -> StoreResult<Vec<TaskSourceConfig>>;
    /// Inserts the scoped external identity once. Returns true only for the winning insert.
    async fn insert_external_ref(&self, external_ref: &ExternalRef) -> StoreResult<bool>;
    async fn get_external_ref(
        &self,
        source: &str,
        host: &str,
        external_id: &str,
    ) -> StoreResult<Option<ExternalRef>>;
    /// The newest ref (by `created_at`, then `external_id`) for a source and host.
    async fn latest_external_ref(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<ExternalRef>>;
    /// How many refs of `source` in `project` were created at or after `since`.
    async fn count_external_refs_since(
        &self,
        source: &str,
        project: ProjectId,
        since: OffsetDateTime,
    ) -> StoreResult<u32>;
    async fn list_external_refs_for_task(&self, task: TaskId) -> StoreResult<Vec<ExternalRef>>;
    async fn list_external_refs_for_tasks(&self, tasks: &[TaskId])
    -> StoreResult<Vec<ExternalRef>>;
    /// Inserts a durable effect once by its scoped idempotency key.
    async fn enqueue_task_source_effect(&self, effect: &NewTaskSourceEffect) -> StoreResult<bool>;
    /// Leases due effects, reclaiming expired leases and incrementing attempts.
    async fn claim_task_source_effects(
        &self,
        claim: TaskSourceEffectClaim,
    ) -> StoreResult<Vec<TaskSourceEffect>>;
    /// Completes an effect only for its current attempt and unexpired lease.
    async fn complete_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Schedules a retry only for its current attempt and unexpired lease.
    async fn retry_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        available_at: OffsetDateTime,
        last_error: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    async fn task_source_effect_health(
        &self,
        project: ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<TaskSourceEffectHealth>;
    /// Adds shared scheduling metadata once per kind and stable domain key.
    async fn enqueue_effect(&self, effect: &NewQueuedEffect) -> StoreResult<bool>;
    /// Claims due rows, fencing each claim with a fresh token and a finite lease.
    async fn claim_effects(&self, claim: EffectClaim) -> StoreResult<Vec<QueuedEffect>>;
    /// Settles a leased row. `next_attempt_at = None` completes it; otherwise it retries or
    /// dead-letters after its configured attempt limit.
    async fn settle_effect(&self, settlement: &EffectSettlement) -> StoreResult<bool>;
    /// Releases a claim as a hold without charging an attempt.
    async fn hold_effect(&self, settlement: &EffectSettlement) -> StoreResult<bool>;
    /// Extends a live lease only for its current fencing token.
    async fn renew_effect(&self, renewal: EffectRenewal) -> StoreResult<bool>;
    /// Reopens a dead row for an authorized, audited manual retry; refuses the rows
    /// `retry_refusal` names.
    async fn retry_dead_effect(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<bool>;
    /// Reopens a dead row and records its owner retry audit in the same transaction.
    async fn retry_dead_effect_audited(
        &self,
        id: uuid::Uuid,
        now: OffsetDateTime,
        audit: &ExtensionAuditWrite,
    ) -> StoreResult<bool>;
    /// Lists dead rows and effects whose retry or lease is due for attention.
    async fn list_stuck_effects(&self, query: StuckEffectsQuery) -> StoreResult<Vec<QueuedEffect>>;
    /// `claim_effects`, for rows of `kind` only.
    async fn claim_effects_of_kind(
        &self,
        kind: &str,
        claim: EffectClaim,
    ) -> StoreResult<Vec<QueuedEffect>>;
    /// The rows of `kind` whose `effect_key` is one of `keys`, in any state.
    async fn effects_by_key(&self, kind: &str, keys: &[String]) -> StoreResult<Vec<QueuedEffect>>;
    /// Cancels the row of `kind` and `key` while it is `pending` or `leased` (a lease is
    /// broken), recording `reason` as its `last_error_class`. `false` when it was already
    /// done, dead or cancelled, or there is none.
    async fn cancel_effect_by_key(
        &self,
        kind: &str,
        key: &str,
        reason: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// `transition_task`, enqueueing `effect` (`INSERT`, a duplicate key ignored) in the same
    /// transaction when the transition applies.
    async fn transition_task_with_effect(
        &self,
        req: &TransitionRequest,
        effect: &NewQueuedEffect,
    ) -> StoreResult<Option<Transitioned>>;
    /// The owner's open rows of agent mail about `task`, other than plans, oldest first:
    /// read, unread and snoozed alike (an archive closes one).
    async fn open_owner_mail(&self, task: TaskId) -> StoreResult<Vec<Message>>;
    /// Approves a plan automatically (see [`PlanAutoApproval`]).
    async fn approve_plan_auto(&self, a: &PlanAutoApproval) -> StoreResult<PlanAutoApproved>;
    /// The newest task, message or linked pull-request snapshot timestamp for each project.
    async fn project_activity(&self) -> StoreResult<Vec<ProjectActivity>>;
    /// Changes only the display name; `NotFound` if the project does not exist.
    async fn rename_project(&self, id: ProjectId, display_name: &str) -> StoreResult<()>;
    /// Records one App installation's repository listing (see [`ForgeRepoSync`]), in
    /// transactions of [`FORGE_SYNC_CHUNK`] repositories. Each key resolves as
    /// `get_project_by_key` does (a live key, then an alias); a project is created only when
    /// nothing resolves, and `local/` keys are skipped. Each repository's link is upserted
    /// visible, seen now. Only a `complete` listing then marks this installation's links not
    /// seen since `run_started` gone; links are never deleted.
    async fn sync_forge_repos(&self, sync: ForgeRepoSync<'_>) -> StoreResult<ForgeRepoSyncOutcome>;
    /// Hides the project from the default project lists (`hidden_at = now`), or shows it
    /// again; `NotFound` if the project does not exist. Hiding an already hidden project
    /// keeps its first `hidden_at`.
    async fn set_project_hidden(
        &self,
        id: ProjectId,
        hidden: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// The repository links of `project` (a merged project's id names its survivor), or of
    /// every project when `None`, each with its installation's account when that row is
    /// still there; ordered by project, then visible first, most recently seen first. One
    /// statement, so a page reads every project's links at once.
    async fn list_project_forge_links(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<ProjectForgeLink>>;

    // ---- delivery settings ----

    /// The project's stored delivery settings; `None` when it has none (no stages).
    async fn get_project_delivery(
        &self,
        project: ProjectId,
    ) -> StoreResult<Option<ProjectDelivery>>;
    /// Every stored delivery settings row, ordered by project id.
    async fn list_project_delivery(&self) -> StoreResult<Vec<ProjectDelivery>>;
    /// Upserts `d` and, in the same transaction, recomputes every `delivering` task of the
    /// project with `completion_target(d.stages, …)`: a task whose target is `Done` becomes
    /// `done` (`done_at = updated_at = d.updated_at`, `version` bumped) with a `delivered`
    /// event (actor the human, note `delivered_note(&d.stages)`, `token` recorded). Done tasks
    /// are never reopened. The parent rule then runs for the parents of moved tasks (as after
    /// any child change). With `unblock`, every task that became `done` unblocks its waiting
    /// tasks in the same transaction (see `UnblockRule`; actor the human). Returns the tasks
    /// moved, as updated (those the stages finished and the parents the parent rule moved),
    /// the tasks the stages finished themselves (with any `children_complete` each recorded)
    /// and the tasks unblocked. A task with a child that is not `done` or `cancelled` is not
    /// finished.
    async fn set_project_delivery(
        &self,
        d: &ProjectDelivery,
        token: Option<TokenId>,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied>;
    /// Recomputes delivering tasks using the project's current stored stages, read and
    /// protected in the same transaction as completion. Does not update project settings.
    /// This is for reconciliation after an earlier settings snapshot was enumerated; a
    /// concurrent settings save is serialized and its latest stage list wins.
    async fn reconcile_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied>;
    /// Rewrites the project's `project_delivery` row from its effective Release and deploy
    /// settings (`Effective::delivery`), resolved from the durable settings rows and config
    /// files inside the same transaction as the write (on Postgres under the settings and
    /// config locks, shared), then recomputes its delivering tasks as `set_project_delivery`
    /// does (`updated_at` is `now`). So no value computed from older settings is ever
    /// written. `None` when the row already holds those values and `force` is off: nothing is
    /// written. A folded project writes its survivor's row; `NotFound` for an unknown one.
    async fn sync_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        force: bool,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<StagesApplied>>;

    // ---- delivery: PR links and completion ----

    /// Adds `req.pr` to `req.task`'s stack in one transaction (the task row is locked
    /// first). Refused (`Closed`) for a `cancelled` task. A done task may take a late PR link;
    /// when it is numbered and the project has delivery stages, the task starts `delivering`.
    /// A PR the task already holds
    /// is `Unchanged`; a task whose own stage reached `merged` gives `AlreadyMerged` (its
    /// current PR's number). A PR whose `(repo, number)` or `url` belongs to another task
    /// gives `TakenBy`. On link: appends a row (`linked_at = now`), keeps every other row,
    /// sets `delivery_stage = max(current, in_pr)`, records `task_stages(in_pr)` if absent,
    /// bumps `version` / `updated_at = now`, appends `pr_linked` (payload `url`), and reports
    /// the PR's `position` of `of` in stack order. When the task's current PR (`current_pr`)
    /// changes, its `pr` file reservations go.
    async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome>;
    /// `task_update` with a PR and a status change: `link_pr` of `link`, then the guarded
    /// transition `req`, in one transaction (the task row is locked first). Both apply or
    /// neither does: a refused link (any outcome but `Linked` or `Unchanged`) gives
    /// `LinkRefused`, a transition whose guard did not match gives `Missed`.
    async fn link_pr_and_transition(
        &self,
        link: &LinkPrRequest,
        req: &TransitionRequest,
    ) -> StoreResult<LinkedTransition>;
    /// Removes the PR `url` from the task's stack, guarded: the task is not `done` /
    /// `cancelled` / `delivering` and its own stage is before `merged`. Removing the last PR
    /// sets `delivery_stage = NULL`; removing the current PR drops its `pr` reservations.
    /// Bumps `version`, appends `pr_unlinked` (payload `previous_url`). Returns the removed
    /// link; `None` when the task does not hold `url` or the guard did not match.
    async fn unlink_pr(
        &self,
        task: TaskId,
        url: &str,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>>;
    /// The task's current PR: the last open PR of its stack, else the last merged one, else
    /// the last (closed) one (see `current_pr`).
    async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>>;
    /// Every PR of the listed tasks (tasks without one are left out), grouped by task, each
    /// task's PRs in stack order with `position` / `of` filled in.
    async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>>;
    /// The stages a task reached, in stage order.
    async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>>;
    /// Records how the wake of the `unblock` notice `key` went (after the stage move
    /// committed). Only the first outcome is kept: `false` when the notice is missing or
    /// already has one. `reason` is capped at [`NOTICE_REASON_MAX`] characters.
    async fn record_notice_wake(
        &self,
        key: &NoticeKey,
        woke: NoticeWoke,
        reason: &str,
    ) -> StoreResult<bool>;
    /// The dependency notices that name `task` (told to it, or issued for its stages),
    /// oldest first.
    async fn task_notices(&self, task: TaskId) -> StoreResult<Vec<DependencyNotice>>;
    /// The scope's newest dependency notices, newest first, at most `limit`.
    async fn recent_notices(&self, limit: u32) -> StoreResult<Vec<DependencyNotice>>;
    /// The observed (not implied) Released rows of the direct subtasks of the listed tasks,
    /// each with its parent's id, newest first: the board's subtask version chips.
    async fn subtask_releases(
        &self,
        parents: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, TaskStageRow)>>;
    /// `task_complete`'s write: the guarded transition of `req.transition` (its `from`,
    /// `owner`, plan, lease and message fields; its `to` is replaced by the target) and, in
    /// the same transaction: links `req.link` (`complete_links`) when the project has enabled
    /// stages, the task has no PR and the PR is not taken (skipped silently otherwise; a
    /// project without stages completes exactly as before delivery), then decides with
    /// `completion_target` from the project's stages, the PR, the task's stage and its
    /// children. `done` sets `done_at`; `delivering` leaves it null and sets `delivery_stage`
    /// to the target stage. The `done` event is appended either way; for `delivering` its
    /// payload gains `"delivering": "<stage>"`. `None` (nothing written, the link included)
    /// when the guard did not match.
    async fn complete_task(&self, req: &CompleteRequest) -> StoreResult<Option<Completed>>;
    /// Live tasks (`open`, `claimed`, `blocked`, `review`) whose delivery looks finished: in
    /// a project with enabled stages, with a `task_stages` row (any stage: In PR may be the
    /// last; or no PR and at least one child), no open PR and no child that is not `done` /
    /// `cancelled`.
    /// Oldest first, each with whether it has a PR of its own. Candidates only:
    /// `complete_task` with `released_only` decides.
    async fn released_stranded(&self) -> StoreResult<Vec<(Task, bool)>>;

    // ---- delivery: stage moves and signals ----

    /// Moves `m.task` forward to `m.to`, in one transaction that locks the task row first. The
    /// guard: the task is not `cancelled`, not `done` unless it has a late link (`late_link`;
    /// it stays `done`), and its own stage (its `task_stages`, see
    /// `ParentState`) is before `m.to`, so two moves racing for one task have one winner. On
    /// match: a task without children gets `delivery_stage = m.to` (the guarded
    /// `UPDATE … WHERE <STAGE_RANK_SQL> < :rank`); a `delivering` task with children keeps
    /// its derived minimum and is recomputed by the parent rule (forward only). Either bumps
    /// `version` / `updated_at = m.now`, records `task_stages` rows for `m.to` (with
    /// `signal_id` / `detail`) and for each of `m.implied` (`implied = true`), `ON CONFLICT DO
    /// NOTHING`, and appends `stage_reached` (payload `stage`, `implied`). A `delivering` task
    /// without children whose `m.to` reaches the project's last enabled stage becomes `done`
    /// (`done_at = m.now`) with a `delivered` event (payload `stage`); a task in any other
    /// status only records the stage (stages reached before completion). The parent rule
    /// then runs up the tree. With `m.unblock`, every task the move made `done` (the task, a
    /// parent the rule closed) unblocks its waiting tasks. `None` when the guard did not match
    /// (or no such task).
    async fn advance_stage(&self, m: &StageMove) -> StoreResult<Option<StageMoved>>;
    /// The human's **Mark done**: guarded `delivering → done` (`done_at = updated_at = now`,
    /// `version` bumped), a `delivered` event with note `marked done by the human`, then the
    /// parent rule; with `unblock`, the task and any parent it closed unblock their waiting
    /// tasks. `None` when the task is not `delivering`.
    async fn mark_delivered(
        &self,
        task: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<Transitioned>>;
    /// Appends `s` to the delivery log. `Duplicate` (nothing written) when the project already
    /// logged a signal with the same `delivery_id`, or a signal with the same `id` exists (so
    /// a retry that writes the same signal again is harmless).
    async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert>;

    // ---- delivery: generic signals ----

    /// Records a released version. A new `(project, version)` is inserted (`true`); an
    /// existing one keeps its row and gains the task ids of `v` it lacks (`false`). A project
    /// folded by a merge records on the project it moved into.
    async fn record_version(&self, v: &DeliveryVersion) -> StoreResult<bool>;
    /// The project's recorded `version`.
    async fn get_version(
        &self,
        project: ProjectId,
        version: &str,
    ) -> StoreResult<Option<DeliveryVersion>>;
    /// The project's `limit` newest versions, newest `released_at` first.
    async fn latest_versions(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliveryVersion>>;
    /// The project's tasks that are not `done` / `cancelled` whose PR's `merge_commit_sha`
    /// starts with `sha_prefix` (lowercase hex, 7 to 40), by task id; also a `done` task
    /// whose matching PR is a late link (`late_link`).
    async fn tasks_by_merge_sha(
        &self,
        project: ProjectId,
        sha_prefix: &str,
    ) -> StoreResult<Vec<TaskId>>;
    /// The project's task whose id ends in the 8 hex digits of `short` (`axl-xxxxxxxx`,
    /// lowercase); `None` when none or several do.
    async fn task_by_short_id(
        &self,
        project: ProjectId,
        short: &str,
    ) -> StoreResult<Option<TaskId>>;
    /// The project's `limit` newest delivery signals, newest `received_at` first.
    async fn recent_signals(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliverySignal>>;
    /// Claims `s.delivery_id` (which must be set) for the report logging `s`, under
    /// `token`, in one write: inserts `s` with `claim_expires_at = lease_until` and
    /// `claim_token = token` unless the project already logged that id (`Claimed(s.id)`). An
    /// existing row is `Settled` when its claim is cleared, taken over (`Claimed(its id)`,
    /// with this lease and token) when its claim expired at or before `now`, else `Busy`. Of
    /// two concurrent claims exactly one wins.
    async fn claim_signal(
        &self,
        s: &DeliverySignal,
        token: uuid::Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<SignalClaim>;
    /// The tasks with a stage row recorded by signal `signal`, by task id (what a signal
    /// that is applied again already moved).
    async fn tasks_moved_by(&self, signal: uuid::Uuid) -> StoreResult<Vec<TaskId>>;
    /// Appends `event` (an `environment_deployed` note of signal `signal`) in one write that
    /// first checks the report still holds the claim (`claim_token = token`, not settled)
    /// and that the task has no note of that signal yet (payload `signal`). `false` (nothing
    /// written) when the claim was taken over or settled; `true` otherwise, also when the
    /// note was already there.
    async fn append_signal_note(
        &self,
        event: &TaskEvent,
        signal: uuid::Uuid,
        token: uuid::Uuid,
    ) -> StoreResult<bool>;
    /// Gives back the claim `token` holds on logged signal `id` (its report failed): the
    /// claim expires at `now`, so the next report with that id takes it over. Nothing when
    /// the claim is no longer `token`'s.
    async fn abandon_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// Settles logged signal `id` if `token` still holds its claim: sets its outcome and
    /// matched count and clears the claim. `false` (nothing written) when it was taken over
    /// or already settled.
    async fn settle_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        outcome: crate::domain::SignalOutcome,
        matched: u32,
    ) -> StoreResult<bool>;
    /// Whether the project logged and settled a signal with `delivery_id` (a claim still
    /// being applied does not count).
    async fn signal_seen(&self, project: ProjectId, delivery_id: &str) -> StoreResult<bool>;
    /// Inserts the project's webhook, or replaces its id, sealed secret, fingerprint and
    /// `rotated_at`, keeping `created_at`. A project folded by a merge stores on the project
    /// it moved into.
    async fn put_hook(&self, h: &DeliveryHook) -> StoreResult<()>;
    /// Removes the project's webhook; whether there was one.
    async fn delete_hook(&self, project: ProjectId) -> StoreResult<bool>;
    /// The webhook with id `hook_id`.
    async fn hook_by_id(&self, hook_id: &str) -> StoreResult<Option<DeliveryHook>>;
    /// The project's webhook.
    async fn hook_for_project(&self, project: ProjectId) -> StoreResult<Option<DeliveryHook>>;
    /// The local project of `folder` (a bridge folder hash) on `host`, creating it on first
    /// contact as `key`, or as `<key>-<first 6 of folder>` when another project already has
    /// `key`. A folder whose local project was adopted resolves to the adopted project.
    async fn local_project(
        &self,
        host: &str,
        folder: &str,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project>;
    /// The un-adopted local project of `folder` on `host`, if there is one.
    async fn find_local_project(&self, host: &str, folder: &str) -> StoreResult<Option<Project>>;
    /// Whether `folder` on `host` leads to a project of machine `token`: the project
    /// `local_project` would find there (the live local project, else the newest folder alias,
    /// a rename's or an adoption's) has an agent with a session of `token`'s machine (any
    /// token of its family: a re-login's older tokens count). Another machine's
    /// project at the same path is not this machine's route.
    async fn local_route_is_mine(
        &self,
        host: &str,
        folder: &str,
        token: TokenId,
    ) -> StoreResult<bool>;
    /// Records that local project `id`'s folder now has git key `key`. No-op otherwise.
    async fn note_adoption(&self, id: ProjectId, key: &str) -> StoreResult<()>;
    /// Moves local project `id` to its recorded `adopt_key`: renames it in place when no
    /// project has that key, else merges its tasks, messages and agents into that project
    /// and leaves `id` as a redirect. The old key keeps resolving. `NotFound` if `id` is not
    /// a local project with a recorded git key.
    async fn adopt_project(
        &self,
        id: ProjectId,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Adoption>;
    /// The owner's manual move: merges local project `id` into the existing project
    /// `target` exactly as `adopt_project` merges into an existing project (tasks,
    /// messages, agents and their sessions, history, settings and delivery move; `id` is
    /// left as a redirect and its key and folder resolve to `target`). `target` keeps its key
    /// and display name. Returns `target`. `NotFound("project")` unless `id` is a live local
    /// project of this scope; `NotFound("target project")` unless `target` is another live,
    /// non-local project of this scope.
    async fn move_project(
        &self,
        id: ProjectId,
        target: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Project>;

    // ---- delivery: the GitHub source ----

    /// The stored ETag of a GitHub request (`key` is the method, path and query).
    async fn get_etag(&self, key: &str) -> StoreResult<Option<String>>;
    /// Upserts the ETag of a GitHub request whose result has been applied.
    async fn put_etag(&self, key: &str, etag: &str, now: OffsetDateTime) -> StoreResult<()>;
    /// The task's pending GitHub merge, if any, linked to the PR that was submitted.
    async fn pending_pr_merge(&self, task: TaskId) -> StoreResult<Option<PendingPrMerge>>;
    /// Every task with a pending GitHub merge, for the background check that resolves them.
    async fn pending_pr_merge_tasks(&self) -> StoreResult<Vec<TaskId>>;
    /// Records an accepted GitHub request if the task has no pending request already.
    async fn start_pr_merge(&self, task: TaskId, pending: &PendingPrMerge) -> StoreResult<bool>;
    /// Records a terminal GitHub merge outcome. For an async request, removes the matching
    /// pending row in the same transaction and does nothing when that row is already gone.
    async fn finish_pr_merge(
        &self,
        event: &TaskEvent,
        note: Option<&Message>,
        pending_uuid: Option<&str>,
    ) -> StoreResult<bool>;
    /// What the delivery engine follows: tasks that are not `done` / `cancelled` with a linked GitHub
    /// PR (a number), in projects with enabled stages, `github_enabled` and a repo, whose
    /// furthest stage is before the project's last enabled stage; also each late link
    /// (`late_link`: linked after the task was done, not closed unmerged) of a `done` task in
    /// such a project whose stage is before the last enabled stage. Oldest waiting first:
    /// `waiting_since` is the task's newest `task_stages.reached_at` (its `updated_at`
    /// without one).
    async fn delivery_in_flight(&self) -> StoreResult<Vec<InFlight>>;
    /// Moves each `done` task with an open late link (a numbered PR linked after `done_at`,
    /// state `open`), in a project with delivery stages and whose own stage has not reached
    /// Merged, into `delivering`, as `link_pr` now does on such a link: for links made
    /// before it did. Also moves a `done` task with an open PR linked at or before
    /// `done_at` when its newest `done` / `delivered` event is a plain `done` (no
    /// `delivering` payload): it was completed while the project had no stages, so turning
    /// stages on picks it up. A task the human marked done (`delivered`) or that delivery
    /// finished stays done. The PR's GitHub snapshot on `host` must show it open and be taken at
    /// or after `since` (the engine passes its tick's start: an observation this tick made),
    /// so a PR that merged or closed unseen is not resumed. Writes what that
    /// link writes (stage In PR, a `pr_linked` event with `resumed`, the parent rule).
    /// Guarded on `status = 'done'`, so a task moves once; returns the tasks it moved.
    async fn resume_late_links(
        &self,
        host: &str,
        now: OffsetDateTime,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<Task>>;
    /// The rows `delivery_in_flight` would list for tasks that just left it: `done`, or at
    /// their project's last stage (never `cancelled`), with `updated_at` at or after `since`.
    /// The delivery engine decides on them a while longer.
    async fn delivery_settled(&self, since: OffsetDateTime) -> StoreResult<Vec<InFlight>>;
    /// The `(project, repo)` of every linked PR `delivery_in_flight` or
    /// `delivery_settled(since)` would list (the project the PR row names), deduped, in one
    /// read: what the engine's reconcile reads besides the projects' own repositories.
    async fn followed_pr_repos(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(crate::domain::ProjectId, String)>>;
    /// Fallback-match candidates in `repo` (`owner/name`): tasks that are not `done` /
    /// `cancelled`, with or without PRs (a branch match adds to a task's stack), in projects
    /// mapped to `repo` with enabled stages and `github_enabled`. Oldest first.
    async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>>;
    /// Which of `numbers` are linked to some task in `repo` (`owner/name`), in any state:
    /// the PRs the unlinked-PR triage leaves alone. Unordered, each number once.
    async fn linked_pr_numbers(&self, repo: &str, numbers: &[i64]) -> StoreResult<Vec<i64>>;
    /// Writes what GitHub says of a PR onto the row linking it (`(repo, number)`): head and
    /// base, title (capped at 200 characters), state, merge time and commit, `mergeable`
    /// (kept when `s.mergeable` is `None`) and `checked_at = now`. A new head SHA starts with
    /// no CI word (`none`, no failing names; no event): CI belongs to one head. Returns the row as it was
    /// before; `None` (nothing written) when no task holds that PR.
    async fn update_pr_snapshot(
        &self,
        s: &PrSnapshot,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>>;
    /// Records the CI state of `w.task`'s PR at `w.head_sha`, in one transaction that locks
    /// the task. Nothing is written (`None`) when the task has no PR or its stored head SHA
    /// is another one (a stale read). The row changes only when the state word or the failing
    /// list does; a change of the word appends `ci_changed` (payload `state`, `head_sha`,
    /// `failing`). A change to `failing` also posts `w.note`, once per head SHA: not when a
    /// `ci_changed` to `failing` at the same SHA is already in the history.
    async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>>;
    /// Records `w.task`'s PR reviews, in one transaction that locks the task: applies only
    /// while the linked PR is number `w.number` and something moves (the review state
    /// changes, a cursor or the round count grows, a new finding is recorded or an open one
    /// settles; cursors and the count never move back, a recorded finding is never
    /// rewritten), then posts `w.note`. `false` (nothing written) otherwise, so the same
    /// reviews are never posted twice.
    async fn record_review(&self, w: &ReviewWrite) -> StoreResult<bool>;
    /// Writes one review-round mark (`w.mark`, see `ReviewMark`) on `w.task`'s linked PR
    /// `w.number`, as a single guarded statement whose `WHERE` is the rule, then posts
    /// `w.note` in the same transaction. `false` (nothing written, no note) when the guard
    /// does not hold, so of two racing writers exactly one wins.
    async fn mark_review(&self, w: &ReviewMarkWrite) -> StoreResult<bool>;
    /// The review findings of `task`'s linked PR (those left on another PR it was linked to
    /// before are not), oldest first.
    async fn review_findings(&self, task: TaskId)
    -> StoreResult<Vec<crate::domain::ReviewFinding>>;
    /// The open GitHub PRs with at least one review round whose task is not `done` /
    /// `cancelled`, by task id (for the review cap in Needs you).
    async fn reviewed_open_prs(&self) -> StoreResult<Vec<TaskPr>>;
    /// Records that the PR `url` (held by `task` as PR `number`) is this PR's stack parent:
    /// its base is another task's PR head. Whether the row changed; `false` when no task
    /// holds `url`.
    async fn set_pr_stack_parent(&self, url: &str, task: TaskId, number: i64) -> StoreResult<bool>;
    /// Records `w.queue` as the merge-queue entry of `w.task`'s PR `w.repo`#`w.number`, in
    /// one transaction: only while the row is at `w.head_sha` and no newer reading is stored
    /// (`w.observed_at` not before the stored one). `None`: nothing written (no such row, its
    /// head moved, or a newer reading); `Some(changed)`: written, and whether the entry
    /// (state or position) differs from what the row showed.
    async fn set_pr_queue(&self, w: &PrQueueWrite) -> StoreResult<Option<bool>>;

    // ---------------------------------------------------------------- review jobs

    /// Queues a local review of `j.repo` PR `j.number` at `j.head_sha`, idempotent per head:
    /// when the head already has a queued or leased job, returns that one unchanged.
    /// `j.exclude_agent` `None` takes the task's claimer. `NotFound("task")` for an unknown
    /// task.
    async fn enqueue_review_job(&self, j: &NewReviewJob<'_>) -> StoreResult<ReviewJob>;
    /// One review job, in any state.
    async fn review_job(&self, id: uuid::Uuid) -> StoreResult<Option<ReviewJob>>;
    /// Leases the oldest job that is queued, or leased with `lease_until < now`, and that
    /// `claimer` may review: not when its agent is the job's `exclude_agent` (or the agent
    /// that one was merged into), nor when its token is used by a session of either; only
    /// one asking for `claimer.reviewer` when set, and none in `claimer.skip`. One
    /// guarded statement: of two racing claimers, one gets each job. Sets a new lease token,
    /// `lease_holder` = the claimer's token, `lease_until` = `now + lease_for`, and counts
    /// the attempt. `None` when nothing is claimable.
    async fn claim_review_job(
        &self,
        claimer: ReviewClaimer<'_>,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<ReviewJob>>;
    /// Extends the lease to `now + lease_for` while the job is leased under `lease_token`.
    /// `false` when it is not (finished, cancelled, or taken over).
    async fn renew_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<bool>;
    /// Returns a live lease to the queue without consuming an attempt. `false` when the
    /// job is no longer leased under `lease_token`.
    async fn release_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Ends a job leased under `lease_token` as done or failed. `false` when it is not
    /// leased under that token.
    async fn finish_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: ReviewJobEnd,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Cancels the queued and leased jobs of `repo` PR `number` whose head is not
    /// `current_head` (a push replaced them). How many it cancelled.
    async fn cancel_review_jobs_for_older_heads(
        &self,
        repo: &str,
        number: i64,
        current_head: &str,
        now: OffsetDateTime,
    ) -> StoreResult<u64>;
    /// Appends a receipt for job `r.job_id`, only while it is leased under `r.lease_token`;
    /// head, base, task, reviewer and token are the job's. `None` (nothing written) when the
    /// guard does not hold.
    async fn insert_review_receipt(
        &self,
        r: &NewReviewReceipt<'_>,
    ) -> StoreResult<Option<ReviewReceipt>>;
    /// The receipts of `repo` PR `number`, of `head_sha` only when given, oldest first.
    async fn list_review_receipts(
        &self,
        repo: &str,
        number: i64,
        head_sha: Option<&str>,
    ) -> StoreResult<Vec<ReviewReceipt>>;

    /// The PRs of `repo` (`owner/name`), of any task and state, whose head (`side` Head: a
    /// stacked PR's parents) or base (`side` Base: its children) branch is `branch`. Each
    /// row's `position` / `of` is 1 of 1.
    async fn prs_by_branch(
        &self,
        repo: &str,
        branch: &str,
        side: BranchSide,
    ) -> StoreResult<Vec<TaskPr>>;
    /// `prs_by_branch(repo, branch, Head)` for every `(repo, branch)` of `heads`, in one
    /// read (each row once).
    async fn prs_by_heads(&self, heads: &[(String, String)]) -> StoreResult<Vec<TaskPr>>;
    /// Clears the PR `url`'s cross-task stack parent. Whether the row changed.
    async fn clear_pr_stack_parent(&self, url: &str) -> StoreResult<bool>;
    /// The one-wake rule for a parent force-push: a guarded write of `restack_sha =
    /// parent_sha` on the PR `url`, applied only if it holds another value. `true` for the
    /// single winner, which sends the restack wake.
    async fn claim_restack(&self, url: &str, parent_sha: &str) -> StoreResult<bool>;
    /// Records a sighting of an open PR no task holds: inserts it, or updates its text,
    /// refs, trouble and `last_seen_at`; a new head SHA clears `dismissed_at`. `None` (nothing
    /// written) when a task holds the PR's URL or `(repo, number)`.
    async fn upsert_untracked_pr(&self, seen: &UntrackedSeen) -> StoreResult<Option<UntrackedPr>>;
    /// The project's untracked PRs that are neither dismissed nor adopted, by repo and
    /// number.
    async fn untracked_prs(&self, project: ProjectId) -> StoreResult<Vec<UntrackedPr>>;
    /// **Dismiss**: hides the untracked PR until its head moves. Whether it applied (the PR
    /// is listed, not dismissed and not adopted).
    async fn dismiss_untracked_pr(
        &self,
        repo: &str,
        number: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// **Create task**, in one transaction: inserts `req.task` (with `delivery_stage =
    /// in_pr`), its first event and message, links the PR (`linked_by = 'adopted'`,
    /// `task_stages(in_pr)`, `pr_linked`), and sets `adopted_task`. `None` (nothing written)
    /// when the PR is not listed, already adopted, held by a task, or in another project
    /// than `req.task`.
    async fn adopt_untracked_pr(&self, req: &AdoptRequest) -> StoreResult<Option<Task>>;
    /// Sets a scope's health. An unchanged state keeps `since` and only updates `until`;
    /// `ok` stamps `last_ok_at = now`. Returns whether the state changed (a new scope counts
    /// as changed unless it starts `ok`).
    async fn set_github_health(
        &self,
        scope: &str,
        state: HealthState,
        until: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Every health row, by scope.
    async fn github_health(&self) -> StoreResult<Vec<GithubHealth>>;
    /// Records the read token's expiry and the credential it belongs to (its label) on the
    /// `token` health row (`None`: it does not expire). Returns whether that row exists
    /// (with none, nothing is written).
    async fn set_github_token_expiry(
        &self,
        expiry: Option<(OffsetDateTime, &str)>,
    ) -> StoreResult<bool>;

    // ---- agents ----

    /// Returns the agent for `(project, host, harness)`, creating it if needed. A `None`
    /// project is a real identity component (agents with no home project dedupe too).
    /// Creating an agent with a home project also starts its project-message cursor at the
    /// newest message, in the same transaction.
    async fn upsert_agent(
        &self,
        project: Option<ProjectId>,
        host: &str,
        harness: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Agent>;
    async fn get_agent(&self, id: AgentId) -> StoreResult<Option<Agent>>;
    /// Agent `id`'s declared capability profile (exactly that agent, merges are not
    /// followed); `None` when there is no such agent. A malformed stored profile reads as
    /// empty (`CapabilityProfile::from_stored`).
    async fn agent_capabilities(&self, id: AgentId) -> StoreResult<Option<CapabilityProfile>>;
    /// Replaces agent `id`'s declared capability profile. `false` when there is no such agent.
    /// Callers validate and authorize (`service::sizing`).
    async fn set_agent_capabilities(
        &self,
        id: AgentId,
        profile: &CapabilityProfile,
    ) -> StoreResult<bool>;
    /// Up to `limit` agents, newest first (one row per agent, however many sessions).
    async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>>;
    /// Records the models `agent`'s harness reports it can run, replacing its last report.
    async fn put_agent_models(
        &self,
        agent: AgentId,
        models: &[ReportedModel],
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// The newest reported models of each host and harness, by host then harness.
    async fn reported_models(&self) -> StoreResult<Vec<HarnessModels>>;
    /// A picker's agents (`OptionSearch`): unmerged agents whose `harness@host`, or whose
    /// home project's name or key, contains the text; home project `project` when set.
    /// Those whose `harness@host` or host starts with the text come first, then the most
    /// recently active (latest session tool call; never active last), then the newest; at
    /// most `capped()`.
    async fn agent_options(&self, search: &OptionSearch) -> StoreResult<Vec<AgentMatch>>;

    // ---- sessions ----

    /// Inserts the session with all timestamps set to `now`. If a session with this id
    /// already exists it is returned unchanged (idempotent; callers check `agent_id`).
    async fn create_session(
        &self,
        id: SessionId,
        agent: AgentId,
        token: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<Session>;
    /// Sets `last_heartbeat_at`; `NotFound` for an unknown session.
    async fn touch_heartbeat(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()>;
    /// Sets `last_tool_call_at` and `last_heartbeat_at` (a tool call is also proof of
    /// life, which matters for clients without a heartbeating bridge).
    async fn touch_tool_call(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()>;
    async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>>;
    /// Records the agent instructions' digest the session received (`service::context`);
    /// `NotFound` for an unknown session.
    async fn set_session_bundle_rev(&self, id: SessionId, rev: &str) -> StoreResult<()>;
    /// Records that a session was served a skill at a commit; a repeat keeps the first row.
    async fn record_session_skill(&self, skill: &SessionSkill) -> StoreResult<()>;
    /// The skills each listed session was served, oldest first.
    async fn session_skills(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionSkill>>;
    /// `get_session` of every listed id, in one read: the sessions that exist, in no order.
    async fn get_sessions(&self, ids: &[SessionId]) -> StoreResult<Vec<Session>>;
    /// Sessions with their agents, oldest first. `Some(p)`: only agents whose home project
    /// is `p`; `None`: every session. Sessions the prune hid (`prune_idle_sessions`) are left
    /// out.
    async fn list_sessions(&self, project: Option<ProjectId>)
    -> StoreResult<Vec<(Agent, Session)>>;
    /// `list_sessions(None)` narrowed to the sessions with `last_heartbeat_at >= since` (the
    /// live ones, for `since = now - presence_stale`), read through the sessions'
    /// `(scope_id, last_heartbeat_at)` index instead of every session ever kept.
    async fn list_live_sessions(&self, since: OffsetDateTime)
    -> StoreResult<Vec<(Agent, Session)>>;
    /// The session prune (`sessions::SessionPrune`): hides every session that is empty
    /// (`sessions` module docs) and has not been heard from since `hide_before` (stamping
    /// `hidden_at = now`), then purges the hidden ones not heard from since `purge_before`
    /// that still are empty and have no usage records. Each step is one guarded statement
    /// or transaction, so a session that heartbeats meanwhile is neither hidden nor purged.
    async fn prune_idle_sessions(
        &self,
        hide_before: OffsetDateTime,
        purge_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<SessionPrune>;

    // ---- hosts ----

    /// Which live token reports which host name: per `(host, token)`, the newest heartbeat
    /// of that token's sessions on live agents with that host, for sessions heard from since
    /// `since`; plus every name a token's agents were renamed away from (`renamed_from`,
    /// whenever), since the old label still resolves to them. Revoked tokens are left out.
    async fn host_uses(&self, since: OffsetDateTime) -> StoreResult<Vec<HostUse>>;
    /// Renames the machine `token` to host `to`: every live agent with a session of `token`
    /// and another host is folded into the agent `(project, to, harness)` (created, or
    /// revived when renaming back), with `merged_into`, so history is kept and the old label
    /// resolves. An agent another live token also uses (overlapping sessions) is not
    /// folded; only `token`'s sessions and the claims they hold move. A local project of
    /// the old host follows its agents to `to`. One transaction; the caller checks that no
    /// other machine uses `to`.
    async fn rename_host(
        &self,
        token: TokenId,
        to: &str,
        now: OffsetDateTime,
    ) -> StoreResult<HostRename>;
    /// Releases the reservation a rename left on `host` for machine `token` (`axl host
    /// rename <host> --reclaim`): every agent named `host` that is folded into an agent with
    /// another host, where that agent has a session of a token outside `token`'s machine
    /// (its token family; the agent may have this machine's sessions too), moves to a retired
    /// name (`<host>~retired-<its id>`; id, fold and history unchanged), so `host` no longer
    /// resolves to it. This is exactly the reservation `host_uses` reports for those other
    /// tokens; one only this machine's sessions hold is its own and stays. Local-project routing under `host` that no session of `token`'s machine
    /// uses retires the same way: folder aliases under `host` (each first copied under the names
    /// it led to, so an adopted project stays reachable), and live local projects of
    /// `host` (each first gets a folder alias under the names it led to, so the renamed
    /// machine still finds it). A `host_releases` row records it (only when something was
    /// released). The renamed machine's own alias of `host` (`host_alias`, per machine) stays:
    /// it only routes that machine's still-running bridges to its renamed agents. One
    /// transaction; the caller checks that no other machine actively uses `host`.
    async fn release_host(
        &self,
        token: TokenId,
        host: &str,
        now: OffsetDateTime,
    ) -> StoreResult<HostRelease>;
    /// The host a rename moved machine `token`'s `host` to, if any: a bridge started before
    /// the rename still sends the old name. The machine is `token`'s family (every token a
    /// re-login chain links to it), so a token minted after the rename finds the alias too:
    /// `token`'s own row first, else the family's newest token's, else its newest row.
    async fn host_alias(&self, token: TokenId, host: &str) -> StoreResult<Option<String>>;
    /// Records that the token with hash `new_hash` replaced `old` on the same machine (a
    /// re-login that presented `old`). Only the first replacement is kept.
    async fn replace_token(&self, old: TokenId, new_hash: &str) -> StoreResult<()>;

    // ---- tasks ----

    /// Inserts an operator dispatch idempotency record once. `false` means the scoped
    /// `(token, request_id)` already exists; callers compare its stored task and payload.
    async fn insert_operator_task_dispatch(
        &self,
        request: &OperatorTaskDispatch,
    ) -> StoreResult<bool>;
    /// Reads an operator dispatch idempotency record by the authenticating token and request.
    async fn operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Option<OperatorTaskDispatch>>;
    /// Marks a dispatch request complete. Duplicate completion is harmless.
    async fn complete_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<()>;
    /// Settles a pending (not completed) request: `Some(payload)` completes it with that
    /// payload (what a retry answers), `None` deletes it so its id can be used again. A
    /// completed row is left as it is.
    async fn settle_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        payload: Option<&str>,
    ) -> StoreResult<()>;
    /// Takes over a pending request whose holder gave it up: re-stamps its `created_at` to
    /// `now`, only while it is still pending and still the reservation read (`seen_at`).
    /// `false`: another request took it over (or settled it) first.
    async fn take_over_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        seen_at: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool>;

    /// Inserts a new task, its extra participating projects, its `created` event and the first
    /// message of its thread in one transaction. `token` is the writer's token. A child task is
    /// refused (nothing written, `false`) while its parent is `planning`: the parent's status
    /// is read under the write lock, so the check and the insert are atomic.
    ///
    /// `cover` is the covering rule a child is written under: when `Some`, the child keeps
    /// `task.sanctioned` and `task.requires_plan` only if, under the same lock, its parent is
    /// still sanctioned, past its plan gate and held by `cover.session` (`planning`,
    /// `claimed`, `blocked` or `review`); otherwise it is written pull-only
    /// (`sanctioned = false`) with `requires_plan = cover.uncovered_requires_plan`. The
    /// outcome says which was written.
    ///
    /// A child is also refused (`ParentRunning`, nothing written) when, under the same lock,
    /// its parent is `claimed` or `blocked` and either already had a new parent put above it
    /// or takes one now (the rule in `insert_parent_above`): the caller places it again. And
    /// it is refused (`ProjectMismatch`, nothing written) when, under the same lock, its
    /// project is neither the parent's nor one of the parent's participating projects. On
    /// Postgres a child insert takes `MERGE_LOCK` shared, `TASK_LOCK`, then the parent's row.
    ///
    /// `blocked_by` (validated by the caller: distinct, existing tasks) is written in the same
    /// transaction as `blocked-by` links from the task, so it is never claimable without them
    /// (on Postgres under `TASK_LOCK`). A blocker left with more than `MAX_LINKS` links fails
    /// the insert with `StoreError::TooManyLinks` (nothing written); so does
    /// `insert_parent_above` for its subtask's blockers.
    #[allow(clippy::too_many_arguments)]
    async fn insert_task(
        &self,
        task: &Task,
        extra_projects: &[ProjectId],
        cover: Option<Cover>,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        blocked_by: &[(TaskId, DependUntil)],
    ) -> StoreResult<TaskInsert>;
    #[allow(clippy::too_many_arguments)]
    async fn insert_task_with_source(
        &self,
        task: &Task,
        extra_projects: &[ProjectId],
        cover: Option<Cover>,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        blocked_by: &[(TaskId, DependUntil)],
        source_ref: &ExternalRefDraft,
    ) -> StoreResult<TaskInsert>;
    /// Puts a new parent above a running task and adds a subtask beside it, in one transaction
    /// (on Postgres: `MERGE_LOCK` shared, `TASK_LOCK`, then the task's row). Applies only if,
    /// under that lock, `req.task`'s parent is still `req.previous_parent` and the task still
    /// takes a new parent. That rule: the task is `claimed` or `blocked`, held by a session,
    /// has no subtasks, never had a parent put above it, and has work of its own: a thread
    /// post (kind `message`) by its owning agent after that agent first claimed it, or a pull
    /// request linked to it (a `task_prs` row), or a workspace set with `task_update` while
    /// its current owner session held it (an explicit `task_workspaces` row pinned to that
    /// session; automatic capture does not count, as every claim records one). A task whose
    /// own plan was approved (`requires_plan` and `plan_state = 'approved'`) takes its step
    /// subtasks directly unless a pull request is linked to it: its post and workspace are
    /// not work of its own. A task just claimed, with no own work yet, takes a normal subtask.
    ///
    /// Then it inserts `req.parent` under `req.previous_parent`, claimed by the task's owner
    /// and session with a lease until `req.parent_lease_until` and with the task's
    /// `sanctioned` and request chain, marked `auto_parent` (the parent rule finishes it on
    /// its own when its last child closes, see `parent_step`); moves the task's extra participating projects to the
    /// new parent; sets the task's `parent_id` to the new parent (bumping `version` /
    /// `updated_at`, nothing else); inserts `req.child` under the new parent (sanctioned as
    /// `insert_task` would, for `req.cover`); and appends the four events and three messages.
    /// Project and agent ids resolve through merges inside the transaction. `None` when the
    /// guard did not match (nothing written).
    async fn insert_parent_above(
        &self,
        req: &InsertParentRequest<'_>,
    ) -> StoreResult<Option<ParentInserted>>;
    /// Appends participating projects to a top-level task, in one transaction: locks the task,
    /// applies only if it has no parent, is not `done` / `cancelled` and `req.editor` is `None`
    /// (the human), its creator or the session holding it. Projects already listed are skipped;
    /// when any is new it bumps `version` / `updated_at` and appends `req.event` (payload: the
    /// added project ids) and `req.note` (body: `projects_added_note` of their display names).
    /// `None` when the guard did not match.
    async fn add_task_projects(
        &self,
        req: &AddProjectsRequest<'_>,
    ) -> StoreResult<Option<ProjectsAdded>>;
    /// Adds and removes links between `req.task` and other tasks, in one transaction (on
    /// Postgres under `TASK_LOCK`, so link counts are exact): locks the task and applies only
    /// if `req.editor` is `None` (the human), its creator or the
    /// session holding it (`planning`, `claimed`, `blocked` or `review`). Removals run first and
    /// drop the pair's link whichever way it points; an addition replaces the pair's link
    /// unless it is the same one. Afterwards no task touched may have more than
    /// `req.max_links` links, or nothing is written. When anything changed it bumps `version` /
    /// `updated_at` and appends `req.event` (payload from `related_payload`). A `Blocks`
    /// addition is written as the target's `blocked-by` link (on Postgres locking the target's
    /// row, so a claim of it in flight is serialised with the link), and a `blocked-by` link
    /// whose blocker is already blocked by the task (through at most `BLOCKER_DEPTH` links) is
    /// `Related::Cycle`, with nothing written.
    async fn relate_tasks(&self, req: &RelateRequest<'_>) -> StoreResult<Related>;
    /// Moves the top-level task `req.task` under `req.parent`, in one transaction that locks
    /// both: applies only if the task still has no parent and no extra participating projects,
    /// `req.editor` is `None` (the human), its creator or the session holding it (`planning`,
    /// `claimed`, `blocked` or `review`), the parent is not `planning`, `done` or `cancelled`,
    /// the task's project is the parent's or one the parent spans, and the task is not the
    /// parent or one of its ancestors. It is also refused (`Moved::WaitOnAncestor`) when the
    /// task or one of its subtasks is blocked waiting on the new parent or one of the parent's
    /// ancestors, since a task never waits on its own ancestor. Sets `parent_id`, bumps
    /// `version` / `updated_at` and appends `req.event`.
    async fn move_task(&self, req: &MoveRequest) -> StoreResult<Moved>;
    /// In one write transaction: reads the task's priority; equal to `req.priority` is
    /// `Unchanged` (no event, no version bump). Otherwise one guarded `UPDATE` sets it (open
    /// tasks only; an agent editor must be the creator or the holding session, and may neither
    /// write `urgent` nor change an `urgent` task) and appends `req.event` with
    /// `priority_payload` and `priority_note`. A missing task or a guard miss is `Refused`.
    async fn set_task_priority(&self, req: &PriorityRequest) -> StoreResult<PriorityOutcome>;
    /// Sets (or with `None` clears) the owner's manual rank (`Task::rank`) of each task in
    /// `writes`, in one transaction that first locks every task named (id order) and checks
    /// the guard: each `expect` task, and each written one, is `open` or `backlog` (and has `priority`, when
    /// given), and each `expect` task still has exactly that rank. Any miss is `false` with nothing written. The human's ordering preference, not task
    /// state: no event, no version or `updated_at` bump.
    async fn set_task_ranks(
        &self,
        writes: &[RankWrite],
        expect: &[RankWrite],
        priority: Option<crate::domain::Priority>,
    ) -> StoreResult<bool>;
    /// Every link of `task`, whichever way it points, oldest first.
    async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>>;
    /// `get_task` of every id of `ids` that has a task, in one read.
    async fn get_tasks(&self, ids: &[TaskId]) -> StoreResult<Vec<Task>>;
    /// `task_stages` of every task of `ids`, in one read.
    async fn task_stages_of(&self, ids: &[TaskId]) -> StoreResult<Vec<TaskStageRow>>;
    async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>>;
    /// What the duplicate check scores for a new task in `project`: its live tasks (at most
    /// `DUPLICATE_LIVE_PER_STATUS` of each status, newest first) and those done within
    /// `DUPLICATE_DONE_WINDOW` before `now` (at most `DUPLICATE_DONE_CAP`); never cancelled ones.
    async fn duplicate_candidates(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<DuplicateCandidate>>;

    // ---- settings: the owner's defaults and per-project overrides ----

    /// The rows stored in `scope`, by key. A project scope resolves a folded project to its
    /// survivor.
    async fn list_settings(&self, scope: SettingScope) -> StoreResult<Vec<StoredSetting>>;
    /// Every stored row of every scope, by scope then key: what resolves a key for all
    /// projects at once (the Done column and Needs you across projects).
    async fn all_settings(&self) -> StoreResult<Vec<(SettingScope, StoredSetting)>>;
    /// Sets (`Some`) or clears (`None`, back to inheriting) `key` in `scope`, in one
    /// transaction that also appends a `SettingEvent` with the previous value. A project scope
    /// resolves a folded project to its survivor (on Postgres under `MERGE_LOCK` shared).
    /// Returns whether anything changed: writing the stored value again, or clearing a key
    /// the scope does not set, writes nothing. `NotFound` for an unknown project. The value
    /// is stored as given; the registry (`crate::settings`) validates it first.
    async fn put_setting(
        &self,
        scope: SettingScope,
        key: &str,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// `put_setting`, only while the scope's own value of `key` is `expected` (`None`: it
    /// sets none), checked under the same lock as the write: a compare-and-swap. `Ok(None)`
    /// when the value was something else (nothing written).
    async fn put_setting_if(
        &self,
        scope: SettingScope,
        key: &str,
        expected: Option<&serde_json::Value>,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<bool>>;
    /// Write the whole settings pack and its history atomically. A stale project,
    /// override, inherited value or source, or a workspace lock, rejects the bundle.
    async fn apply_settings_pack(
        &self,
        project: ProjectId,
        changes: &[PackSetting<'_>],
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// The newest `limit` changes recorded in `scope`, newest first.
    async fn setting_events(
        &self,
        scope: SettingScope,
        limit: u32,
    ) -> StoreResult<Vec<SettingEvent>>;

    // ---- wake-up: requests, settings and the wake log ----

    /// The project's wake settings; the defaults when it has no row.
    async fn wake_settings(&self, project: ProjectId) -> StoreResult<ProjectWakeSettings>;
    /// Inserts or replaces the project's wake settings row.
    async fn put_wake_settings(
        &self,
        s: &ProjectWakeSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// The server-wide switches; both off when never set.
    async fn server_settings(&self) -> StoreResult<ServerSettings>;
    async fn put_server_settings(&self, s: &ServerSettings, now: OffsetDateTime)
    -> StoreResult<()>;
    /// Appends one row to the wake log.
    async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()>;
    /// Appends every row of `rows` to the wake log in one statement (none for an empty
    /// batch), each as `insert_wake_attempt` would.
    async fn insert_wake_attempts(&self, rows: &[WakeAttempt]) -> StoreResult<()>;
    /// The newest `sent` wake (kind `wake`) to `session`, if any: what a later outcome row
    /// for the same wake (claimed, expired, delivered, failed) takes its trigger from.
    async fn last_wake_sent(&self, session: SessionId) -> StoreResult<Option<WakeAttempt>>;
    /// `last_wake_sent` of every listed session that has one, in one read.
    async fn last_wakes_sent(&self, sessions: &[SessionId]) -> StoreResult<Vec<WakeAttempt>>;
    /// How many wake-log rows match `q`.
    async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32>;
    /// The wake-cap counts of each of `q.sessions` (see [`WakeCapQuery`]) in one read; a
    /// session with none of those rows is left out.
    async fn wake_caps(&self, q: &WakeCapQuery) -> StoreResult<Vec<(SessionId, WakeCaps)>>;
    /// For each of `sessions` with rows `count_wake_attempts(q)` would count (its
    /// `session` set to that session; `q.session` is ignored), the newest row's time: one
    /// read for many sessions.
    async fn last_wake_attempts(
        &self,
        q: &AttemptQuery,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, OffsetDateTime)>>;
    /// Deletes this scope's wake-log rows created before `before`, at most `batch` per
    /// statement (each its own short write), until none is left; returns how many it deleted.
    async fn prune_wake_attempts(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64>;
    /// Claims `c.session`'s receiver lease for `c.receiver` until `c.until`, in one guarded
    /// write: it wins when no lease is stored, the stored one ended at or before `c.now`, the
    /// holder is `c.receiver` (a renewal), or with `c.replace`. Otherwise `Taken` names the
    /// live holder. `NotFound` when the session does not exist.
    async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim>;
    /// Extends `session`'s receiver lease to `until`, only when `receiver` holds it (so a
    /// taken-over watcher's renewal fails). False when it does not, or there is no session.
    async fn renew_receiver(
        &self,
        session: SessionId,
        receiver: &str,
        until: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Clears `session`'s receiver lease, only when `receiver` holds it (so a watcher that
    /// was taken over never clears its successor's claim). A session whose wake channel is
    /// `monitor` falls back to `none` in the same write: nothing receives for it now. False
    /// when `receiver` does not hold the lease, or there is no session.
    async fn release_receiver(&self, session: SessionId, receiver: &str) -> StoreResult<bool>;
    /// `session`'s stored receiver lease, expired or not; `None` when none was ever claimed
    /// or there is no such session.
    async fn receiver_lease(&self, session: SessionId) -> StoreResult<Option<ReceiverLease>>;
    /// Clears every receiver lease that ended at or before `now`, in one write: a watcher
    /// that died without releasing (its terminal killed) speaks for nobody. A `monitor` wake
    /// channel falls back to `none` with it, as on a release, so an expired watcher never
    /// counts as a way to wake its session. The sessions changed, in id order.
    async fn expire_receivers(&self, now: OffsetDateTime) -> StoreResult<Vec<SessionId>>;
    /// The newest task in `project` with this dedupe key that `from` created at or after
    /// `since`, whatever its status.
    async fn find_request(
        &self,
        from: AgentId,
        project: ProjectId,
        dedupe_key: &str,
        since: OffsetDateTime,
    ) -> StoreResult<Option<Task>>;
    /// Tasks with a dedupe key that `from` created at or after `since`.
    async fn count_requests_by(&self, from: AgentId, since: OffsetDateTime) -> StoreResult<u32>;
    /// When the oldest of the tasks `count_requests_by(from, since)` counts was created.
    async fn oldest_request_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>>;
    /// Tasks in `project` still waiting for approval (status `requested`).
    async fn count_pending_requests(&self, project: ProjectId) -> StoreResult<u32>;
    /// Admits a work request in one guarded transaction (SQLite's write lock, Postgres under
    /// `TASK_LOCK`), so concurrent requests see one another: the newest task with `task`'s
    /// dedupe key that its creating agent made in `task.project_id` at or after
    /// `admit.dedupe_since` is returned as it stands; else the creator's requests since
    /// `admit.rate_since` against `admit.per_hour`, then the project's `requested` tasks against
    /// `admit.pending_cap`; else (and only while a parent is not `planning`) the task, its
    /// event and first message are written. `task` must carry a dedupe key and an agent
    /// creator.
    async fn insert_request(
        &self,
        task: &Task,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        admit: &RequestAdmission,
    ) -> StoreResult<RequestInsert>;
    // ---- wake-up: turn state, reservations and the queue ----

    /// Records what `session`'s harness reports: `state` and `channel` are each kept when
    /// `None`, and `turn_state_at` moves to `now` only when the state changes. Reporting
    /// `Busy` clears a reservation that has no task (a wake to read the inbox was delivered).
    /// The result also carries the prior busy start for an accepted Busy → Idle transition;
    /// repeats and stale reports carry none. Reservations for tasks are cleared by the claim.
    /// `NotFound` for an unknown session.
    async fn report_turn(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        now: OffsetDateTime,
    ) -> StoreResult<TurnReportOutcome> {
        self.report_turn_at(session, state, channel, None, now)
            .await
    }
    /// [`Self::report_turn`] for a report the harness made at `reported_at` (its own clock,
    /// so only compared with its other reports). A state reported before the stored report's
    /// time is ignored, guarded in the write, so a heartbeat carrying an old turn file cannot
    /// undo a newer hook report; the channel still applies. A report with no time (an older
    /// client) always applies and leaves the stored time as it is.
    async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<TurnReportOutcome>;
    /// Atomically rechecks a session's claimed tasks for progress and inserts its reminder
    /// message with cooldown and per-turn dedupe. `None` means no candidates remain eligible
    /// or the session is still inside its cooldown.
    async fn insert_autonomy_turn_reminder(
        &self,
        session: SessionId,
        busy_since: OffsetDateTime,
        now: OffsetDateTime,
        cooldown_minutes: u32,
        candidates: &[TaskId],
        message: &Message,
    ) -> StoreResult<Option<Message>>;
    /// Live claims counted by the build cap before excluding an offered task's ancestors.
    /// Autonomy selects by home project. The reservation and its diagnostics count the
    /// session's work across projects.
    async fn build_claims(
        &self,
        sessions: &[SessionId],
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, TaskId)>>;
    /// Reserves the session for one wake with a single guarded write; `false` when the
    /// session is not free (see `Reservation`) or another reserver won the race.
    async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool>;
    /// Reserves a busy session for a steer until `until`. A single guarded write makes
    /// concurrent API replicas agree on the outstanding steer.
    async fn reserve_session_steer(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Clears the outstanding steer after the session's bridge reports its result.
    async fn clear_session_steer(&self, session: SessionId) -> StoreResult<bool>;
    /// Takes the cluster locks `kind` for each of `keys` (in the store's own sorted order,
    /// so two callers never deadlock) and holds them until the guard drops. On Postgres they
    /// are transaction-level advisory locks shared by every replica on the database, taken
    /// on small lock pools of their own (`postgres::locks::pool_size`); on SQLite the guard is
    /// empty (one process; the caller's in-process lock serialises).
    async fn cluster_lock(&self, kind: ClusterLock, keys: &[String]) -> StoreResult<ClusterGuard>;
    /// Clears every reservation pointing at `task` and returns those sessions.
    async fn clear_task_reservations(&self, task: TaskId) -> StoreResult<Vec<SessionId>>;
    /// Clears `session`'s own reservation when it carries no task or carries `task`, with one
    /// guarded write; `false` when the session holds no such reservation.
    async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool>;
    /// Extends `session`'s live reservation (`wake_until > now`, for exactly `task`, `None`
    /// meaning task-less) to `until`, with one guarded write. Never shortens a reservation and
    /// never revives a lapsed one; `false` when the session holds no such live reservation.
    async fn renew_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Clears every reservation with `wake_until <= now` and returns each session with the
    /// task it was reserved for.
    async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>>;
    /// The earliest timer in this scope the wake ticker acts on: a receiver lease end
    /// (`receiver_until` of a session with a receiver), a reservation end (`wake_until`), or
    /// the lease expiry of a sanctioned `claimed`/`planning` task still after `now`. `None`
    /// when there is none. A receiver lease or reservation may be in the past (already due;
    /// `tick` clears it); a task lease that lapsed at or before `now` is left out, because
    /// `tick` already places such a task whenever a session is free.
    async fn wake_due_at(&self, now: OffsetDateTime) -> StoreResult<Option<OffsetDateTime>>;
    /// Whether a wake `tick` at `now` has anything to act on, in one read: a lapsed receiver
    /// lease (what `expire_receivers` clears), a lapsed reservation (`expire_reservations`),
    /// a deferred wake (`pending_wakes`), or a queued task (`list_queued`). `false` means
    /// each of those would find nothing, so the tick may skip them.
    async fn wake_tick_due(&self, now: OffsetDateTime) -> StoreResult<bool>;
    /// Sessions that are live (heartbeat at or after `live_since`), idle since at or before
    /// `idle_before`, wakeable and not reserved at `now`, with their agents: never-woken
    /// first, then least recently woken, then idle the longest. Leases, eligibility and the
    /// requester are the router's to filter.
    async fn wake_candidates(
        &self,
        live_since: OffsetDateTime,
        idle_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>>;
    /// Sanctioned tasks waiting for a session: `open`, or `claimed` / `planning` with a lease
    /// expired at `now`, no unexpired reservation pointing at them and no unsatisfied
    /// `blocked-by` blocker (the claim gate). Highest priority first,
    /// then FIFO by the latest `queued` event (else the lease expiry, else creation), then id.
    async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>>;
    /// Records a wake deferred because its session was busy: inserts the `(session, task)`
    /// row, or replaces its trigger, sender and time. `true` when the row is new.
    async fn defer_wake(&self, w: &PendingWake) -> StoreResult<bool>;
    /// `defer_wake`, except that an existing row whose trigger is in `keep` is left as it is
    /// (guarded in the write, so a concurrent deferral cannot replace it either).
    async fn defer_wake_keeping(
        &self,
        w: &PendingWake,
        keep: &[crate::domain::WakeTrigger],
    ) -> StoreResult<bool>;
    /// Moves an ended session's held tasks to a live session of their agent (see
    /// [`OrphanAdoption`]): the tasks moved, none when the guard fails.
    async fn adopt_orphaned(&self, a: &OrphanAdoption) -> StoreResult<Vec<TaskId>>;
    /// Reports `session` idle at `now` (its turn end was lost), guarded in one statement:
    /// only while it still reads `busy` since at or before `quiet_since` and its last tool
    /// call is at or before `quiet_since`; or while it reads `busy` since at or before
    /// `own_quiet_since`, its own-turn report time (never set by an older client) is at or
    /// before `own_quiet_since` and no foreground subagent (an `active` delegation with no
    /// output path) is running. Its report time becomes `now`, so an older repeat of the busy
    /// report is refused. `false` when the guard fails.
    async fn release_stuck_turn(
        &self,
        session: SessionId,
        quiet_since: OffsetDateTime,
        own_quiet_since: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// `defer_wake` for every row of `rows` (distinct `(session, task)` keys), in one
    /// transaction: whether each row is new, in order.
    async fn defer_wakes(&self, rows: &[PendingWake]) -> StoreResult<Vec<bool>>;
    /// Deferred wakes of `session` (every session's with `None`), oldest first, then by task.
    async fn pending_wakes(&self, session: Option<SessionId>) -> StoreResult<Vec<PendingWake>>;
    /// Claims due pending wakes for one session only, fencing each claim with a queue lease.
    async fn claim_pending_wake_effects(
        &self,
        session: SessionId,
        claim: EffectClaim,
    ) -> StoreResult<Vec<PendingWakeEffect>>;
    /// Settles a wake only while both its queue lease and wake generation still match.
    async fn settle_pending_wake_effect(
        &self,
        settlement: &PendingWakeEffectSettlement,
    ) -> StoreResult<bool>;
    /// Deletes the deferred wake of `session` about `task`; `false` when there was none.
    async fn drop_pending_wake(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool>;
    // ---- new-task wakes (axl-162822b2) ----
    /// Deletes every session's deferred wake about `task` whose newest trigger is
    /// `trigger` (a claimed task's `new_task` wakes); returns how many went.
    async fn drop_task_pending_wakes(
        &self,
        task: TaskId,
        trigger: crate::domain::WakeTrigger,
    ) -> StoreResult<u64>;

    /// The extra participating projects listed for `id` (not its home project).
    async fn task_projects(&self, id: TaskId) -> StoreResult<Vec<ProjectId>>;
    /// Tasks matching every set filter field, in `filter.order` (oldest first by default). `project` also matches tasks
    /// that list it as an extra participating project.
    async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>>;
    /// A picker's tasks (`OptionSearch`): tasks whose title contains the text or whose
    /// short id starts with it (`short_prefix`), of `project` (or spanning it) when set.
    /// Title prefixes and short-id matches come first, then the most recently updated; at
    /// most `capped()`.
    async fn task_options(&self, search: &OptionSearch) -> StoreResult<Vec<TaskMatch>>;
    /// How many tasks `list_tasks(filter)` would return ignoring `after`, `limit` and `order`.
    async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64>;
    /// In one transaction: for each listed id whose task is `done`, sets `acked_at = now` on it
    /// and on every `done` descendant, wherever `acked_at` is still null. Ids that are unknown
    /// or not done are skipped (their descendants too). Returns the ids newly acked.
    async fn ack_done_tasks(&self, ids: &[TaskId], now: OffsetDateTime)
    -> StoreResult<Vec<TaskId>>;
    /// Appends `event` to its task's history and nothing else: the task row (status,
    /// `version`, `updated_at`) is untouched and a child's event is not bubbled to its
    /// parent. For Axle's own notes (`queued`, `routed`, `wake_sent`, `wake_failed`).
    async fn append_task_event(&self, event: &TaskEvent) -> StoreResult<()>;
    /// A task's history, oldest first.
    async fn task_events(&self, id: TaskId) -> StoreResult<Vec<TaskEvent>>;
    /// A page of a task's history, newest first: only events of `kind` when set, and only
    /// events older than the event `before` (in `(at, id)` order) when set.
    async fn task_events_page(
        &self,
        id: TaskId,
        kind: Option<TaskEventKind>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEvent>>;
    /// The human's events on task `id` made through an operator device (`HUMAN_VIA`): each
    /// event's id with the device token's label, for "you, via <device>" on the timeline.
    async fn human_event_devices(&self, id: TaskId) -> StoreResult<Vec<(uuid::Uuid, String)>>;
    /// Cross-project task event feed, newest first. When `project` is set, includes tasks
    /// led by or involving that project. `before` is the last event id from the prior page.
    async fn task_events_activity_page(
        &self,
        project: Option<ProjectId>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEventActivity>>;
    /// For each listed task that has one, its newest event of `kind`: the first that
    /// `task_events_page(id, Some(kind), None, 1)` gives, for all the tasks in one read.
    async fn latest_task_events(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>>;
    /// The task's newest `checked` event (an `axl check` result) whose payload `head` is
    /// `head`, in `task_events_page` order.
    async fn latest_check(&self, task: TaskId, head: &str) -> StoreResult<Option<TaskEvent>>;
    /// Every event of `kind` of the listed tasks, oldest first (each task's in
    /// `task_events` order), in one read.
    async fn task_events_of_kind(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>>;
    /// The children of every listed task, as `list_tasks` with `parent` set gives each
    /// task's (every status, oldest first), for all the tasks in one read.
    async fn children_of(&self, parents: &[TaskId]) -> StoreResult<Vec<Task>>;
    /// The parent rule for parents whose children all closed before it lifted autonomy's
    /// block (#468): every `blocked` task with at least one child and none open whose newest
    /// block is autonomy's is lifted and moved on at `now` as its last child closing would
    /// have (`children_complete`, then `review`, or finished when Axle created it, up the
    /// tree), applying `unblock` to what a finished task releases. A block an agent or the
    /// human set stays. One transaction for the batch; returns each moved parent (`task`) with
    /// what the rule did, oldest parent first. Leader-only, from the autonomy pass.
    async fn sweep_closed_parents(
        &self,
        now: OffsetDateTime,
        unblock: Option<crate::store::UnblockRule>,
    ) -> StoreResult<Vec<Transitioned>>;
    /// For each listed task that exists, what its stall check reads (`TaskActivity`), in
    /// one read.
    async fn task_activity(&self, ids: &[TaskId]) -> StoreResult<Vec<crate::store::TaskActivity>>;

    /// The spec §8 guarded claim. In one transaction: locks and reads the task, runs the
    /// guarded `UPDATE … RETURNING`, and on success appends the event from `claim_event`.
    async fn claim_task(&self, task: TaskId, req: &ClaimRequest) -> StoreResult<ClaimAttempt>;
    /// Claims the highest-priority, then ranked (`Task::rank`), then oldest, task in `project` that is `open` or `claimed` with an expired
    /// lease and that the claimant is eligible for (Postgres: `FOR UPDATE SKIP LOCKED`),
    /// through the same guarded claim and event as `claim_task`. `None` if there is none.
    async fn claim_next_task(
        &self,
        project: ProjectId,
        req: &ClaimRequest,
    ) -> StoreResult<Option<Task>>;
    /// The unsatisfied blockers of `task` (its `blocked-by` links whose target is neither
    /// `done` nor `cancelled` and whose own delivery stage is before `merged`), oldest first:
    /// what keeps it out of `claim_task`, `claim_next_task` and `claimable_tasks`.
    async fn unsatisfied_blockers(&self, task: TaskId) -> StoreResult<Vec<Blocker>>;
    /// `unsatisfied_blockers` for many tasks in one read (the board's "Blocked by" badges):
    /// `(blocked task, blocker)` pairs, ordered by blocked task, then each task's blockers
    /// oldest first. Tasks with no unsatisfied blocker have no pair.
    async fn unsatisfied_blockers_of(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, Blocker)>>;
    /// The tasks `claim_next_task` picks from (same `WHERE`, same order), read only: the
    /// first `limit` (highest priority first, then by rank, then oldest) and the total. Claims and locks
    /// nothing.
    async fn claimable_tasks(
        &self,
        project: ProjectId,
        claimant: &Claimant,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Claimable>;
    /// A guarded state change: applies only if the task's status is in `from`, (when
    /// `plan_from` is set) its plan state is in `plan_from` and (when `owner` is set)
    /// `owner_session_id = owner`. Appends `event`, and `message` when set, in the same
    /// transaction.
    /// `None` when the guard did not match (callers re-read to explain why).
    async fn transition_task(&self, req: &TransitionRequest) -> StoreResult<Option<Transitioned>>;
    /// The human's Start on `req.task`, in one transaction. Every `backlog` task in its
    /// subtree (the task included) becomes `open`: a leaf (no children) sanctioned, a task
    /// with children of its own unsanctioned (a container, at every level). Every ancestor
    /// still in the backlog becomes `open` and unsanctioned too, so no started task has a
    /// backlog ancestor. Each moved task clears `plan_only`, bumps `version` and gets one
    /// `started` event (`started_payload`). Returns the moved tasks (empty: nothing in that
    /// subtree was in the backlog, or an ancestor is being planned only, whose approval
    /// returns it to the backlog). A task in the subtree being planned only (the root too) is
    /// not descended into: what is parked under it stays parked.
    async fn start_backlog(&self, req: &StartRequest) -> StoreResult<Vec<Task>>;
    /// Starts a backlog subtree and durably assigns its selected session wake or fleet run
    /// in the same transaction. An empty `moved` result means the task was not startable.
    async fn start_backlog_and_assign(
        &self,
        req: &StartRequest,
        assignment: &BacklogDispatchAssignment,
    ) -> StoreResult<Vec<Task>>;
    /// Applies `req` (a stale holder's release, `blocked` / `review` / `delivering` → `open`, or its escalation, which keeps the status) only while
    /// `guard` holds, read in the same transaction as the write: `guard.owner` still holds the
    /// task at `guard.version`, the task waits on nobody in Axle (`waiting_on` is not the human
    /// or a task), and no session of the owner's agent made a tool call after
    /// `guard.quiet_before`. `None` when any of that does not hold.
    async fn release_stale_holder(
        &self,
        guard: &StaleRelease,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>>;
    /// `req.root`'s transition (to `done`) for the root and every open descendant, in one
    /// transaction: applies only if the root's status, read under the lock, is in
    /// `req.root.from`. Descendants go first, deepest first (each through the same guarded
    /// change and parent rule as `transition_task`, see `subtree_step`), then the root, all
    /// with the same note and actor; a descendant the parent rule already finished on the way
    /// is skipped. Every finished task unblocks its waiters (`req.root.unblock`). `None`
    /// (nothing written) when the root's guard or any step did not match.
    async fn mark_done_subtree(&self, req: &SubtreeDoneRequest)
    -> StoreResult<Option<SubtreeDone>>;
    /// A guarded edit, in one transaction: applies only if the task is not `done` /
    /// `cancelled` and `req.agent` created it or `req.session` holds it (`claimed`, `blocked`
    /// or `review`). Sets the title and/or body (`None` keeps each), bumps `version` /
    /// `updated_at`, and appends `req.event` with its payload set to the replaced values
    /// (`previous_title` / `previous_body`, read under the lock). `None` when the guard did not
    /// match (callers re-read to explain why).
    async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>>;
    /// Changes the current estimate and appends its revision event atomically. Returns `None`
    /// when the task is absent, `done` or `cancelled` (checked in the guarded update), the
    /// rationale is blank, or the size is unchanged.
    async fn revise_task_estimate(
        &self,
        req: &ReviseTaskEstimateRequest,
    ) -> StoreResult<Option<Task>>;
    /// A guarded change of a task's explicit requirements, in one transaction: applies only
    /// if the task is not `done` / `cancelled` and the editor is the human, created it, or
    /// holds it (the `edit_task` rule). Bumps `version` / `updated_at` and appends
    /// `req.event` (`requirements_changed`) with the previous and new lists. The same list
    /// writes nothing (`Unchanged`).
    async fn set_task_requirements(
        &self,
        req: &RequirementsRequest,
    ) -> StoreResult<RequirementsOutcome>;
    /// Whether `session` ever claimed `task` (distinguishes "lost the lease" from "never
    /// owned it").
    async fn session_held_task(&self, task: TaskId, session: SessionId) -> StoreResult<bool>;
    /// Sets `lease_expires_at = now + ttl` (the task's own TTL, else `default_ttl`) on every
    /// `claimed` or `planning` task owned by `session` whose lease has not yet expired at `now`
    /// (heartbeat renewal never revives an expired lease, and a submitted plan has no lease).
    /// Returns the number of leases extended.
    async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<u64>;
    /// Read only: the shortest TTL (the task's own, else `default_ttl`) among the leases
    /// `extend_session_leases` would extend at `now`; `None` when the session holds none.
    async fn shortest_live_lease(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<Option<Duration>>;
    /// Records where work lives (see `WorkspaceWrite` and `workspace_change` for the rule),
    /// in one transaction: each task whose workspace changes gets its row replaced and a
    /// `workspace` event appended (payload: `workspace_payload`). Returns the tasks that
    /// changed; an explicit write the guard refuses changes nothing and returns none. A
    /// task whose path or branch changes has its recorded push marked unpushed.
    async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>>;
    /// The task's recorded workspace, if any.
    async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>>;
    /// The project's tasks whose recorded workspace on `host` is exactly `path` or on exactly
    /// `branch` (either may be `None`), by id.
    async fn tasks_at_workspace(
        &self,
        project: ProjectId,
        host: &str,
        path: Option<&str>,
        branch: Option<&str>,
    ) -> StoreResult<Vec<TaskId>>;
    /// Records a push (`PushWrite`) on every task `w.session` holds (`planning`, `claimed`,
    /// `blocked`, `review` or `delivering`) whose workspace is `w.path` on `w.branch`, or
    /// that has a linked PR with head branch `w.branch` and no workspace on that branch
    /// elsewhere, replacing the task's previous push. A watch's report (`w.watched`) never
    /// replaces a push recorded for another branch: it is an older branch's, and the newer
    /// push stands. Nor does any report observed before the push this session
    /// recorded (`w.observed` earlier than `pushed_at`, both in the hook's clock; an
    /// earlier owner's push does not hold back the new owner's), or before the task's
    /// workspace last moved (`w.observed_server` earlier than `pushed_moved_at`). Returns those tasks' ids.
    async fn record_push(&self, w: &PushWrite<'_>) -> StoreResult<Vec<TaskId>>;
    /// The task's last recorded push, if any.
    async fn task_push(&self, task: TaskId) -> StoreResult<Option<TaskPush>>;
    /// Stores a task branch's hunks (`store::branch_hunks` holds the rule); `true` when
    /// written, `false` when the stored set is newer or better, or the task is gone.
    async fn record_branch_hunks(&self, w: &BranchHunksWrite<'_>) -> StoreResult<bool>;
    /// The task's stored hunk sets, one per branch, ordered by branch.
    async fn task_branch_hunks(&self, task: TaskId) -> StoreResult<Vec<BranchHunks>>;

    // ---- standing jobs (`store::standing_jobs`) ----

    /// Creates a job, enabled, in `d.project` (a folded project reads as its survivor);
    /// `d.id` is ignored. `NameTaken` when the project already has a job of that name.
    async fn create_standing_job(&self, d: &StandingJobDraft<'_>) -> StoreResult<StandingJobWrite>;
    /// Replaces job `d.id`'s name, instructions and pin (`d.project` is ignored).
    async fn update_standing_job(&self, d: &StandingJobDraft<'_>) -> StoreResult<StandingJobWrite>;
    /// The jobs of `project` and of the projects folded into it (a folded project reads as
    /// its survivor), by name.
    async fn list_standing_jobs(&self, project: ProjectId) -> StoreResult<Vec<StandingJob>>;
    async fn get_standing_job(
        &self,
        id: crate::domain::StandingJobId,
    ) -> StoreResult<Option<StandingJob>>;
    /// Enables or disables a job; `false` when it does not exist.
    async fn set_standing_job_enabled(
        &self,
        id: crate::domain::StandingJobId,
        enabled: bool,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// The jobs `tasks` came through, one row per task that has one (a batched read for the
    /// board's and task page's "Standing job" chip).
    async fn list_task_standing_jobs(
        &self,
        tasks: &[crate::domain::TaskId],
    ) -> StoreResult<Vec<TaskStandingJob>>;
    /// Every enabled job of the scope with a host or harness pin (the Agents list's
    /// "handles"), by name; a folded project's job carries its survivor's `project_id`.
    async fn list_pinned_standing_jobs(&self) -> StoreResult<Vec<StandingJob>>;
    /// `project`'s task source bindings (a folded project reads as its survivor) and the job
    /// each routes to, by source and host.
    async fn list_standing_job_sources(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<StandingJobSource>>;
    /// Makes `sources` (source, host) of job `job`'s project the ones that route to it: each
    /// listed binding moves to the job (from any other job), every other binding of the job
    /// is cleared. `false` when the job does not exist. (`StandingJobDraft::sources` does the
    /// same inside a job's create or edit.)
    async fn set_standing_job_sources(
        &self,
        job: crate::domain::StandingJobId,
        sources: &[(String, String)],
    ) -> StoreResult<bool>;

    // ---- fleet (`store::fleet` holds the types and rules) ----

    /// Queues `run` for its task in one guarded insert: the task is `open`, its claim
    /// lapsed, or it is held by the session of an ended run of it (a follow-up); and it has
    /// no live run (the partial unique index decides a race). Records `queued`.
    async fn fleet_queue_run(&self, run: &NewRun) -> StoreResult<Result<FleetRun, QueueRefusal>>;
    /// Queues an operator-selected run and completes its idempotency row atomically.
    async fn fleet_queue_operator_run(
        &self,
        run: &NewRun,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Result<FleetRun, QueueRefusal>>;
    /// Claims for `node` (when `active` and under capacity) the highest-priority, then
    /// oldest, queued run whose harness it offers: `claimed`, the lowest free slot, a new
    /// epoch and lease, its deadline, and the run token `offer` carries (kind `run`, expiring
    /// `RUN_TOKEN_GRACE` after the deadline, granted this scope), in one transaction.
    async fn fleet_claim(
        &self,
        node: FleetNodeId,
        offer: &ClaimOffer,
    ) -> StoreResult<Option<FleetRun>>;
    /// Records a node's heartbeat and renews the leases of the listed runs it still holds at
    /// their epoch. `None` for a removed or unknown node.
    async fn fleet_heartbeat(
        &self,
        node: FleetNodeId,
        report: &HeartbeatReport,
    ) -> StoreResult<Option<HeartbeatOutcome>>;
    /// `claimed → preparing`, guarded on the epoch; `false` when the run is not live at it.
    async fn fleet_phase(
        &self,
        run: FleetRunId,
        epoch: i64,
        detail: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Stores `chunks` while the run is live at `epoch` and under `cap` bytes (lines cut to
    /// `LOG_LINE_MAX`); records `log_capped` once. `None` when the run is not live at it.
    async fn fleet_append_log(
        &self,
        run: FleetRunId,
        epoch: i64,
        chunks: &[LogChunk],
        cap: i64,
        now: OffsetDateTime,
    ) -> StoreResult<Option<LogAppend>>;
    /// Ends a live run at `epoch` as `finished` or `failed` and revokes its run token; with
    /// `auth_failed`, the node's harness reads `needs_login`. `None` when not live at it.
    async fn fleet_finish(
        &self,
        run: FleetRunId,
        epoch: i64,
        finish: &RunFinish,
    ) -> StoreResult<Option<FleetRun>>;
    /// Cancels a live run (`by` is recorded) and revokes its run token.
    async fn fleet_cancel(
        &self,
        run: FleetRunId,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<FleetRun>>;
    /// Ends runs whose lease lapsed (`lost`) or whose deadline passed (`timed_out`),
    /// revoking their tokens; a lost run under its `max_retries` queues its retry in the same
    /// transaction.
    async fn fleet_expire(&self, now: OffsetDateTime) -> StoreResult<Vec<ExpiredRun>>;
    /// Sets an ended run's outcome once; `false` when it had one or is live.
    async fn fleet_set_outcome(
        &self,
        run: FleetRunId,
        outcome: RunOutcome,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Every node, removed ones too, by name.
    async fn fleet_nodes(&self) -> StoreResult<Vec<FleetNode>>;
    /// The node whose token is `token`.
    async fn fleet_node_by_token(&self, token: TokenId) -> StoreResult<Option<FleetNode>>;
    /// Drains, undrains or removes a node (removing revokes its token); `false` for an
    /// unknown or removed node.
    async fn fleet_set_node_status(
        &self,
        node: FleetNodeId,
        status: NodeStatus,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    async fn fleet_run(&self, run: FleetRunId) -> StoreResult<Option<FleetRun>>;
    /// Runs, newest first.
    async fn fleet_runs(&self, filter: &RunFilter) -> StoreResult<Vec<FleetRun>>;
    /// A run's events, oldest first.
    async fn fleet_run_events(&self, run: FleetRunId) -> StoreResult<Vec<RunEvent>>;
    /// A run's log lines after `after_seq`, in order, at most `limit`.
    async fn fleet_run_logs(
        &self,
        run: FleetRunId,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<RunLogLine>>;
    /// The last at most `limit` log lines of `run` that are not `stdout` (the harness's own
    /// stream): its stderr and the node's steps, in order.
    async fn fleet_run_log_tail(&self, run: FleetRunId, limit: u32)
    -> StoreResult<Vec<RunLogLine>>;
    /// The run whose id ends in the 8 hex digits of `short` (`run-xxxxxxxx`, any case);
    /// `None` when none or several do.
    async fn fleet_run_by_short(&self, short: &str) -> StoreResult<Option<FleetRunId>>;
    /// Lists credential metadata only; sealed bytes are never returned by this operation.
    async fn fleet_credentials(&self) -> StoreResult<Vec<FleetCredentialMetadata>>;
    /// Lists harness and optional node bindings; never includes sealed bytes.
    async fn fleet_credential_bindings(
        &self,
        credential: &str,
    ) -> StoreResult<Vec<FleetCredentialBinding>>;
    /// Lists append-only, secret-free credential changes in time order.
    async fn fleet_credential_audit(&self) -> StoreResult<Vec<FleetCredentialAuditRecord>>;
    /// Creates or replaces a server-sealed provider API key record.
    /// The credential write and its audit row are atomic.
    async fn fleet_put_credential(
        &self,
        credential: &FleetCredentialWrite,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Adds or replaces a credential's binding for one harness and optional node.
    /// The binding write and its audit row are atomic.
    async fn fleet_bind_credential(
        &self,
        binding: &FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Removes one binding.
    /// The binding removal and its audit row are atomic.
    async fn fleet_unbind_credential(
        &self,
        binding: &FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Atomically consumes one credential for a live run owned by `node` at `epoch`.
    async fn fleet_fetch_run_credential(
        &self,
        fetch: FleetCredentialFetch,
    ) -> StoreResult<Option<SealedFleetCredential>>;
    /// Stores a sealed per-run GitHub token while its run is live at `epoch`; `false` (and
    /// nothing stored) once the run ended or moved on, so the caller revokes the token.
    async fn fleet_put_github_token(
        &self,
        token: &RunGithubToken,
        epoch: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// The run's newest unrevoked GitHub token that expires after `fresh_until`.
    async fn fleet_github_token(
        &self,
        run: FleetRunId,
        fresh_until: OffsetDateTime,
    ) -> StoreResult<Option<RunGithubToken>>;
    /// Unrevoked GitHub tokens of ended runs, and expired ones.
    async fn fleet_github_tokens_to_revoke(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<RunGithubToken>>;
    async fn fleet_mark_github_token_revoked(
        &self,
        id: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// Deletes at most `limit` log lines written before `before`; the count deleted.
    async fn fleet_prune_logs(&self, before: OffsetDateTime, limit: u32) -> StoreResult<u64>;

    // ---- findings board (`store::knowledge` holds the rules) ----

    /// Posts a note, or folds it into the open note of its project, kind and fold key; a
    /// `failed` note supersedes the open `patch_summary` with its fold key.
    async fn post_finding(&self, f: &NewProjectFinding<'_>) -> StoreResult<PostedFinding>;
    /// Notes matching `filter`, pinned first, then newest `updated_at`.
    async fn list_findings(&self, filter: &FindingFilter<'_>) -> StoreResult<Vec<Finding>>;
    /// A note with its history, oldest event first.
    async fn get_finding(&self, id: FindingId)
    -> StoreResult<Option<(Finding, Vec<FindingEvent>)>>;
    /// Resolves, archives, pins or unpins a note; `false` when the step does not apply to
    /// its current state or the note is missing.
    async fn set_finding_status(&self, c: &FindingStatusChange<'_>) -> StoreResult<bool>;
    /// Stores a note's vector; `false` when its text changed since `seen_updated_at`.
    async fn set_finding_embedding(&self, w: &FindingEmbeddingWrite<'_>) -> StoreResult<bool>;
    /// Notes not archived whose vector is missing or from another model, oldest first.
    async fn list_findings_needing_embedding(
        &self,
        model: &str,
        limit: u32,
    ) -> StoreResult<Vec<Finding>>;
    /// The hunk sets of every live task in `project` (a folded one reads as its survivor;
    /// `None`: every project), each with its task's project: tasks not `done` or
    /// `cancelled`, leaving out a branch whose PR of that task merged or closed, or is
    /// stacked on another task's open PR in its repository (its lines are against that
    /// branch, not the default one). Ordered by task, then branch.
    async fn live_branch_hunks(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(ProjectId, BranchHunks)>>;

    // ---- file reservations ----

    /// Replaces `d.task`'s declared paths with `d.paths`, in one transaction, if `d.session`
    /// holds the task (`planning`, `claimed`, `blocked` or `review`, its lease not expired at
    /// `d.now`). Declared rows of an earlier holder are dropped; a changed set appends a
    /// `paths_declared` event (payload: `paths_payload`, note: `paths_note`), an unchanged one
    /// records nothing. `None` when the session does not hold the task.
    async fn declare_paths(&self, d: &PathsDeclaration<'_>) -> StoreResult<Option<PathsDeclared>>;
    /// The live reservations at `now`, in `project` or every project: one entry per task,
    /// source and (for `pr`) PR, ordered by task id. A reservation is in its
    /// `LiveReservation::project_id`: a `pr` one in its PR's repository's project, a declared
    /// one in the task's. A declared reservation
    /// is live while the task is `planning`, `claimed`, `blocked` or `review`, its lease has not
    /// expired, and it is held by the agent that declared the paths; a `pr` one while its own
    /// PR is linked to the task and open and the task is neither done nor cancelled (its `pr`
    /// is that PR's number).
    async fn live_reservations(
        &self,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<LiveReservation>>;
    /// Replaces the `pr` reservations of `w.task`'s PR `w.repo`#`w.number` with `w.paths`, in
    /// one transaction, if that PR is linked to the task, open and at `w.head_sha`; `w.head_sha`
    /// `None` clears them whatever the PR's state. The task's other PRs keep theirs. When the
    /// head (compared with that PR's last `pr_paths` event) or the set
    /// changed, the rows are replaced, a `pr_paths` event is appended (payload:
    /// `pr_paths_payload`, note: `pr_paths_note`) and `w.notes` are inserted; otherwise nothing
    /// is written. `None` when the guard refuses.
    async fn record_pr_paths(&self, w: &PrPathsWrite) -> StoreResult<Option<PrPathsRecorded>>;

    // ---- delegations ----

    /// Records a subagent dispatch (PreToolUse), or its launch report (PostToolUse, with
    /// `launch`), linking the task the rule in `DelegationDispatch` picks. Returns the row.
    async fn record_delegation(&self, d: &DelegationDispatch<'_>) -> StoreResult<Delegation>;

    /// A subagent's own hook event: bumps (and with `finish` closes) its delegation. `None`
    /// when no delegation of the session is or can be attached to that subagent id.
    async fn delegation_activity(
        &self,
        a: &DelegationActivity<'_>,
    ) -> StoreResult<Option<Delegation>>;

    /// Marks the session's `active` delegations `lost` (a compaction or resume); returns how
    /// many. Later activity from a subagent revives its delegation.
    async fn mark_delegations_lost(
        &self,
        session: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<u64>;

    /// The delegations matching `q` (by task, session and/or agent), oldest first, with their
    /// status as of `now`.
    async fn list_delegations(
        &self,
        q: &DelegationQuery,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<Delegation>>;

    /// One delegation, with its status as of `now`.
    async fn get_delegation(
        &self,
        id: DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Delegation>>;

    /// Records the last tool a session's hooks reported (one row per session).
    async fn record_session_tool(
        &self,
        session: SessionId,
        tool: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()>;

    /// The last reported tool of each of `sessions` that has one.
    async fn session_tools(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionTool>>;

    /// Every delegation still open (stored `active`: reads as `active` or `quiet`), oldest
    /// first, with its status as of `now`.
    async fn open_delegations(&self, now: OffsetDateTime) -> StoreResult<Vec<Delegation>>;

    /// Marks an open delegation `lost` (the human released it); `None` when it is not open.
    async fn release_delegation(
        &self,
        id: DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Delegation>>;

    // ---- needs you: snoozed and dismissed cards (`store::needs_you`) ----

    /// Hides a Needs you card (replacing any hide of the same key) and, when given, appends
    /// `event` to its task's history in the same transaction.
    async fn set_needs_you_hide(
        &self,
        hide: &NeedsYouHide,
        event: Option<&TaskEvent>,
    ) -> StoreResult<()>;

    /// Removes the hide of `card_key` (Unsnooze, Restore). Appends `event` only when there
    /// was one. Whether there was one.
    async fn clear_needs_you_hide(
        &self,
        card_key: &str,
        event: Option<&TaskEvent>,
    ) -> StoreResult<bool>;

    /// Every hide, by key.
    async fn needs_you_hides(&self) -> StoreResult<Vec<NeedsYouHide>>;

    /// Deletes each of `stale` that is unchanged since it was read (same key and
    /// `created_at`), so a hide set meanwhile survives. How many went.
    async fn prune_needs_you_hides(&self, stale: &[NeedsYouHide]) -> StoreResult<u64>;

    /// The titles of those of `ids` that exist (any status), in no set order: the tasks
    /// Needs you's reply cards belong to, in one read instead of one per card.
    async fn task_titles(&self, ids: &[TaskId]) -> StoreResult<Vec<(TaskId, String)>>;

    // ---- messages ----

    /// Inserts the message and, for agent-, session- and human-addressed messages, its
    /// recipient row. Project and task messages get recipient rows when read. Returns the
    /// message as stored: an id retired by an adoption that committed after the caller
    /// resolved it is the survivor's, so events published from it reach the live recipient.
    async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message>;
    /// Inserts `message` (addressed to a task thread, with a subject) unless that thread
    /// already holds a message with the same subject: the check and the insert are one
    /// transaction that locks the task (on Postgres the task row, across replicas; SQLite's
    /// write lock), so concurrent calls insert it once. `None` when it was already there.
    async fn insert_message_once(&self, message: &Message) -> StoreResult<Option<Message>>;
    /// Inserts `message` (the human's reply in a work request's thread) only while its task
    /// is still a `requested` task at `version`: the check and the insert are one
    /// transaction holding the task (the row lock on Postgres, SQLite's write lock). `None`:
    /// the request changed, nothing was written.
    async fn insert_request_reply(
        &self,
        message: &Message,
        version: i64,
    ) -> StoreResult<Option<Message>>;
    /// Inserts a free pusher announcement only while its follow-up remains unheld.
    async fn insert_free_pusher_note(
        &self,
        req: &PusherNoteRequest,
    ) -> StoreResult<Option<Message>>;
    /// Inserts the human's reply `message` and, in the same transaction, archives (acks) the
    /// human's copy of the message it answers (`message.reply_to`). Returns the message as
    /// stored, as `insert_message` does.
    async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message>;
    /// An agent settles its own question: in one transaction, archives the human's open copy
    /// of `message.reply_to` with `message.body` as its `settled_note`, then inserts
    /// `message`. `None` (nothing written) when that copy is already archived or missing, so
    /// of two racing settles exactly one wins.
    async fn settle_question(
        &self,
        message: &Message,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Message>>;
    async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>>;
    /// The recipient's unacked messages matching `filter`, oldest first. In one write
    /// transaction: first gives the recipient a row for every project / task message now
    /// due to it, then stamps `delivered_at` (once) on the rows returned.
    async fn inbox(
        &self,
        to: Recipient,
        filter: &InboxFilter,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<InboxItem>>;
    /// Acks the recipient's rows for `ids` (once per agent for agent rows, per session for
    /// session rows). Ids that are not the recipient's, or already acked, are skipped.
    /// Returns how many rows were newly acked.
    async fn ack_messages(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64>;
    /// Sets `read_at` (once) on the recipient's rows for `ids`; returns how many changed.
    async fn mark_read(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64>;
    /// How many messages `inbox` with no filter (`importance`: only that importance) would
    /// return, without writing anything. For the human, a count of its open rows (all written
    /// at send time) over an index.
    async fn unread_count(&self, to: Recipient, importance: Option<Importance>)
    -> StoreResult<u64>;
    /// The recipient's direct mail (addressed to its agent or its session, never project or
    /// task mail) that is neither acked nor delivered, sent after the message `after` (all
    /// such mail when `None` or unknown), oldest first, without writing anything and with
    /// no page limit. What an `axl watch` reconciles from after a gap in its event stream.
    async fn undelivered_direct_mail(
        &self,
        to: Recipient,
        after: Option<MessageId>,
    ) -> StoreResult<Vec<Message>>;
    /// Full-text match of every word of `query` over subject + body, newest first.
    /// `query` must contain at least one non-blank word.
    async fn search_messages(
        &self,
        query: &str,
        project: Option<ProjectId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>>;
    /// A task's thread, oldest first.
    async fn task_thread(&self, task: TaskId) -> StoreResult<Vec<Message>>;
    /// A page of a task's thread, newest first; with `before`, only messages sent before
    /// that one (an unknown `before` gives nothing).
    async fn task_thread_page(
        &self,
        task: TaskId,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>>;
    /// For each listed task whose thread has one, its newest message of `kind` (the last
    /// such in `task_thread`), for all the tasks in one read.
    async fn latest_thread_messages(
        &self,
        ids: &[TaskId],
        kind: crate::domain::MessageKind,
    ) -> StoreResult<Vec<Message>>;
    /// Every message (or only those whose `project_id` is `project`), newest first; with
    /// `before`, only messages sent before that one. An unknown `before` gives nothing.
    async fn list_messages(
        &self,
        project: Option<ProjectId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>>;
    /// Delivery receipts for `ids`, in the same order (an unknown id gets an empty receipt).
    async fn message_receipts(&self, ids: &[MessageId]) -> StoreResult<Vec<MessageReceipt>>;
    /// The direct messages between the human and `agent` (every agent with `None`), newest
    /// first: the agent's mail to the human and the human's mail to the agent, across all its
    /// sessions. With `before`, only messages sent before that one (an unknown `before` gives
    /// nothing). Mail the human sent to one session is not included.
    async fn conversation(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<ConversationItem>>;
    /// Ordinary direct messages between this scope's human and its agents, newest first.
    /// The exclusive cursor must name an eligible message in this scope and agent filter.
    async fn direct_chats(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<DirectChatMessage>>;
    /// The human's open (unarchived) mail from agents, and of it the direct mail not read
    /// yet (the Chat tab's count), in one index read of the human's open rows.
    async fn human_unread_counts(&self) -> StoreResult<HumanUnread>;
    /// What waits on the human's attention, oldest first, at most `limit`: unarchived
    /// human-due messages (the human's unacked rows; an agent's post in the thread of a task
    /// the human created gets its row at send time) that are not plans and either meet their
    /// project's threshold in `min` or carry quick-reply options (a question). The thresholds
    /// apply before the limit. Read-only: nothing is marked delivered. An index read of the
    /// human's open rows, never a scan of every message.
    async fn human_attention(
        &self,
        limit: u32,
        min: &AttentionThresholds,
    ) -> StoreResult<Vec<Message>>;
    /// `human_attention`, split by the human's live snoozes of each message's Reply card
    /// (`needs_you_hides` key `reply:<id>` whose `until` is after `now`): the messages not
    /// snoozed, up to `limit`, then the snoozed ones, up to `limit`. Snoozed replies never
    /// take a place under the limit from the rest.
    async fn human_attention_split(
        &self,
        limit: u32,
        min: &AttentionThresholds,
        now: OffsetDateTime,
    ) -> StoreResult<(Vec<Message>, Vec<Message>)>;
    /// The tasks whose thread holds urgent mail waiting on the human (the same messages
    /// `human_attention` would list, urgent only, with no page limit), each once, by id.
    async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>>;

    // ---- usage ----

    /// In one transaction, for each record: upserts by `(agent.harness, key)`. A new row takes
    /// the batch's session/agent/project/token, `pricer`'s price and one allocation row per task
    /// `session` held at `occurred_at` (`parts` = how many), or one `(NULL, 1)` row. An existing
    /// row written by the same token keeps its session, model, billing, times and allocations,
    /// takes the larger value of each count, and is re-priced from the merged counts; one
    /// written by another token is left as it is (a duplicate).
    async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten>;
    async fn get_usage(&self, harness: &str, key: &str) -> StoreResult<Option<StoredUsage>>;
    /// One row per group (one row for `Total`, even when nothing matches), unordered.
    async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>>;
    /// `usage_summary` computed from the raw records and allocations only, never the rollup:
    /// the reference the rollup read must equal (tests, benches, and the task-and-subtasks
    /// filter, which the rollup cannot answer).
    async fn usage_summary_raw(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>>;
    /// Recomputes `domain`'s rollup from the raw rows (`store::rollup`): every bucket holding
    /// a row received at or after `since`, or the whole rollup for `None`; then stores the
    /// reconcile cursor and `rebuilt_at = now` in `rollup_state`. One transaction, exclusive
    /// of the domain's writers. Idempotent.
    async fn rebuild_rollup(
        &self,
        domain: rollup::RollupDomain,
        since: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<rollup::RollupRebuilt>;
    /// `domain`'s `rollup_state` row, if it has one.
    async fn rollup_state(
        &self,
        domain: rollup::RollupDomain,
    ) -> StoreResult<Option<rollup::RollupState>>;
    /// Up to `limit` rows in id order after `after`, `occurred_at >= since` when set, only
    /// NULL-cost rows when `unpriced_only`.
    async fn usage_to_reprice(
        &self,
        since: Option<OffsetDateTime>,
        unpriced_only: bool,
        after: Option<UsageId>,
        limit: u32,
    ) -> StoreResult<Vec<RepriceRow>>;
    /// Sets `cost_micros` / `price_ref` (`None`: both NULL) for each id, in one transaction.
    async fn set_usage_costs(&self, costs: &[(UsageId, Option<Priced>)]) -> StoreResult<()>;

    // ---- autonomy (reads only; see `store::autonomy`) ----

    /// The rows `count_wake_attempts(q)` counts, newest first (`created_at`, then id), at most
    /// `limit`.
    async fn wake_attempts(&self, q: &AttemptQuery, limit: u32) -> StoreResult<Vec<WakeAttempt>>;
    /// Retained `wake` kind attempts for the optional task and session, all outcomes newest
    /// first (`created_at`, then id), at most `limit`.
    async fn retained_wake_attempts(
        &self,
        task: Option<TaskId>,
        session: Option<SessionId>,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>>;
    /// The `sent` wakes (kind `wake`) with one of `triggers` for tasks of `project`, newest
    /// first (`created_at`, then id), at most `limit`: the project filter applies before
    /// the limit, so other projects' traffic never hides these.
    async fn project_wake_attempts(
        &self,
        project: ProjectId,
        triggers: &[crate::domain::WakeTrigger],
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>>;
    /// The progress and re-arm marks of `task` for its owner's agent `owner` (a folded agent
    /// reads as its survivor, on either side).
    async fn autonomy_marks(&self, task: TaskId, owner: AgentId) -> StoreResult<AutonomyMarks>;
    /// The tasks of `project` (a folded id reads as its survivor) autonomy may route, those
    /// the most tasks wait on first (as `autonomy_unblocks` counts), then highest priority, then ranked by `rank` before unranked, then oldest (`created_at`, then id), at most `limit`: `open`, or `claimed` / `planning` with
    /// a lapsed lease; not sanctioned (those are the wake queue's); `request_depth = 0`; no
    /// child that is not `done` or `cancelled`; no session reserved for it until after `now`.
    async fn autonomy_open_tasks(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<Task>>;
    /// `autonomy_marks` of every listed `(task, owner agent)` pair, in one read: one row per
    /// pair.
    async fn autonomy_marks_many(
        &self,
        pairs: &[(TaskId, AgentId)],
    ) -> StoreResult<Vec<(TaskId, AutonomyMarks)>>;
    /// For every listed `(task, since)`: the `sent` wakes (kind `wake`) for the task created
    /// at or after `since` with one of `triggers` (any trigger for `None`), counted as
    /// `count_wake_attempts` counts them, with the newest one's time; in one read. A task
    /// with none is left out.
    async fn autonomy_wake_counts(
        &self,
        tasks: &[(TaskId, OffsetDateTime)],
        triggers: Option<&[crate::domain::WakeTrigger]>,
    ) -> StoreResult<Vec<TaskWakes>>;
    /// The newest `released`, `force_released`, `request_approved` or `reopened` event of
    /// every listed task that has one, in one read: when it last became open again.
    async fn autonomy_reopened_at(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, OffsetDateTime)>>;
    /// `autonomy_open_tasks` of every listed project, in one read: `(listed project, task)`,
    /// each project's tasks in `autonomy_open_tasks` order and at most `limit` of them.
    async fn autonomy_open_tasks_many(
        &self,
        projects: &[ProjectId],
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<(ProjectId, Task)>>;
    /// For every listed task that others wait on, how many: the unclosed tasks with a
    /// `blocked-by` link to it, plus its parent while that is not closed. In one read; a task
    /// nobody waits on has no row.
    async fn autonomy_unblocks(&self, tasks: &[TaskId]) -> StoreResult<Vec<(TaskId, u32)>>;
    /// Applies `req` (autonomy's `claimed → blocked`) only while `guard` holds, read in the
    /// same transaction as the write: progress or a re-arm committed after the caller's read
    /// makes it miss (`None`), even when it did not move the task's version, and so does an
    /// owner session that went busy or was reserved for a wake (unexpired at `req.now`).
    async fn block_for_autonomy(
        &self,
        guard: &AutonomyBlock,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>>;
    /// Stores the scope's published autonomy status snapshot, replacing the one there unless
    /// that one was computed later (an older publish that finishes last never wins). Returns
    /// whether it was stored.
    async fn put_autonomy_snapshot(&self, row: &AutonomySnapshotRow) -> StoreResult<bool>;
    /// The scope's published autonomy status snapshot, if one was ever stored.
    async fn autonomy_snapshot(&self) -> StoreResult<Option<AutonomySnapshotRow>>;

    // ---- leader heartbeat (`store::leader`; unscoped, one row per database) ----
    /// Records that `holder` confirmed its leader lock session at `beat_at`, replacing the
    /// stored heartbeat.
    async fn write_leader_heartbeat(
        &self,
        holder: &str,
        beat_at: OffsetDateTime,
    ) -> StoreResult<()>;
    /// The last leader heartbeat, if a leader ever wrote one.
    async fn leader_heartbeat(&self) -> StoreResult<Option<LeaderHeartbeat>>;

    // ---- web UI sessions and shared request limits (`store::ui_sessions`) ----
    /// Stores a new UI session, first deleting every session that expired at or before its
    /// `created_at`.
    async fn create_ui_session(&self, session: &UiSessionRow) -> StoreResult<()>;
    /// The UI session keyed `id` (`ui_session_key` of its cookie), if it is live at `now`
    /// (`expires_at` is after `now`).
    async fn ui_session(&self, id: &str, now: OffsetDateTime) -> StoreResult<Option<UiSessionRow>>;
    /// Sets the session's `last_seen` to `now` when it is older than `stale_before`
    /// (one guarded statement, so concurrent requests write it once). Returns whether it did.
    async fn touch_ui_session(
        &self,
        id: &str,
        now: OffsetDateTime,
        stale_before: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Every UI session live at `now`, as `(id, realm)`: what a server checks against its own
    /// sign-in rules once at start (`ui::sweep_foreign_sessions`).
    async fn ui_session_realms(&self, now: OffsetDateTime) -> StoreResult<Vec<(String, String)>>;
    /// Ends the UI session keyed `id` (logout). Returns whether it existed.
    async fn delete_ui_session(&self, id: &str) -> StoreResult<bool>;
    /// Deletes every UI session that expired at or before `now`; returns how many.
    async fn prune_ui_sessions(&self, now: OffsetDateTime) -> StoreResult<u64>;
    /// Takes one token from the bucket of `take.key` under `take.limiter`, refilled for the
    /// time since its last request (a fresh bucket is full; a clock that steps back refills
    /// nothing). One guarded upsert, so concurrent requests each see the one before: of two
    /// racing for the last token, exactly one is granted. A request that finds its bucket full
    /// also deletes the limiter's buckets idle long enough to be full again.
    async fn take_rate_token(&self, take: &RateTake<'_>) -> StoreResult<RateTaken>;

    // ---- owner grants (`store::admin_grants`) ----
    /// Stores a new pending owner grant request, first deleting every row whose request and
    /// grant both ended at or before its `created_at`. A `user_code_hash` (or `device_hash`)
    /// already stored is a unique violation: the caller draws a new code.
    async fn create_admin_grant(
        &self,
        row: &AdminGrantRow,
        device_hash: &str,
        user_code_hash: &str,
    ) -> StoreResult<()>;
    /// The pending request whose user code hashes to `user_code_hash`, if unexpired at `now`.
    async fn pending_admin_grant(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<AdminGrantRow>>;
    /// Approves or denies a pending request unexpired at `now` (one guarded statement);
    /// whether it was.
    async fn decide_admin_grant(
        &self,
        id: uuid::Uuid,
        approve: bool,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// The CLI's poll: an approved request unexpired at `now` becomes `issued`, holding
    /// `grant_hash` until `grant_expires_at` (one guarded statement, so of two racing polls
    /// exactly one gets the grant); otherwise the request's state is reported.
    async fn poll_admin_grant(
        &self,
        device_hash: &str,
        grant_hash: &str,
        grant_expires_at: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<AdminGrantPolled>;
    /// The purpose of the grant hashing to `grant_hash`, if it is live at `now`.
    async fn admin_grant_purpose(
        &self,
        grant_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>>;
    /// The billing of each session's newest usage record (by `occurred_at`, then id); a
    /// session with no record is left out.
    async fn session_billing(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, Billing)>>;

    // ---- session handoff (`store::handoffs`) ----

    /// Requests a handoff (state `requested`). `None` when the session already holds a live
    /// one (the `session_handoffs_live` index).
    async fn create_handoff(&self, h: &NewHandoff) -> StoreResult<Option<Handoff>>;
    /// The session's live handoff, if any.
    async fn live_handoff(&self, session: SessionId) -> StoreResult<Option<Handoff>>;
    /// Every handoff a listed session sent or received (`session_id` or `to_session_id`),
    /// newest first, in one read.
    async fn handoffs_of_sessions(&self, sessions: &[SessionId]) -> StoreResult<Vec<Handoff>>;
    async fn get_handoff(&self, id: crate::domain::HandoffId) -> StoreResult<Option<Handoff>>;
    /// Moves the handoff to `c.to` when its state is one of `from` and the move is a legal
    /// edge (`handoff_edge_ok`); one guarded UPDATE. `None` when it was not.
    async fn transition_handoff(
        &self,
        id: crate::domain::HandoffId,
        from: &[crate::domain::HandoffState],
        c: &HandoffChange<'_>,
    ) -> StoreResult<Option<Handoff>>;
    /// Handoffs matching `q`, newest first.
    async fn list_handoffs(&self, q: &HandoffQuery) -> StoreResult<Vec<Handoff>>;
    /// For the ticker: `composing` handoffs asked before `composing_before`, and
    /// `resetting` ones reset before `resetting_before`, oldest first.
    async fn due_handoffs(
        &self,
        composing_before: OffsetDateTime,
        resetting_before: OffsetDateTime,
    ) -> StoreResult<Vec<Handoff>>;
    /// Whether the handoff ticker has anything to look at, in one read: a live handoff (any
    /// state of `HandoffState::LIVE`, which covers every due one) or one consumed at or
    /// after `consumed_since`. `false` means its pass would change nothing.
    async fn handoff_tick_due(&self, consumed_since: OffsetDateTime) -> StoreResult<bool>;
    /// Upserts the session's runtime row; `None` fields keep their value, and a context
    /// reading older than the stored one is ignored.
    async fn record_runtime(&self, r: &RuntimeReport<'_>) -> StoreResult<()>;
    /// The runtime rows of these sessions (those that have one).
    async fn session_runtime(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionRuntime>>;
    /// The handoff a newly seen session continues (`RekeyMatch`).
    async fn rekey_match(&self, m: &RekeyMatch<'_>) -> StoreResult<Option<Handoff>>;
    /// Moves `from`'s work to `to` in one transaction (spec "Session re-keying"): held tasks
    /// (lease untouched), pinned workspaces, open delegations, pending wakes, unacked
    /// session mail and the wake reservation, with one `handed_off` event per held task
    /// (also when `from == to`, which moves nothing). `None` when the two sessions belong to
    /// different agents, or either is unknown.
    async fn rekey_session(
        &self,
        from: SessionId,
        to: SessionId,
        handoff: crate::domain::HandoffId,
        trigger: crate::domain::HandoffTrigger,
        now: OffsetDateTime,
    ) -> StoreResult<Option<RekeyOutcome>>;
    /// A consumed handoff received by `from` is now `to`'s (a bridge that registered after
    /// the hook consumed it); guarded on `to_session_id = from`. `None` when it was not.
    async fn retarget_handoff(
        &self,
        id: crate::domain::HandoffId,
        from: SessionId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Handoff>>;
    /// `saved | resetting | awaiting_clear → consumed`, received by `to`; at most once.
    async fn consume_handoff(
        &self,
        id: crate::domain::HandoffId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Handoff>>;

    // ---- limits (harness rate-limit readings; see `store::limits`) ----

    /// Upserts one row per window of `r`, each only when `r.observed_at` is newer than the
    /// stored row's. Returns the rows written.
    async fn record_account_limits(&self, r: &LimitReport) -> StoreResult<u32>;
    /// Every stored window, of one host when `host` is set, ordered by host, harness,
    /// account and window length.
    async fn account_limits(&self, host: Option<&str>) -> StoreResult<Vec<AccountLimit>>;
    /// The account each of `sessions` last reported a reading for (kept per session, so
    /// another session reporting the same account does not unbind it); a session that never
    /// reported one is left out.
    async fn session_accounts(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, AccountKey)>>;
    /// Deletes rows observed before `before`; returns how many.
    async fn sweep_account_limits(&self, before: OffsetDateTime) -> StoreResult<u64>;
    /// Records one normalized stop and its independent cooldown. Replaying the same ID is a
    /// no-op and returns the existing wait record.
    async fn record_limit_stop(&self, report: &LimitStopReport) -> StoreResult<LimitWait>;
    /// Active and historical reset waits for one session, newest stop first.
    async fn limit_waits_for_session(&self, session: SessionId) -> StoreResult<Vec<LimitWait>>;
    /// Cancels a scheduled continuation belonging to `session`; false when missing or sent.
    async fn cancel_limit_continue(
        &self,
        session: SessionId,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Continuations due at `now`, oldest first, excluding cancelled, sent, and stale stops.
    async fn due_limit_continues(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<LimitWait>>;
    /// Claims a due continuation for up to two minutes, unless it was cancelled or sent.
    async fn claim_limit_continue(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool>;
    /// Marks a successfully routed continuation as sent, at most once.
    async fn mark_limit_continue_sent(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool>;

    /// One scope-bound, set-based snapshot of lifecycle, PR observations and wake activity.
    /// The completed stage durations come from the task-flow rollup (`RollupDomain::TaskFlow`).
    async fn process_metrics(&self, filter: &ProcessMetricsFilter) -> StoreResult<ProcessMetrics>;
    /// `process_metrics` with the stage durations computed from the raw task rows, never the
    /// rollup: the reference the rollup read must equal (tests and benches).
    async fn process_metrics_raw(
        &self,
        filter: &ProcessMetricsFilter,
    ) -> StoreResult<ProcessMetrics>;
    /// The tasks deployed in `filter`'s window, from first push to deployed
    /// (`task_flow.first_push_at`, `deployed_at`), oldest deployment first.
    async fn push_to_deploy_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<FlowSample>>;

    // ---- delivery merges (see `store::delivery_merges`) ----

    /// Records one PR merged into its repo's default branch (upserted by `(repo, number)`)
    /// and its counted files, then links again, in the same transaction, every merge of
    /// the repo that may now follow it up (`delivery::followups::relink`).
    async fn record_delivery_merge(&self, w: &DeliveryMergeWrite<'_>) -> StoreResult<()>;
    /// New-side changed line ranges captured from the merge commit patch.
    async fn delivery_merge_hunks(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Vec<DeliveryMergeHunkRange>>;
    /// One recorded merge, with its counted files.
    async fn delivery_merge(&self, repo: &str, number: i64) -> StoreResult<Option<DeliveryMerge>>;
    /// The non-release merges in `filter`'s window, oldest first, with whether each was
    /// reverted or fixed forward.
    async fn delivery_merge_outcomes(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeOutcome>>;
    /// `delivery_merge_outcomes` over every project at once, in the same order, each merge
    /// keyed by the live project the project filter matches it to (a merged project's
    /// merges under its survivor); merges with no project are left out.
    async fn delivery_merge_outcomes_by_project(
        &self,
        since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<Vec<(ProjectId, MergeOutcome)>>;
    // ---- velocity (see `store::velocity`) ----

    /// The non-release merges in `filter`'s window, oldest first, with their size and
    /// opened time.
    async fn velocity_merges(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<VelocityMerge>>;
    /// The features done in `filter`'s window (top-level, done, a PR in the tree), oldest
    /// first, each with its tree's spans.
    async fn feature_flow(&self, filter: &DeliveryMergeFilter) -> StoreResult<Vec<FeatureFlow>>;
    /// The WIP spans (`WIP_AGENT_KINDS`, `WIP_OWNER_KIND`) that overlap `filter`'s window.
    async fn wip_spans(&self, filter: &DeliveryMergeFilter) -> StoreResult<Vec<TaskSpan>>;
    /// The versions and merged-to-released lags of `filter`'s window.
    async fn release_cadence(&self, filter: &DeliveryMergeFilter) -> StoreResult<ReleaseCadence>;
    /// The merge-queue events in `filter`'s window, oldest first.
    async fn merge_queue_events(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeQueueEvent>>;
    /// Records `w` once by its `dedupe_key` (a later write with a reason fills a stored
    /// `None`). Whether it wrote a new row.
    async fn record_merge_queue_event(&self, w: &MergeQueueEventWrite<'_>) -> StoreResult<bool>;
    /// `delivery_merge_outcomes`' merges counted by whole day before `filter.until`
    /// (`FollowupDay`), newest day first; days without a merge are left out.
    async fn delivery_followup_days(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<FollowupDay>>;

    // ---- delivery waits (see `store::delivery_waits`) ----

    /// Records one ready-to-merge reading of a task's PR stack: Ready opens an episode,
    /// Not ready or a closed PR ends the open one without a sample, a merge ends it as a
    /// sample unless Axle's auto-merge merged it. A reading older than the task's latest
    /// episode change is ignored. Whether anything was written.
    async fn record_ready_wait(&self, w: &ReadyWaitWrite<'_>) -> StoreResult<bool>;
    /// One task's wait episodes, oldest first.
    async fn task_delivery_waits(&self, task: TaskId) -> StoreResult<Vec<DeliveryWait>>;
    /// The answered episodes that ended in `filter`'s window, oldest end first.
    async fn delivery_wait_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<WaitSample>>;

    // ---- task spans (see `store::task_spans`) ----

    /// One task's timeline spans, oldest start first (ties by id). The writers are the
    /// changes they record; this only reads.
    async fn task_spans(&self, task: TaskId) -> StoreResult<Vec<TaskSpan>>;
    /// Up to `q.limit` spans of `q.tasks` matching its filters, newest start first (ties by
    /// id, descending): a page of history, the next older one from its last span.
    async fn task_spans_page(&self, q: &SpanPage<'_>) -> StoreResult<Vec<TaskSpan>>;
    /// Rebuilds from history the spans of up to `limit` more tasks (oldest first, from the
    /// stored progress; tasks sharing the last one's `created_at` join the batch), each in
    /// its own transaction, and records the progress at `now`. Idempotent: a span is written
    /// once by its `ref`. Once every task was read it records that and does nothing more.
    async fn backfill_task_spans(
        &self,
        limit: u32,
        now: OffsetDateTime,
    ) -> StoreResult<SpanBackfill>;

    // ---- metrics (scrape-time gauges; see `store::metrics`) ----

    /// Grouped counts for `/metrics`: tasks by status, queued tasks, pending wakes, sessions
    /// with a heartbeat at or after `live_since`, handoffs by state (live, plus terminal
    /// ones changed within `HANDOFF_TERMINAL_WINDOW` before `now`) and open delegations by
    /// their status at `now` (`active`, `quiet`, `lost`).
    async fn metrics_counts(
        &self,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
    ) -> StoreResult<MetricsCounts>;
    /// The runtime pool's connection counts, the SQLite WAL file's size and, with
    /// `table_rows`, the row counts of `GROWING_TABLES` (see `DbStats`). Without `table_rows`
    /// it runs no query.
    async fn db_stats(&self, table_rows: bool) -> StoreResult<DbStats>;
    /// From now on, reports how long each pool checkout waited for a connection to
    /// `observer`, replacing any earlier one. Every handle on the same pool shares it.
    fn observe_pool_acquire(&self, observer: AcquireObserver);
    /// Forgets the identity rows (projects, agents, host aliases) a caching wrapper holds
    /// (`store::cache`), for a caller that found them stale (another process changed them);
    /// the database stores hold none.
    fn forget_identity(&self);

    // ---- archive (`axl move`, see `store::archive`) ----

    /// The applied migration versions and every table with its columns.
    async fn archive_schema(&self) -> StoreResult<archive::ArchiveSchema>;
    /// SQLite: writes a consistent, compacted copy of the whole database file to `dest`
    /// (`VACUUM INTO`), safe while the server writes. `dest` must not exist. On PostgreSQL
    /// `StoreError::Unsupported` ([`BACKUP_USE_PG_DUMP`]): back it up with `pg_dump`.
    async fn sqlite_backup_into(&self, dest: &std::path::Path) -> StoreResult<()>;
    /// Rows per exported table.
    async fn archive_counts(&self) -> StoreResult<std::collections::BTreeMap<String, u64>>;
    /// Writes one consistent snapshot to `sink`: its counts, then every exported row in
    /// dependency order, without loading a table into memory.
    async fn archive_export(&self, sink: &mut dyn archive::ArchiveSink) -> StoreResult<()>;
    /// Inserts every row `source` yields in one transaction with plain INSERTs, keeping ids,
    /// timestamps and seqs, then moves the identity and outbox counters past them. Any key
    /// conflict or bad row aborts the whole import (`StoreError::Archive`); a target holding
    /// rows is refused first when `plan.require_empty`. With `plan.merge` the target may hold
    /// rows: each archive row is matched on its natural key and remapped, seqs are shifted,
    /// and a dry run rolls back (`archive::merge`).
    async fn archive_import(
        &self,
        plan: &archive::ImportPlan,
        source: &mut dyn archive::ArchiveSource,
    ) -> StoreResult<archive::ImportOutcome>;

    // ---------------------------------------------------------------- delivery engine

    /// Queues `w.key`, deduped on the key. A new key inserts a queued row. An existing queued
    /// row: a `Nudge` sets `not_before = min(old, new)` and `reason = nudge`; a `Reconcile`
    /// changes nothing. An existing leased row: sets `requeue = true`, and `not_before` to the
    /// first request's since the claim (a later nudge lowers it): the finish requeues it then.
    /// Returns the row.
    async fn enqueue_engine_work(&self, w: &NewEngineWork<'_>) -> StoreResult<EngineWork>;
    /// One guarded statement: leases the row with the smallest `not_before` that is queued
    /// with `not_before <= now`, or leased with `lease_until < now`. Sets a new lease token and
    /// `lease_until = now + lease_for`. `None` when nothing is due.
    async fn claim_engine_work(
        &self,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<EngineWork>>;
    /// Ends a row leased under `lease_token`. `Done` without `requeue` deletes the row; `Done`
    /// with `requeue` queues it again (`requeue = false`, `attempts = 0`, errors cleared);
    /// `Retry` queues it with `attempts + 1`, the new `not_before` and the error columns,
    /// `requeue = false`. `false` when the row is not leased under that token.
    async fn finish_engine_work(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: WorkEnd<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// The queue row of `key`, if any.
    async fn engine_work(&self, key: &PrKey) -> StoreResult<Option<EngineWork>>;
    /// The earliest time `claim_engine_work` can return a row: the smallest `not_before` of a
    /// queued row or `lease_until` of a leased one. `None` when the queue is empty.
    async fn next_engine_work_due(&self) -> StoreResult<Option<OffsetDateTime>>;
    /// Upserts the one snapshot row per PR, only when `s.taken_at` is at least the stored
    /// `taken_at` (`ON CONFLICT … DO UPDATE … WHERE`), bumping `revision` on an update.
    /// Whether it wrote.
    async fn upsert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool>;
    /// Inserts the snapshot row of `s.key` only when there is none (`ON CONFLICT DO
    /// NOTHING`): a first read never writes over a row another writer stored meanwhile.
    /// Whether it wrote.
    async fn insert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool>;
    /// Replaces the snapshot row of `s.key` only while its `revision` is still
    /// `expected_revision`, and bumps it: a compare-and-swap, so of two writers that read the
    /// same revision exactly one wins. Writes every column as given (`s.taken_at` included,
    /// which a patch keeps at the last full read's). Never inserts. Whether it wrote.
    async fn replace_pr_snapshot(
        &self,
        s: &SnapshotWrite<'_>,
        expected_revision: i64,
    ) -> StoreResult<bool>;
    /// Writes snapshot `s` as `insert_pr_snapshot` does (`expected_revision` `None`) or as
    /// `replace_pr_snapshot` does (`Some`), and in the same transaction records `merge` as
    /// `record_delivery_merge` does, only when the write won: a lost write records nothing,
    /// and a failure stores neither. Whether it wrote.
    async fn write_pr_snapshot_merge(
        &self,
        s: &SnapshotWrite<'_>,
        expected_revision: Option<i64>,
        merge: Option<&DeliveryMergeWrite<'_>>,
    ) -> StoreResult<bool>;
    // ---- patch drift (see `store::patch_drift`) ----

    /// Adds each write's counts to its (day, field, event) row, creating it at zero first.
    async fn record_patch_drift(&self, rows: &[PatchDriftWrite<'_>]) -> StoreResult<()>;
    /// The rows of `since` and later, by day, field and event.
    async fn patch_drift(&self, since: time::Date) -> StoreResult<Vec<PatchDriftRow>>;
    /// Deletes the rows of days before `before`; how many.
    async fn prune_patch_drift(&self, before: time::Date) -> StoreResult<u64>;
    /// The stored snapshot of `key`, if any.
    async fn pr_snapshot(&self, key: &PrKey) -> StoreResult<Option<StoredSnapshot>>;
    /// The stored snapshots of `keys` in one read: the same rows as `pr_snapshot` for each
    /// key, keys with none omitted.
    async fn pr_snapshots(&self, keys: &[PrKey]) -> StoreResult<Vec<StoredSnapshot>>;
    /// Every stored snapshot of one repo, by number.
    async fn repo_pr_snapshots(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<StoredSnapshot>>;
    /// Marks `key` gone (a read started at `at` found no such PR), replacing an older mark,
    /// unless a stored snapshot of it was read at or after `at` (its `read_started_at`, else
    /// `taken_at`: a read as new found it). One guarded statement.
    async fn mark_pr_gone(&self, key: &PrKey, at: OffsetDateTime) -> StoreResult<()>;
    /// Clears every gone mark in one repo that a stored snapshot of the PR is at least as
    /// new as (its read start, `read_started_at` else `taken_at`, `>= gone_at`: a read
    /// found it again), in one statement; how many.
    /// Run after storing reads, it also clears a mark an older read wrote meanwhile.
    async fn clear_found_prs(&self, forge: &str, host: &str, repo_path: &str) -> StoreResult<u64>;
    /// The PRs of one repo marked gone, by number, with when a read last found each gone.
    async fn repo_prs_gone(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<(i64, OffsetDateTime)>>;
    /// The stored snapshots of the open PRs in one repo whose `side` branch (head or base)
    /// is `branch`, linked to a task or not, highest number first. By `Head`, only PRs
    /// whose head is in this repository (`change.cross_repository` is `false`: a fork's
    /// branch of the same name is another branch, and a snapshot that does not say is left
    /// out until it is read again); by `Base`, any. A snapshot taken before
    /// the newest complete repository read (`engine_observations`: repo-level, `ok`, not
    /// truncated) started is left out: that read did not list the PR, so it is no longer
    /// open. What a stacked PR whose base PR is linked to no task finds that base (`Head`)
    /// and its other children (`Base`) by.
    async fn open_snapshots_by_branch(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
        branch: &str,
        side: BranchSide,
    ) -> StoreResult<Vec<StoredSnapshot>>;
    /// Deletes up to `batch` `engine_actions` rows with `last_seen_at < before`, up to
    /// `batch` `pr_snapshots` rows with `taken_at < before` (a PR still in flight is re-read
    /// every reconcile, so only gone or closed PRs age out), up to `batch`
    /// `engine_shadow_diffs` rows with `last_seen_at < before`, and up to `batch`
    /// `engine_observations` rows with `finished_at < before`.
    async fn prune_engine_log(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<EnginePruned>;
    /// Records one decision in one write transaction: when the newest row of (PR, head, rule, task)
    /// holds the same decision, action kind, idempotency key, reason, mode, outcome, error
    /// class and credential, it only moves `last_seen_at` to `now` and adds one to
    /// `seen_count`; otherwise a new row goes in. Returns the row as stored.
    async fn record_engine_action(&self, w: &EngineActionWrite<'_>) -> StoreResult<EngineAction>;
    /// Whether a row with `idempotency_key` has outcome `done`.
    async fn engine_action_done(&self, idempotency_key: &str) -> StoreResult<bool>;
    /// Rows matching `f`, newest `last_seen_at` first, at most `f.row_limit()`.
    async fn list_engine_actions(&self, f: &EngineActionFilter) -> StoreResult<Vec<EngineAction>>;
    /// Exact counts by structured dequeue reason, for removal actions first seen at or after
    /// `since`. `None` represents a missing or non-string reason.
    async fn engine_dequeue_removal_counts_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<EngineDequeueReasonCount>>;
    /// Linked task PR heads with at least two distinct dequeue events first seen at or after
    /// `since`, limited to each PR's currently stored head (a newer push resets the count).
    async fn repeated_dequeues_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<RepeatedDequeue>>;
    /// The newest row per (PR, rule) of `task`, ordered by forge, host, repo, number and rule.
    async fn latest_engine_actions_for_task(
        &self,
        task: uuid::Uuid,
    ) -> StoreResult<Vec<EngineAction>>;
    /// The newest row (by `last_seen_at`) of rule `rule` on each PR of `keys`, in one read
    /// (a page that shows several PRs' latest decision, such as the board's merge risk).
    async fn latest_engine_actions_of_rule(
        &self,
        rule: &str,
        keys: &[PrKey],
    ) -> StoreResult<Vec<EngineAction>>;
    /// Stores a mark; `false` when (PR, head, rule) has one already (it is kept).
    async fn put_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool>;
    /// Writes all engine marks and queues their repository work in the same transaction.
    async fn put_engine_mark_and_enqueue(
        &self,
        marks: &[EngineMarkWrite<'_>],
        w: &NewEngineWork<'_>,
    ) -> StoreResult<()>;
    /// `put_engine_mark`, only while the PR holds fewer than `cap` round marks (head
    /// `round:<n>`, not a `:create` claim) of any of `rules`, checked in the same guarded
    /// write: two callers racing for the last of a shared round budget never both open one.
    async fn put_engine_mark_capped(
        &self,
        m: &EngineMarkWrite<'_>,
        rules: &[&str],
        cap: i64,
    ) -> StoreResult<bool>;
    /// Replaces the detail of the (PR, head, rule) mark, keeping its `created_at`; `false`
    /// when there is no such mark or it already holds that detail.
    async fn update_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool>;
    /// Sets the top-level members of `m.detail` (an object; null members are ignored) on the
    /// (PR, head, rule) mark in one guarded write, keeping its other members and its
    /// `created_at`; stores the members as a new mark when there is none. A change made
    /// meanwhile to another member is kept, never replaced by a stale copy.
    async fn merge_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<()>;
    /// Every mark of the PR, oldest first.
    async fn engine_marks(&self, key: &PrKey) -> StoreResult<Vec<EngineMark>>;
    /// `engine_marks` of every PR of `keys`, in one read (oldest first per PR).
    async fn engine_marks_of(&self, keys: &[PrKey]) -> StoreResult<Vec<EngineMark>>;
    /// The marks of rule `rule` on any of `keys`, in one read, oldest first (a page that
    /// shows several PRs, such as the task page's auto-merge pauses).
    async fn engine_marks_of_rule(
        &self,
        rule: &str,
        keys: &[PrKey],
    ) -> StoreResult<Vec<EngineMark>>;
    /// The marks of rule `rule` on any PR of one repo whose `detail.task` names a task that
    /// is not `done` or `cancelled`, oldest first: the live tasks those marks track (the
    /// unlinked-PR triage), wherever the PR is and whatever the task was renamed or moved to.
    async fn live_task_marks(
        &self,
        rule: &str,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<EngineMark>>;
    /// The PRs that still hold an open follow-up round (a `pr_followup:<kind>` mark at head
    /// `round:<n>`, not a `:create` claim, without `closed: true`) although their task's PR
    /// row is merged or closed, with that task: what the leader's follow-up sweep settles
    /// (`DeliveryService::sweep_ended_followups`). One row per PR.
    async fn ended_followup_prs(&self) -> StoreResult<Vec<(TaskId, PrKey)>>;
    /// Claims `c.send_key` in one guarded write (see `SendClaim`): a new key, a failed one
    /// whose retry is due (under `max_attempts`), or a `sending` one whose lease ran out is
    /// taken (`attempts` + 1, a fresh lease); anything else reports why not.
    async fn claim_engine_send(&self, c: &EngineSendClaim<'_>) -> StoreResult<SendClaim>;
    /// Ends attempt `f.attempt` of a send: only while it is still `sending` at that attempt.
    async fn finish_engine_send(&self, f: &EngineSendFinish<'_>) -> StoreResult<bool>;
    /// Records a send as `sent` by the old poller (`backfilled`) unless the key has a row.
    async fn seed_engine_send(&self, s: &EngineSendSeed<'_>) -> StoreResult<bool>;
    /// The ledger row of `send_key`, if any.
    async fn engine_send(&self, send_key: &str) -> StoreResult<Option<EngineSend>>;
    /// Writes the comparison of (PR, head, rule): a write with the same verdict and both
    /// reasons moves `last_seen_at` and adds one to `seen_count`; a changed one replaces the
    /// verdict, decision, reasons and action id and starts `seen_count` at 1 again.
    async fn upsert_shadow_diff(&self, d: &ShadowDiffWrite<'_>) -> StoreResult<ShadowDiff>;
    /// Diffs matching `f`, newest `last_seen_at` first, at most `f.row_limit()`.
    async fn list_shadow_diffs(&self, f: &ShadowDiffFilter) -> StoreResult<Vec<ShadowDiff>>;
    /// Logs one finished work item with id `o.id` (the claim's lease token); a second write
    /// of the same id keeps the first row. `error` is cut to `OBSERVATION_ERROR_MAX` chars.
    async fn record_engine_observation(&self, o: &NewEngineObservation<'_>) -> StoreResult<()>;
    /// `finish_engine_work`, and when it applies (the lease was still `lease_token`'s),
    /// `log` written in the same transaction: a finish and its observe-log row commit
    /// together or not at all.
    async fn finish_engine_work_logged(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: WorkEnd<'_>,
        now: OffsetDateTime,
        log: &NewEngineObservation<'_>,
    ) -> StoreResult<bool>;
    /// The newest observation (by `finished_at`, then `id`) of each repo-level item
    /// (`number = REPO_WORK`) per (forge, host, repo_path), ordered by `repo_path`.
    async fn latest_engine_observations(&self) -> StoreResult<Vec<EngineObservation>>;
    /// Records that the engine ran a reconcile pass at `at`: one row per scope (the
    /// `rollup_state` row `ENGINE_PASS`), so every replica's Health tab sees the leader's
    /// engine, not only the process that runs it.
    async fn record_engine_pass(&self, pass: &EnginePass) -> StoreResult<()>;
    /// The last reconcile pass an engine recorded, if one ever did.
    async fn last_engine_pass(&self) -> StoreResult<Option<EnginePass>>;
    /// Observations with `finished_at >= since` by (outcome, error class), most first, then
    /// by outcome and error class.
    async fn engine_observation_tally(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<ObservationTally>>;
    /// Queue rows, leased first, then by `not_before`, `repo_path`, `number`; at most
    /// `limit` (capped at `ENGINE_WORK_LIST_MAX`).
    async fn list_engine_work(&self, limit: u32) -> StoreResult<Vec<EngineWork>>;
    /// Snapshot counts per (forge, host, repo_path), `open` counting `state = 'open'`,
    /// ordered by `repo_path`.
    async fn engine_snapshot_counts(&self) -> StoreResult<Vec<RepoSnapshotCount>>;

    // ---- forge accounts and credentials (`store::forge`) ----

    /// One transaction: the current (active or invalid) row of `(forge, host, kind,
    /// purpose)` becomes revoked with its sealed value wiped, then `c` goes in as active.
    async fn put_forge_credential(
        &self,
        c: &NewForgeCredential<'_>,
    ) -> StoreResult<ForgeCredentialInfo>;
    /// The current (active or invalid) row of the slot, with its sealed value. For the code
    /// that opens it only: no API returns it.
    async fn forge_credential_sealed(
        &self,
        forge: &str,
        host: &str,
        kind: ForgeCredentialKind,
        purpose: CredentialPurpose,
    ) -> StoreResult<Option<SealedForgeCredential>>;
    /// Every current (non-revoked) row, ordered by forge, host, kind and purpose. No secret.
    async fn list_forge_credentials(&self) -> StoreResult<Vec<ForgeCredentialInfo>>;
    /// Sets the status (and reason) of a row that is not revoked; `Revoked` also wipes its
    /// sealed value. `false` when the row is revoked already or unknown.
    async fn set_forge_credential_status(
        &self,
        id: uuid::Uuid,
        status: ForgeCredentialStatus,
        reason: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Records a use: `last_used_at = now` (callers throttle it). A revoked or unknown row is
    /// left alone.
    async fn touch_forge_credential(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<()>;
    /// Inserts the account, or updates every column of the existing `(forge, host,
    /// external_id)` row except its id, binding, `bound_at` and `created_at` (the first
    /// binding is kept). `refreshed_at = updated_at = now`.
    async fn upsert_forge_account(&self, a: &ForgeAccountWrite<'_>) -> StoreResult<ForgeAccount>;
    /// Every account on `(forge, host)`, ordered by external id.
    async fn list_forge_accounts(&self, forge: &str, host: &str) -> StoreResult<Vec<ForgeAccount>>;
    /// Sets an account's status. `false` when there is no such account.
    async fn set_forge_account_status(
        &self,
        forge: &str,
        host: &str,
        external_id: &str,
        status: AccountStatus,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;

    // ---- forge webhooks (`store::webhooks`) ----
    /// Claims a webhook delivery id in this scope as `processing` (one statement): a new id,
    /// or one whose `processing` claim is older than `WEBHOOK_CLAIM_STALE` before `now` (its
    /// worker died), is claimed (`true`); a `done` id, or a fresh `processing` claim, is a
    /// duplicate (`false`).
    async fn claim_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Marks a claimed delivery id `done`: its work is queued, so a redelivery is a duplicate
    /// from now on.
    async fn finish_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// Queues a verified delivery on its claim row (one statement): a new id, or an id whose
    /// legacy claim (no body) is `processing` and older than `WEBHOOK_CLAIM_STALE`, is queued
    /// (`true`), claimable at once; a queued or `done` id is a duplicate (`false`).
    async fn enqueue_webhook_delivery(&self, w: &WebhookEnqueue<'_>) -> StoreResult<bool>;
    /// Claims up to `limit` queued deliveries whose lease is unset or over at `now`, oldest
    /// first: each gets `lease_until = now + WEBHOOK_LEASE`, `claimed_at = now` and one more
    /// attempt. Concurrent claimers never get the same row.
    async fn claim_webhook_deliveries(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<QueuedWebhook>>;
    /// Extends a claimed delivery's lease to `now + WEBHOOK_LEASE` (one statement), fenced on
    /// `attempts` (the claim's): `false` when it is no longer that claim, no longer queued, or
    /// its lease is already over at `now` (a lapsed lease is never revived).
    async fn renew_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Settles a claimed delivery, fenced on `attempts` (the claim's): `false` when it is no
    /// longer that claim (another worker took it after the lease) or no longer queued.
    async fn settle_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        settle: &WebhookSettle,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;

    async fn put_config_snapshot(
        &self,
        snapshot: &ConfigSnapshotWrite,
    ) -> StoreResult<ConfigSnapshot>;
    async fn put_config_blob(&self, blob: &ConfigBlobWrite) -> StoreResult<()>;
    /// In one transaction: stores `snapshot`, links its blob as its file, marks every open
    /// pending change whose subject starts with `supersede` superseded (by `axle`, at the
    /// snapshot's time), and opens `changes`. So a snapshot is never live without the
    /// changes it asks for. An `applied` snapshot is written only while the live one of its
    /// (project, path) is still `replaces` (`None`: none is live); otherwise nothing is
    /// written and `None` is returned: read the live snapshots again and recompute. With a
    /// `fence` (a config sync's lease token, `claim_config_sync`), the same transaction first
    /// checks that the binding still holds that lease, and writes nothing otherwise:
    /// `StoreError::NotFound(LEASE_LOST)`, which is final (do not retry).
    async fn apply_config_snapshot(
        &self,
        snapshot: &ConfigSnapshotWrite,
        replaces: Option<uuid::Uuid>,
        supersede: Option<&str>,
        changes: &[PendingChangeWrite],
        fence: Option<&str>,
    ) -> StoreResult<Option<ConfigSnapshot>>;
    /// The newest `applied` snapshot of each (project, path): the config file layers in
    /// force. A refused snapshot never displaces one.
    async fn live_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>>;
    /// Every `open` pending change, oldest first.
    async fn open_pending_changes(&self) -> StoreResult<Vec<PendingChange>>;
    /// In one transaction: marks the open pending change `id` approved (by `actor`, at the
    /// snapshot's time) and stores `snapshot` (`applied`: the live one of its (project, path)
    /// with the change in it), only while that live one is still `replaces`. `false`: the
    /// live snapshot changed and nothing was written; read again. `NotFound`: the change is
    /// not open (decided or superseded).
    async fn approve_pending_change(
        &self,
        id: uuid::Uuid,
        actor: &str,
        snapshot: &ConfigSnapshotWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<bool>;
    /// The newest config-file snapshot of each (project, path), applied or refused, where it
    /// is refused: a file error while the last applied snapshot stays in force.
    async fn refused_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>>;
    async fn put_snapshot_file(&self, file: &SnapshotFileWrite) -> StoreResult<()>;
    async fn create_pending_change(
        &self,
        change: &PendingChangeWrite,
    ) -> StoreResult<PendingChange>;
    /// In one transaction, only while the source `replace.source_id` still exists at
    /// `replace.expect_rev`: supersedes (by `axle`, at `change.created_at`) every open change
    /// of `change.kind` whose subject starts with `replace.prefix` and is not
    /// `change.subject`, then creates `change` unless an open change of that kind and subject
    /// exists (that one is returned). `None`: the source moved or is gone and nothing was
    /// written.
    async fn replace_pending_change(
        &self,
        change: &PendingChangeWrite,
        replace: &PendingChangeReplace,
    ) -> StoreResult<Option<PendingChange>>;
    async fn find_pending_change(
        &self,
        kind: &str,
        subject: &str,
    ) -> StoreResult<Option<PendingChange>>;
    async fn decide_pending_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
    ) -> StoreResult<PendingChange>;
    async fn approve_extension_config_change(
        &self,
        review: &ExtensionConfigReviewWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<()>;
    async fn approve_registry_config_change(
        &self,
        review: &RegistryConfigReviewWrite,
    ) -> StoreResult<()>;
    async fn put_extension_registry(
        &self,
        registry: &ExtensionRegistryWrite,
    ) -> StoreResult<ExtensionRegistry>;
    /// This scope's extension registries, every state, oldest first.
    async fn list_extension_registries(&self) -> StoreResult<Vec<ExtensionRegistry>>;
    /// The newest `valid` snapshot read for `source_id` (a registry's or source's id) at
    /// `commit_sha`.
    async fn latest_config_snapshot(
        &self,
        source_id: uuid::Uuid,
        commit_sha: &str,
    ) -> StoreResult<Option<ConfigSnapshot>>;
    /// The newest `valid` read of registry `source_id`, at any commit, whose entries hold one
    /// with this `name`, `version` and `checksum`: where an approved entry is found after a
    /// refresh changed or dropped it.
    async fn registry_entry_read(
        &self,
        source_id: uuid::Uuid,
        name: &str,
        version: &str,
        checksum: &str,
    ) -> StoreResult<Option<ConfigSnapshot>>;
    /// Publishes one read of a registry index atomically (`RegistryReadWrite`).
    async fn publish_registry_read(
        &self,
        read: &RegistryReadWrite,
    ) -> StoreResult<RegistryReadOutcome>;
    /// Sets a registry's commit, its state, or both (`None` keeps the value), unless it is
    /// `removed`. A refresh moves only the commit and a disable only the state, so neither
    /// undoes the other when they race. `None`: unknown or removed.
    async fn update_extension_registry(
        &self,
        id: uuid::Uuid,
        commit_sha: Option<&str>,
        state: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<ExtensionRegistry>>;
    /// Replaces a registry's signing secret, sealed by the caller (`AXL_SECRET_KEY`), unless
    /// it is `removed`. Whether a registry was updated.
    async fn set_registry_secret(
        &self,
        id: uuid::Uuid,
        sealed: &[u8],
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// A registry's sealed signing secret; `None`: none set, or no such registry.
    async fn registry_secret(&self, id: uuid::Uuid) -> StoreResult<Option<Vec<u8>>>;
    /// Binds the scope's workspace config repo, or changes the binding, and releases its
    /// sync lease. A new repo or branch starts its sync state afresh; the same one keeps it.
    async fn put_config_binding(&self, binding: &ConfigBindingWrite) -> StoreResult<ConfigBinding>;
    /// The scope's workspace config repo, if one is bound.
    async fn get_config_binding(&self) -> StoreResult<Option<ConfigBinding>>;
    /// A push of `commit` to `branch` of `repo` (`owner/repo`, any case): when it is the
    /// bound repo and branch, `commit` becomes the pending commit. Whether it was.
    async fn queue_config_sync(
        &self,
        repo: &str,
        branch: &str,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Takes the binding's sync lease as `token` until `until` when no other sync holds it
    /// (its lease is unset or ended by `now`): the binding as claimed, else `None` (none
    /// bound, or busy). `finish_config_sync` and a re-bind release it.
    async fn claim_config_sync(
        &self,
        token: &str,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Option<ConfigBinding>>;
    /// Records the sync holding lease `token`: `synced` (when it read a commit, which also
    /// stamps `synced_at`, so a failed read is retried on the next pass) and `error` (`None`
    /// clears it), and releases the lease. The pending commit is cleared only while
    /// it is still `seen`, so a push that lands during the sync stays queued. `false`: the
    /// lease was lost (expired and taken, or a re-bind), and nothing was written.
    async fn finish_config_sync(
        &self,
        token: &str,
        seen: Option<&str>,
        synced: Option<&str>,
        error: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// A push of `commit` to the default branch of `project`'s repo: its config sync row
    /// (`PROJECT_CONFIG_SYNC`) is due now, with `commit` as its pending push.
    async fn queue_project_config_sync(
        &self,
        project: ProjectId,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// Adds a config sync row, due now, for each of `projects` that has none, then leases up
    /// to `limit` due rows until `until` (attempts counted, as `claim_effects` does). A row is
    /// due at its `next_attempt_at`, or once its last good read (`updated_at`, no error since)
    /// is at or before `stale_before`, so a shorter interval applies to rows scheduled under
    /// a longer one. A lease token is the `fence` of the project's `apply_config_snapshot`.
    async fn claim_project_config_syncs(
        &self,
        projects: &[ProjectId],
        limit: u32,
        stale_before: OffsetDateTime,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<QueuedEffect>>;
    /// Releases a claimed project config sync and schedules its next read
    /// (`ProjectConfigSyncFinish`). `false`: the lease was lost and nothing was written.
    async fn finish_project_config_sync(
        &self,
        finish: &ProjectConfigSyncFinish,
    ) -> StoreResult<bool>;
    /// The most recent project config repository read failure, if any.
    async fn project_config_sync_error(&self, project: ProjectId) -> StoreResult<Option<String>>;
    /// In one transaction, only while the source still serves `poll.expect_rev`: the seen
    /// commit, `apply`, and `change` (superseding every open change of its kind and subject).
    /// `false`: the source moved or is gone and nothing was written.
    async fn record_source_poll(&self, poll: &SourcePollWrite) -> StoreResult<bool>;
    /// In one transaction: decides the open change `id` as `state` (by `actor`) and applies
    /// `apply`. `NotFound`: the change is not open. `false`: the source no longer serves
    /// `apply.expect` and nothing was written.
    async fn decide_source_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
        apply: Option<&SourceMove>,
    ) -> StoreResult<bool>;
    async fn put_source(&self, source: &AgentSourceWrite) -> StoreResult<AgentSource>;
    /// `put_source` of an existing row (by id), only while it still serves `expect_rev` under
    /// `expect_policy`; it never inserts. `Conflict`: the row moved, changed policy or is gone,
    /// and nothing was written.
    async fn put_source_guarded(
        &self,
        source: &AgentSourceWrite,
        expect_rev: &str,
        expect_policy: &str,
    ) -> StoreResult<AgentSource>;
    async fn list_sources(&self) -> StoreResult<Vec<AgentSource>>;
    async fn remove_source(&self, id: uuid::Uuid) -> StoreResult<()>;
    /// Records what GitHub reported at an add or refresh: the licence, and how many commits
    /// the ref is ahead of a served commit (`(count, commit)`).
    async fn set_source_facts(
        &self,
        id: uuid::Uuid,
        license: Option<&str>,
        behind: Option<(i64, &str)>,
    ) -> StoreResult<()>;
    /// Sets a source's `auto_install`; only a workspace source (`applies_to = "all"`) takes
    /// it on. `false` when no such source, or the source is not a workspace one.
    async fn set_source_auto_install(&self, id: uuid::Uuid, on: bool) -> StoreResult<bool>;
    /// Replaces a source's `applies_to` (no merge, unlike `put_source`), and turns
    /// `auto_install` off unless the new value is `"all"`. `false` when no such source.
    async fn set_source_applies_to(
        &self,
        id: uuid::Uuid,
        applies_to: &serde_json::Value,
    ) -> StoreResult<bool>;
    /// Turns `target` (a source's repo or a skill's name, by `kind`) off for `project`
    /// (`disabled`), or back on; either is idempotent.
    async fn set_source_disable(
        &self,
        project: uuid::Uuid,
        kind: &str,
        target: &str,
        disabled: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()>;
    /// What `project` has turned off, by kind then target.
    async fn source_disables(&self, project: uuid::Uuid) -> StoreResult<Vec<SourceDisable>>;
    /// Replace one machine's plugin install rows for a project and its global rows.
    async fn replace_plugin_installs(&self, report: &PluginInstallReport) -> StoreResult<()>;
    async fn list_plugin_installs(&self) -> StoreResult<Vec<PluginInstall>>;
    /// Record one machine's answer about a plugin, replacing its earlier answer for the same
    /// host, harness, project (or none) and plugin.
    async fn put_plugin_answer(&self, answer: &PluginAnswer) -> StoreResult<()>;
    /// One machine's answers, for every project, newest first.
    async fn plugin_answers(&self, host: &str, harness: &str) -> StoreResult<Vec<PluginAnswer>>;
    /// Every machine's answers, by host, harness, repo and plugin.
    async fn list_plugin_answers(&self) -> StoreResult<Vec<PluginAnswer>>;
    /// Forget one answer ("Ask again"); `false` when there was none.
    async fn delete_plugin_answer(&self, key: &PluginAnswerKey) -> StoreResult<bool>;
    async fn put_extension_approval(&self, approval: &ExtensionApprovalWrite) -> StoreResult<()>;
    async fn extension_approvals(
        &self,
        project_id: uuid::Uuid,
    ) -> StoreResult<Vec<ExtensionApproval>>;
    /// This scope's approvals of every project and state.
    async fn all_extension_approvals(&self) -> StoreResult<Vec<ExtensionApproval>>;
    /// This scope's event-sink delivery rows.
    async fn event_sinks(&self) -> StoreResult<Vec<EventSink>>;
    /// Creates the sink's row (`EventSinkClaim::start_after`) when it has none, then takes its lease when no
    /// other holder has it (unset or ended by `now`) and its next attempt is due. The sink
    /// as claimed; `None`: busy or not due.
    async fn claim_event_sink(&self, claim: &EventSinkClaim) -> StoreResult<Option<EventSink>>;
    /// Writes one pass's outcome and frees the lease, with `stop` and `audit` in the same
    /// transaction. `false`: `holder` no longer holds the lease, and nothing was written.
    async fn settle_event_sink(&self, settle: &EventSinkSettle) -> StoreResult<bool>;
    /// Pins an `enabled` approval of exactly `key` to `tools_hash` when it has no pin yet, or
    /// sets it `stopped` when its pin differs. The approval's state after the update;
    /// `None`: no such enabled approval (switched off, re-approved or never approved).
    async fn pin_extension_tools(
        &self,
        key: &ExtensionKey,
        tools_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>>;
    async fn append_extension_audit(&self, audit: &ExtensionAuditWrite) -> StoreResult<()>;
    async fn extension_audit(&self, limit: u32) -> StoreResult<Vec<ExtensionAudit>>;
    /// Counts one delivery in its (forge, host, source, UTC day of `now`) bucket: the
    /// outcome's counter goes up by one; a verified outcome sets `last_ok_at` and
    /// `last_event`, a failure sets `last_failure_at` and `last_failure_reason`.
    async fn record_webhook(&self, r: &WebhookRecord<'_>) -> StoreResult<()>;
    /// Adds each of `rows` (bucket changes, `WebhookHealthRow::of` folded with `absorb`) to
    /// its bucket in one transaction: the counters add; `last_ok_at` (with `last_event`),
    /// `last_failure_at` (with `last_failure_reason`) and `updated_at` move only forward, so
    /// batches may land in any order. All of them or none.
    async fn add_webhook_health(&self, rows: &[WebhookHealthRow]) -> StoreResult<()>;
    /// The buckets of `forge` from `since` on, by host, source and day.
    async fn webhook_health(
        &self,
        forge: &str,
        since: time::Date,
    ) -> StoreResult<Vec<WebhookHealthRow>>;
    /// Deletes up to `batch` delivery ids received before `before` and up to `batch` buckets
    /// of days before `before`'s UTC day; how many rows went.
    /// A queued delivery (`processing` with a body) is never pruned: its work is pending.
    async fn prune_webhook_log(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64>;
}

/// Connects to the configured backend and runs its migrations.
/// Owns the database and hands out `Store` handles, each bound to one scope.
#[async_trait]
pub trait Storage: Send + Sync {
    /// A `Store` whose every operation runs in `scope`. `None` if it does not exist or is
    /// not active.
    async fn scope(&self, scope: ScopeId) -> StoreResult<Option<Arc<dyn Store>>>;
    async fn scope_by_name(&self, name: &str) -> StoreResult<Option<ScopeInfo>>;
    /// Adds an active scope. Refused with `StoreError::SingleScope` on SQLite and with
    /// `StoreError::IsolationBypassed` under a PostgreSQL role that bypasses row-level
    /// security.
    async fn create_scope(&self, name: &str, now: OffsetDateTime) -> StoreResult<ScopeInfo>;
    /// Keyset-paged, ordered by id: at most `limit` scopes whose id is after `after`.
    async fn list_scopes(&self, after: Option<ScopeId>, limit: u32) -> StoreResult<Vec<ScopeInfo>>;
    /// The scope of a token, enrollment or hook key: the only lookup across scopes.
    async fn scope_of_key(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<Option<ScopeId>>;
    /// Whether the PostgreSQL runtime role bypasses row-level security; always `Enforced` on
    /// SQLite.
    async fn isolation(&self) -> StoreResult<Isolation>;
    /// Sets `state = 'disabled'` and `disabled_at = now`. From then on `scope` and
    /// `scope_of_key` answer `None`, `Store::token_scopes` omits it, and `Store::check_token`
    /// refuses in it, so a handle taken before stops authenticating too. Keys, grants,
    /// tokens and rows stay, so it is reversible (`enable_scope`). `DefaultScope` for the
    /// `default` scope, which `open_storage` binds (so it is never purged either; on SQLite,
    /// which holds only it, always); `LastActiveScope` for the last active scope;
    /// `NotFound("scope")` for an unknown id; a no-op when already disabled.
    async fn disable_scope(&self, scope: ScopeId, now: OffsetDateTime) -> StoreResult<()>;
    /// Back to `active` with `disabled_at` cleared; a no-op when active; `NotFound("scope")`
    /// for an unknown id.
    async fn enable_scope(&self, scope: ScopeId) -> StoreResult<()>;
    /// A handle on a disabled scope, for a final `archive_export` before purging it; `None`
    /// when the scope is active or missing.
    async fn disabled_scope(&self, scope: ScopeId) -> StoreResult<Option<Arc<dyn Store>>>;
    /// Deletes up to `batch` rows of a disabled scope in one short transaction, children
    /// before parents (`PURGE_ORDER`, self-references nulled first). The call that finds
    /// every scoped table empty also removes the scope's `scope_keys` and `token_grants`,
    /// revokes the tokens it leaves with no grant, re-points the `scope_keys` row of a
    /// token still granted elsewhere to its oldest other grant (an active one first), and
    /// deletes the `scopes` row: `done`. Call it until `done`. A missing scope is `done`
    /// (idempotent); `ScopeActive` for an active scope. Stop the scope's loops first: a write
    /// that commits after the final call keeps the deleted scope's id.
    async fn purge_scope(
        &self,
        scope: ScopeId,
        batch: u32,
        now: OffsetDateTime,
    ) -> StoreResult<PurgeProgress>;
}

/// Connects to `backend`, runs migrations and returns its storage.
///
/// `StoreError::IsolationBypassed` when the PostgreSQL runtime role bypasses row-level
/// security and the database holds more than one scope, disabled ones included (with one,
/// it is served; the caller warns, see `Storage::isolation`).
pub async fn open_storage(backend: &Backend) -> StoreResult<Arc<dyn Storage>> {
    open_storage_with_options(backend, DatabasePoolOptions::default()).await
}

/// Runtime database pool settings. An unset setting preserves SQLx's default; in-memory
/// SQLite always uses one connection so all operations share the same database.
#[derive(Debug, Clone, Copy)]
pub struct DatabasePoolOptions {
    pub max_connections: Option<u32>,
    pub min_connections: Option<u32>,
    pub idle_timeout_secs: Option<u32>,
    pub sqlite_busy_timeout_secs: u32,
}

impl Default for DatabasePoolOptions {
    fn default() -> Self {
        Self {
            max_connections: None,
            min_connections: None,
            idle_timeout_secs: None,
            sqlite_busy_timeout_secs: 5,
        }
    }
}

impl DatabasePoolOptions {
    /// Applies the set sizes and idle timeout to a runtime pool of either backend.
    fn apply<DB: sqlx::Database>(
        &self,
        mut pool: sqlx::pool::PoolOptions<DB>,
    ) -> sqlx::pool::PoolOptions<DB> {
        if let Some(n) = self.max_connections {
            pool = pool.max_connections(n);
        }
        if let Some(n) = self.min_connections {
            pool = pool.min_connections(n);
        }
        if let Some(secs) = self.idle_timeout_secs {
            pool = pool.idle_timeout(std::time::Duration::from_secs(u64::from(secs)));
        }
        pool
    }
}

/// Connects to `backend` with runtime pool options, runs migrations and returns its storage.
/// The Postgres migration pool remains separate from the configured runtime pool.
pub async fn open_storage_with_options(
    backend: &Backend,
    options: DatabasePoolOptions,
) -> StoreResult<Arc<dyn Storage>> {
    let storage: Arc<dyn Storage> = match backend {
        Backend::Sqlite(url) => Arc::new(scopes::TableScopes::new(
            sqlite::SqliteStore::connect_with_options(url, options).await?,
        )),
        Backend::Postgres(urls) => Arc::new(scopes::TableScopes::new(
            postgres::PostgresStore::connect_with_options(urls, options).await?,
        )),
    };
    // Every scope counts, disabled ones too: a disabled scope keeps its rows, and a role
    // that bypasses row-level security would see them from the active one.
    if let Isolation::Bypassed { role } = storage.isolation().await?
        && storage.list_scopes(None, 2).await?.len() > 1
    {
        return Err(StoreError::IsolationBypassed { role });
    }
    Ok(storage)
}

/// Connects to `backend` and runs its pending migrations, nothing else: `axl migrate` (the
/// chart's init container), which must succeed whatever scopes the database holds.
pub async fn run_migrations(backend: &Backend) -> StoreResult<()> {
    match backend {
        Backend::Sqlite(url) => drop(sqlite::SqliteStore::connect(url).await?),
        Backend::Postgres(urls) => drop(postgres::PostgresStore::connect(urls).await?),
    }
    Ok(())
}

/// The store of the database's only scope. `StoreError::SeveralScopes` when it holds more.
pub async fn open_store(backend: &Backend) -> StoreResult<Arc<dyn Store>> {
    only_store(open_storage(backend).await?.as_ref()).await
}

/// The store of `storage`'s only scope. `StoreError::SeveralScopes` when it holds more.
pub async fn only_store(storage: &dyn Storage) -> StoreResult<Arc<dyn Store>> {
    let scopes = storage.list_scopes(None, 2).await?;
    match scopes.as_slice() {
        [only] => storage
            .scope(only.id)
            .await?
            .ok_or(StoreError::NotFound("scope")),
        [] => Err(StoreError::NotFound("scope")),
        _ => Err(StoreError::SeveralScopes),
    }
}
