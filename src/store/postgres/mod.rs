//! `Store` on Postgres (native `uuid` and `timestamptz`).
//!
//! `impl Store` below only delegates: each method lives with its area in `<area>.rs` as an
//! inherent method of the same name, and helpers more than one area uses are in `common.rs`.

use async_trait::async_trait;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::scopes::DEFAULT_SCOPE_NAME;
use super::{
    AddProjectsRequest, AgentSource, AgentSourceWrite, AttemptQuery, CapabilityProfile, CiWrite,
    CiWritten, ClaimAttempt, ClaimRequest, Claimable, Claimant, CompleteRequest, Completed,
    ConfigBlobWrite, ConfigSnapshot, ConfigSnapshotWrite, ConversationItem, DeliveryHook,
    EditRequest, EffectClaim, EventSink, EventSinkClaim, EventSinkSettle, ExtensionApproval,
    ExtensionApprovalWrite, ExtensionAudit, ExtensionAuditWrite, ExtensionConfigReviewWrite,
    ExtensionRegistry, ExtensionRegistryWrite, InFlight, InboxFilter, InsertParentRequest,
    LinkOutcome, LinkPrRequest, LinkedTransition, MessageReceipt, MoveRequest, Moved,
    NewEnrollment, NewToken, OperatorTaskDispatch, OutboxCursor, OutboxRow, PackSetting,
    ParentInserted, PendingChange, PendingChangeWrite, PendingWakeEffect,
    PendingWakeEffectSettlement, PollOutcome, PrSnapshot, Priced, Pricer, PriorityOutcome,
    PriorityRequest, ProjectActivity, ProjectsAdded, PushWrite, RankWrite, Recipient,
    RegistryConfigReviewWrite, RelateRequest, Related, RepriceRow, RequestAdmission, RequestInsert,
    RequirementsOutcome, RequirementsRequest, Reservation, ReviewMarkWrite, ReviewWrite,
    ReviseTaskEstimateRequest, SignalInsert, SnapshotFileWrite, SourceDisable, StageMove,
    StageMoved, StagesApplied, Store, StoreResult, StoredUsage, TaskFilter, TaskInsert, TaskPush,
    TransitionRequest, Transitioned, UnblockRule, UsageBatch, UsageFilter, UsageGroup, UsageRow,
    UsageWritten, WorkspaceWrite,
};
use super::{AgentMatch, ForgeRepoSync, ForgeRepoSyncOutcome, OptionSearch, TaskMatch};
use super::{ClaimReceiver, Cover, ReceiverClaim, ReceiverLease};
use super::{
    DeliveryMerge, DeliveryMergeFilter, DeliveryMergeHunkRange, DeliveryMergeWrite, MergeOutcome,
};
use super::{
    DeliveryWait, DeliveryWaitFilter, FlowSample, ReadyWaitWrite, SpanBackfill, TaskSpan,
    WaitSample,
};
use super::{DependencyNotice, NoticeKey, NoticeWoke};
use super::{LiveReservation, PathsDeclaration, PathsDeclared};
use super::{ProcessMetrics, ProcessMetricsFilter, SubtreeDone, SubtreeDoneRequest};
use crate::domain::{
    Actor, Adoption, Agent, AgentId, DeliverySignal, DeliveryVersion, DependUntil, Enrollment,
    EnrollmentId, GithubHealth, HealthState, Importance, InboxItem, Message, MessageId, Project,
    ProjectDelivery, ProjectId, ProjectWakeSettings, ScopeId, ScopeInfo, ServerSettings, Session,
    SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskLink, TaskPr, TaskStageRow, TokenId,
    TokenInfo, TurnState, UsageId, WakeAttempt, WakeChannel, Workspace,
};
use crate::settings::{SettingEvent, SettingScope, StoredSetting};
use scoped_pool::ScopedPool;

#[macro_use]
mod common;
mod admin_grants;
mod agents;
mod archive;
mod auth;
mod autonomy;
mod branch_hunks;
mod delegations;
mod delivery;
mod delivery_merges;
mod delivery_waits;
mod done_ack;
mod effects;
mod engine;
mod engine_sends;
mod events;
mod fleet;
mod forge;
mod github;
mod handoffs;
mod hosts;
mod knowledge;
pub(crate) mod leader;
mod limit_stops;
mod limits;
mod links;
mod locks;
mod messages;
mod metrics;
mod needs_you;
mod notices;
mod operator_dispatch;
mod options;
mod patch_drift;
mod process_metrics;
mod task_spans;
mod ui_sessions;
mod velocity;
/// The process-metrics statements, for the stats benches only.
#[doc(hidden)]
pub use process_metrics::QUERIES as PROCESS_METRICS_QUERIES;
/// The `/ui/metrics` statements the UI bench explains, for the benches only.
#[doc(hidden)]
pub mod metrics_sql {
    pub use super::delivery_merges::FOLLOWUP_DAYS;
    pub use super::delivery_merges::FOLLOWUP_DAYS_FOR_PROJECT;
    pub use super::process_metrics::GUARDRAIL_RULES;
    pub use super::velocity::{FEATURES, SPANS, VELOCITY_MERGES_FOR_PROJECT, WIP_SPANS};
}
mod ci_episodes;
mod plan_auto;
mod plugin_installs;
mod projects;
mod registry;
mod reservations;
mod review_jobs;
pub mod roles;
mod rollup;
mod scoped_pool;
mod scopes;
mod settings;
mod signals;
mod source_updates;
mod standing_jobs;
mod task_flow;
mod task_sources;
/// The every-project flakes read over the CI episodes, for the stats benches only.
#[doc(hidden)]
pub use ci_episodes::FLAKES_ALL as CI_EPISODE_FLAKES;
mod tasks;
mod untracked;
mod usage;
mod wake;
mod wake_queue;
mod webhooks;
mod workspace;

/// A `Store` bound to one scope. It reaches the database only through `ScopedPool`, whose
/// transactions carry that scope.
pub struct PostgresStore {
    db: ScopedPool,
}

impl PostgresStore {
    /// Connects to `urls.url`, runs migrations and binds the database's `default` scope.
    /// With `urls.migrate_url`, the migrations run on a short-lived pool of that (owner)
    /// role, which then grants the runtime role what it needs (`roles::grant_runtime`);
    /// otherwise the runtime role migrates.
    pub async fn connect(urls: &crate::config::PgUrls) -> StoreResult<Self> {
        Self::connect_with_options(urls, super::DatabasePoolOptions::default()).await
    }

    /// Connects with the configured runtime pool size. The separate migration pool retains
    /// its fixed size because it is short-lived and used only during startup.
    pub async fn connect_with_options(
        urls: &crate::config::PgUrls,
        options: super::DatabasePoolOptions,
    ) -> StoreResult<Self> {
        let runtime = pg_pool_options(&options).connect(&urls.url).await?;
        let Some(migrate_url) = &urls.migrate_url else {
            return Self::from_pool(runtime).await;
        };
        let migrate = PgPoolOptions::new()
            .max_connections(2)
            .connect(migrate_url)
            .await?;
        let migrated = Self::from_pools(&migrate, runtime).await;
        migrate.close().await;
        migrated
    }

    /// Wraps an existing pool (e.g. one with a test `search_path`), runs migrations on it and
    /// binds the database's `default` scope.
    pub async fn from_pool(pool: PgPool) -> StoreResult<Self> {
        migrate(&pool, None).await?;
        Self::bind_default(pool).await
    }

    /// Binds the `default` scope on `pool` without running or checking migrations or
    /// grants: only for a database already migrated and granted by construction, such as a
    /// copy of the test suite's template database. Servers use `connect` or `from_pools`.
    #[doc(hidden)]
    pub async fn from_migrated_pool(pool: PgPool) -> StoreResult<Self> {
        Self::bind_default(pool).await
    }

    /// Runs migrations on `migrate` (the schema owner), grants the role `runtime` connects as
    /// (`roles::grant_runtime`), and binds the `default` scope on `runtime`, which never
    /// migrates.
    pub async fn from_pools(migrate: &PgPool, runtime: PgPool) -> StoreResult<Self> {
        let role: String = sqlx::query_scalar("SELECT current_user::text")
            .fetch_one(&runtime)
            .await?;
        self::migrate(migrate, Some(&role)).await?;
        Self::bind_default(runtime).await
    }

    async fn bind_default(pool: PgPool) -> StoreResult<Self> {
        // The scope this store binds: the database's `default` scope (`scopes` has no
        // row-level security, so this runs before any scope is set).
        let scope: Option<Uuid> = sqlx::query_scalar("SELECT id FROM scopes WHERE name = $1")
            .bind(DEFAULT_SCOPE_NAME)
            .fetch_optional(&pool)
            .await?;
        let scope = scope.ok_or(super::StoreError::NotFound("scope"))?;
        Ok(Self {
            db: ScopedPool::new(pool, scope.into()),
        })
    }

    /// A handle on the same pool, bound to `scope`.
    pub(super) fn rebound(&self, scope: ScopeId) -> Self {
        Self {
            db: self.db.rebound(scope),
        }
    }
}

/// Runs the pending migrations on `pool`, with progress lines on standard error, then grants
/// `grant` the runtime role's rights (`roles::grant_runtime`), both under the migrator's
/// advisory lock taken without queueing (`migrate::lock_postgres`). A failed run closes its
/// connection rather than return it to the pool: the session would keep the lock.
async fn migrate(pool: &PgPool, grant: Option<&str>) -> StoreResult<()> {
    use super::migrate::{MigrationLock, lock_postgres, run_logged, to_stderr, unlock_postgres};
    let mut conn = pool.acquire().await?;
    let run = async {
        let id = lock_postgres(&mut conn, to_stderr).await?;
        run_logged(
            &super::migrate::POSTGRES,
            &mut *conn,
            MigrationLock::Held,
            to_stderr,
        )
        .await?;
        if let Some(role) = grant {
            roles::grant_runtime(&mut conn, role).await?;
        }
        unlock_postgres(&mut conn, id).await?;
        Ok::<(), super::StoreError>(())
    }
    .await;
    if run.is_err() {
        let _ = conn.close().await;
    }
    run
}

/// The runtime pool: JIT off on each connection, since Axle's small-row queries only pay
/// its compile time (docs/configuration.md, "Threads, pool and replicas").
fn pg_pool_options(options: &super::DatabasePoolOptions) -> PgPoolOptions {
    options
        .apply(PgPoolOptions::new())
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET SESSION jit = off").execute(conn).await?;
                Ok(())
            })
        })
}

#[async_trait]
impl Store for PostgresStore {
    async fn ping(&self) -> StoreResult<()> {
        PostgresStore::ping(self).await
    }

    fn scope_id(&self) -> ScopeId {
        self.db.scope_id()
    }

    async fn insert_token(
        &self,
        id: TokenId,
        label: &str,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::insert_token(self, id, label, hash, now).await
    }

    async fn check_token(&self, hash: &str, now: OffsetDateTime) -> StoreResult<Option<TokenId>> {
        PostgresStore::check_token(self, hash, now).await
    }

    async fn stamp_token_used(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        PostgresStore::stamp_token_used(self, id, now).await
    }

    async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        PostgresStore::revoke_token(self, id, now).await
    }

    async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>> {
        PostgresStore::list_tokens(self).await
    }

    async fn token_scopes(&self, token: TokenId) -> StoreResult<Vec<ScopeInfo>> {
        PostgresStore::token_scopes(self, token).await
    }

    async fn check_token_scopes(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<crate::store::VerifiedToken>> {
        PostgresStore::check_token_scopes(self, hash, now).await
    }

    async fn list_operator_tokens(&self) -> StoreResult<Vec<crate::store::OperatorToken>> {
        PostgresStore::list_operator_tokens(self).await
    }

    async fn listed_token_scopes(
        &self,
    ) -> StoreResult<std::collections::HashMap<TokenId, Vec<ScopeInfo>>> {
        PostgresStore::listed_token_scopes(self).await
    }

    async fn grant_token_scope(
        &self,
        token: TokenId,
        scope: ScopeId,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::grant_token_scope(self, token, scope, now).await
    }

    async fn revoke_token_scope(&self, token: TokenId, scope: ScopeId) -> StoreResult<bool> {
        PostgresStore::revoke_token_scope(self, token, scope).await
    }

    async fn insert_enrollment(&self, e: &NewEnrollment<'_>) -> StoreResult<()> {
        PostgresStore::insert_enrollment(self, e).await
    }

    async fn consume_code(
        &self,
        secret_hash: &str,
        host: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<Option<Enrollment>> {
        PostgresStore::consume_code(self, secret_hash, host, now, token).await
    }

    async fn device_by_user_code(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        PostgresStore::device_by_user_code(self, user_code_hash, now).await
    }

    async fn decide_device(
        &self,
        id: EnrollmentId,
        approve: bool,
        role: Option<crate::domain::OperatorRole>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        PostgresStore::decide_device(self, id, approve, role, now).await
    }

    async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        interval: time::Duration,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        PostgresStore::poll_device(self, secret_hash, now, interval, token).await
    }

    async fn cancel_enrollment(&self, id: EnrollmentId, now: OffsetDateTime) -> StoreResult<bool> {
        PostgresStore::cancel_enrollment(self, id, now).await
    }

    async fn list_pending_enrollments(&self, now: OffsetDateTime) -> StoreResult<Vec<Enrollment>> {
        PostgresStore::list_pending_enrollments(self, now).await
    }

    async fn insert_outbox(
        &self,
        kind: &str,
        project: Option<ProjectId>,
        payload: &serde_json::Value,
        now: OffsetDateTime,
    ) -> StoreResult<i64> {
        PostgresStore::insert_outbox(self, kind, project, payload, now).await
    }

    async fn outbox_high_watermark(&self) -> StoreResult<i64> {
        PostgresStore::outbox_high_watermark(self).await
    }

    async fn outbox_start_cursor(&self, lookback: i64) -> StoreResult<OutboxCursor> {
        PostgresStore::outbox_start_cursor(self, lookback).await
    }

    async fn relay_outbox_since(&self, after: i64, limit: u32) -> StoreResult<Vec<OutboxRow>> {
        PostgresStore::relay_outbox_since(self, after, limit).await
    }

    async fn outbox_listener(&self) -> StoreResult<Option<sqlx::postgres::PgListener>> {
        PostgresStore::outbox_listener(self).await
    }

    async fn prune_outbox(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        PostgresStore::prune_outbox(self, before, batch).await
    }

    async fn outbox_since(
        &self,
        session: SessionId,
        kinds: &[&str],
        since: OffsetDateTime,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::OutboxEvent>> {
        PostgresStore::outbox_since(self, session, kinds, since, after_seq, limit).await
    }

    async fn upsert_project(
        &self,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        PostgresStore::upsert_project(self, key, display_name, now).await
    }

    async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>> {
        PostgresStore::get_project_by_key(self, key).await
    }

    async fn get_project(&self, id: ProjectId) -> StoreResult<Option<Project>> {
        PostgresStore::get_project(self, id).await
    }

    async fn list_projects(&self) -> StoreResult<Vec<Project>> {
        PostgresStore::list_projects(self).await
    }

    async fn set_task_source_config(&self, c: &super::TaskSourceConfig) -> StoreResult<()> {
        PostgresStore::set_task_source_config(self, c).await
    }
    async fn get_task_source_config(
        &self,
        p: ProjectId,
        s: &str,
        h: &str,
    ) -> StoreResult<Option<super::TaskSourceConfig>> {
        PostgresStore::get_task_source_config(self, p, s, h).await
    }
    async fn list_task_source_configs(
        &self,
        s: &str,
        h: &str,
    ) -> StoreResult<Vec<super::TaskSourceConfig>> {
        PostgresStore::list_task_source_configs(self, s, h).await
    }
    async fn list_all_task_source_configs(&self) -> StoreResult<Vec<super::TaskSourceConfig>> {
        PostgresStore::list_all_task_source_configs(self).await
    }
    async fn insert_external_ref(&self, r: &super::ExternalRef) -> StoreResult<bool> {
        PostgresStore::insert_external_ref(self, r).await
    }
    async fn get_external_ref(
        &self,
        s: &str,
        h: &str,
        id: &str,
    ) -> StoreResult<Option<super::ExternalRef>> {
        PostgresStore::get_external_ref(self, s, h, id).await
    }
    async fn latest_external_ref(
        &self,
        s: &str,
        h: &str,
    ) -> StoreResult<Option<super::ExternalRef>> {
        PostgresStore::latest_external_ref(self, s, h).await
    }
    async fn count_external_refs_since(
        &self,
        s: &str,
        p: crate::domain::ProjectId,
        since: time::OffsetDateTime,
    ) -> StoreResult<u32> {
        PostgresStore::count_external_refs_since(self, s, p, since).await
    }
    async fn list_external_refs_for_task(
        &self,
        task: crate::domain::TaskId,
    ) -> StoreResult<Vec<super::ExternalRef>> {
        PostgresStore::list_external_refs_for_task(self, task).await
    }
    async fn list_external_refs_for_tasks(
        &self,
        tasks: &[crate::domain::TaskId],
    ) -> StoreResult<Vec<super::ExternalRef>> {
        PostgresStore::list_external_refs_for_tasks(self, tasks).await
    }
    async fn enqueue_task_source_effect(
        &self,
        e: &super::NewTaskSourceEffect,
    ) -> StoreResult<bool> {
        PostgresStore::enqueue_task_source_effect(self, e).await
    }
    async fn claim_task_source_effects(
        &self,
        c: super::TaskSourceEffectClaim,
    ) -> StoreResult<Vec<super::TaskSourceEffect>> {
        PostgresStore::claim_task_source_effects(self, c).await
    }
    async fn complete_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::complete_task_source_effect(self, id, attempt, lease_token, now).await
    }
    async fn retry_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        available_at: OffsetDateTime,
        last_error: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::retry_task_source_effect(
            self,
            id,
            attempt,
            lease_token,
            available_at,
            last_error,
            now,
        )
        .await
    }
    async fn task_source_effect_health(
        &self,
        project: crate::domain::ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<super::TaskSourceEffectHealth> {
        PostgresStore::task_source_effect_health(self, project, source, host).await
    }
    async fn enqueue_effect(&self, effect: &super::NewQueuedEffect) -> StoreResult<bool> {
        PostgresStore::enqueue_effect(self, effect).await
    }
    async fn claim_effects(
        &self,
        claim: super::EffectClaim,
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        PostgresStore::claim_effects(self, claim).await
    }
    async fn settle_effect(&self, settlement: &super::EffectSettlement) -> StoreResult<bool> {
        PostgresStore::settle_effect(self, settlement).await
    }
    async fn hold_effect(&self, settlement: &super::EffectSettlement) -> StoreResult<bool> {
        PostgresStore::hold_effect(self, settlement).await
    }
    async fn renew_effect(&self, renewal: super::EffectRenewal) -> StoreResult<bool> {
        PostgresStore::renew_effect(self, renewal).await
    }
    async fn retry_dead_effect(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<bool> {
        PostgresStore::retry_dead_effect(self, id, now).await
    }
    async fn retry_dead_effect_audited(
        &self,
        id: uuid::Uuid,
        now: OffsetDateTime,
        audit: &super::ExtensionAuditWrite,
    ) -> StoreResult<bool> {
        PostgresStore::retry_dead_effect_audited(self, id, now, audit).await
    }
    async fn list_stuck_effects(
        &self,
        query: super::StuckEffectsQuery,
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        PostgresStore::list_stuck_effects(self, query).await
    }
    async fn claim_effects_of_kind(
        &self,
        kind: &str,
        claim: super::EffectClaim,
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        PostgresStore::claim_effects_of_kind(self, kind, claim).await
    }
    async fn effects_by_key(
        &self,
        kind: &str,
        keys: &[String],
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        PostgresStore::effects_by_key(self, kind, keys).await
    }
    async fn cancel_effect_by_key(
        &self,
        kind: &str,
        key: &str,
        reason: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::cancel_effect_by_key(self, kind, key, reason, now).await
    }
    async fn transition_task_with_effect(
        &self,
        req: &TransitionRequest,
        effect: &super::NewQueuedEffect,
    ) -> StoreResult<Option<Transitioned>> {
        PostgresStore::transition_task_with_effect(self, req, effect).await
    }
    async fn open_owner_mail(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        PostgresStore::open_owner_mail(self, task).await
    }
    async fn approve_plan_auto(
        &self,
        a: &super::PlanAutoApproval,
    ) -> StoreResult<super::PlanAutoApproved> {
        PostgresStore::approve_plan_auto(self, a).await
    }

    async fn project_activity(&self) -> StoreResult<Vec<ProjectActivity>> {
        PostgresStore::project_activity(self).await
    }

    async fn local_project(
        &self,
        host: &str,
        folder: &str,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        PostgresStore::local_project(self, host, folder, key, display_name, now).await
    }

    async fn find_local_project(&self, host: &str, folder: &str) -> StoreResult<Option<Project>> {
        PostgresStore::find_local_project(self, host, folder).await
    }

    async fn local_route_is_mine(
        &self,
        host: &str,
        folder: &str,
        token: TokenId,
    ) -> StoreResult<bool> {
        PostgresStore::local_route_is_mine(self, host, folder, token).await
    }

    async fn note_adoption(&self, id: ProjectId, key: &str) -> StoreResult<()> {
        PostgresStore::note_adoption(self, id, key).await
    }

    async fn adopt_project(
        &self,
        id: ProjectId,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Adoption> {
        PostgresStore::adopt_project(self, id, display_name, now).await
    }

    async fn move_project(
        &self,
        id: ProjectId,
        target: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        PostgresStore::move_project(self, id, target, now).await
    }

    async fn rename_project(&self, id: ProjectId, display_name: &str) -> StoreResult<()> {
        PostgresStore::rename_project(self, id, display_name).await
    }

    async fn sync_forge_repos(&self, sync: ForgeRepoSync<'_>) -> StoreResult<ForgeRepoSyncOutcome> {
        PostgresStore::sync_forge_repos(self, sync).await
    }

    async fn set_project_hidden(
        &self,
        id: ProjectId,
        hidden: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::set_project_hidden(self, id, hidden, now).await
    }

    async fn list_project_forge_links(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<super::ProjectForgeLink>> {
        PostgresStore::list_project_forge_links(self, project).await
    }

    async fn get_project_delivery(
        &self,
        project: ProjectId,
    ) -> StoreResult<Option<ProjectDelivery>> {
        PostgresStore::get_project_delivery(self, project).await
    }

    async fn list_project_delivery(&self) -> StoreResult<Vec<ProjectDelivery>> {
        PostgresStore::list_project_delivery(self).await
    }

    async fn set_project_delivery(
        &self,
        d: &ProjectDelivery,
        token: Option<TokenId>,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        PostgresStore::set_project_delivery(self, d, token, unblock).await
    }

    async fn reconcile_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        PostgresStore::reconcile_project_delivery(self, project, now, unblock).await
    }
    async fn sync_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        force: bool,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<StagesApplied>> {
        PostgresStore::sync_project_delivery(self, project, now, force, unblock).await
    }

    async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
        PostgresStore::link_pr(self, req).await
    }

    async fn link_pr_and_transition(
        &self,
        link: &LinkPrRequest,
        req: &TransitionRequest,
    ) -> StoreResult<LinkedTransition> {
        PostgresStore::link_pr_and_transition(self, link, req).await
    }

    async fn unlink_pr(
        &self,
        task: TaskId,
        url: &str,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        PostgresStore::unlink_pr(self, task, url, actor, token, now).await
    }

    async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>> {
        PostgresStore::task_pr(self, task).await
    }

    async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>> {
        PostgresStore::task_prs(self, tasks).await
    }

    async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        PostgresStore::task_stages(self, task).await
    }

    async fn record_notice_wake(
        &self,
        key: &NoticeKey,
        woke: NoticeWoke,
        reason: &str,
    ) -> StoreResult<bool> {
        PostgresStore::record_notice_wake(self, key, woke, reason).await
    }

    async fn task_notices(&self, task: TaskId) -> StoreResult<Vec<DependencyNotice>> {
        PostgresStore::task_notices(self, task).await
    }

    async fn recent_notices(&self, limit: u32) -> StoreResult<Vec<DependencyNotice>> {
        PostgresStore::recent_notices(self, limit).await
    }

    async fn subtask_releases(
        &self,
        parents: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, TaskStageRow)>> {
        PostgresStore::subtask_releases(self, parents).await
    }

    async fn complete_task(&self, req: &CompleteRequest) -> StoreResult<Option<Completed>> {
        PostgresStore::complete_task(self, req).await
    }

    async fn released_stranded(&self) -> StoreResult<Vec<(Task, bool)>> {
        PostgresStore::released_stranded(self).await
    }

    async fn advance_stage(&self, m: &StageMove) -> StoreResult<Option<StageMoved>> {
        PostgresStore::advance_stage(self, m).await
    }

    async fn mark_delivered(
        &self,
        task: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<Transitioned>> {
        PostgresStore::mark_delivered(self, task, actor, token, now, unblock).await
    }

    async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert> {
        PostgresStore::insert_signal(self, s).await
    }

    async fn record_version(&self, v: &DeliveryVersion) -> StoreResult<bool> {
        PostgresStore::record_version(self, v).await
    }

    async fn get_version(
        &self,
        project: ProjectId,
        version: &str,
    ) -> StoreResult<Option<DeliveryVersion>> {
        PostgresStore::get_version(self, project, version).await
    }

    async fn latest_versions(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliveryVersion>> {
        PostgresStore::latest_versions(self, project, limit).await
    }

    async fn tasks_by_merge_sha(
        &self,
        project: ProjectId,
        sha_prefix: &str,
    ) -> StoreResult<Vec<TaskId>> {
        PostgresStore::tasks_by_merge_sha(self, project, sha_prefix).await
    }

    async fn task_by_short_id(
        &self,
        project: ProjectId,
        short: &str,
    ) -> StoreResult<Option<TaskId>> {
        PostgresStore::task_by_short_id(self, project, short).await
    }

    async fn recent_signals(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliverySignal>> {
        PostgresStore::recent_signals(self, project, limit).await
    }

    async fn claim_signal(
        &self,
        s: &DeliverySignal,
        token: uuid::Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<super::SignalClaim> {
        PostgresStore::claim_signal(self, s, token, lease_until, now).await
    }

    async fn tasks_moved_by(&self, signal: uuid::Uuid) -> StoreResult<Vec<TaskId>> {
        PostgresStore::tasks_moved_by(self, signal).await
    }

    async fn append_signal_note(
        &self,
        event: &TaskEvent,
        signal: uuid::Uuid,
        token: uuid::Uuid,
    ) -> StoreResult<bool> {
        PostgresStore::append_signal_note(self, event, signal, token).await
    }

    async fn abandon_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::abandon_signal(self, id, token, now).await
    }

    async fn settle_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        outcome: crate::domain::SignalOutcome,
        matched: u32,
    ) -> StoreResult<bool> {
        PostgresStore::settle_signal(self, id, token, outcome, matched).await
    }

    async fn signal_seen(&self, project: ProjectId, delivery_id: &str) -> StoreResult<bool> {
        PostgresStore::signal_seen(self, project, delivery_id).await
    }

    async fn put_hook(&self, h: &DeliveryHook) -> StoreResult<()> {
        PostgresStore::put_hook(self, h).await
    }

    async fn delete_hook(&self, project: ProjectId) -> StoreResult<bool> {
        PostgresStore::delete_hook(self, project).await
    }

    async fn hook_by_id(&self, hook_id: &str) -> StoreResult<Option<DeliveryHook>> {
        PostgresStore::hook_by_id(self, hook_id).await
    }

    async fn hook_for_project(&self, project: ProjectId) -> StoreResult<Option<DeliveryHook>> {
        PostgresStore::hook_for_project(self, project).await
    }

    async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        PostgresStore::get_etag(self, key).await
    }

    async fn put_etag(&self, key: &str, etag: &str, now: OffsetDateTime) -> StoreResult<()> {
        PostgresStore::put_etag(self, key, etag, now).await
    }

    async fn pending_pr_merge(&self, task: TaskId) -> StoreResult<Option<super::PendingPrMerge>> {
        PostgresStore::pending_pr_merge(self, task).await
    }

    async fn pending_pr_merge_tasks(&self) -> StoreResult<Vec<TaskId>> {
        PostgresStore::pending_pr_merge_tasks(self).await
    }

    async fn start_pr_merge(
        &self,
        task: TaskId,
        pending: &super::PendingPrMerge,
    ) -> StoreResult<bool> {
        PostgresStore::start_pr_merge(self, task, pending).await
    }

    async fn finish_pr_merge(
        &self,
        event: &TaskEvent,
        note: Option<&Message>,
        pending_uuid: Option<&str>,
    ) -> StoreResult<bool> {
        PostgresStore::finish_pr_merge(self, event, note, pending_uuid).await
    }

    async fn delivery_in_flight(&self) -> StoreResult<Vec<InFlight>> {
        PostgresStore::delivery_in_flight(self).await
    }

    async fn resume_late_links(
        &self,
        host: &str,
        now: OffsetDateTime,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<Task>> {
        PostgresStore::resume_late_links(self, host, now, since).await
    }

    async fn delivery_settled(&self, since: OffsetDateTime) -> StoreResult<Vec<InFlight>> {
        PostgresStore::delivery_settled(self, since).await
    }

    async fn followed_pr_repos(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(crate::domain::ProjectId, String)>> {
        PostgresStore::followed_pr_repos(self, since).await
    }

    async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>> {
        PostgresStore::fallback_candidates(self, repo).await
    }

    async fn linked_pr_numbers(&self, repo: &str, numbers: &[i64]) -> StoreResult<Vec<i64>> {
        PostgresStore::linked_pr_numbers(self, repo, numbers).await
    }

    async fn update_pr_snapshot(
        &self,
        s: &PrSnapshot,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        PostgresStore::update_pr_snapshot(self, s, now).await
    }

    async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>> {
        PostgresStore::set_ci(self, w).await
    }

    async fn record_review(&self, w: &ReviewWrite) -> StoreResult<bool> {
        PostgresStore::record_review(self, w).await
    }

    async fn mark_review(&self, w: &ReviewMarkWrite) -> StoreResult<bool> {
        PostgresStore::mark_review(self, w).await
    }

    async fn review_findings(
        &self,
        task: TaskId,
    ) -> StoreResult<Vec<crate::domain::ReviewFinding>> {
        PostgresStore::review_findings(self, task).await
    }

    async fn reviewed_open_prs(&self) -> StoreResult<Vec<TaskPr>> {
        PostgresStore::reviewed_open_prs(self).await
    }

    async fn set_pr_stack_parent(&self, url: &str, task: TaskId, number: i64) -> StoreResult<bool> {
        PostgresStore::set_pr_stack_parent(self, url, task, number).await
    }

    async fn set_pr_queue(&self, w: &super::PrQueueWrite) -> StoreResult<Option<bool>> {
        PostgresStore::set_pr_queue(self, w).await
    }

    async fn enqueue_review_job(
        &self,
        j: &super::NewReviewJob<'_>,
    ) -> StoreResult<super::ReviewJob> {
        PostgresStore::enqueue_review_job(self, j).await
    }

    async fn review_job(&self, id: Uuid) -> StoreResult<Option<super::ReviewJob>> {
        PostgresStore::review_job(self, id).await
    }

    async fn claim_review_job(
        &self,
        claimer: super::ReviewClaimer<'_>,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<super::ReviewJob>> {
        PostgresStore::claim_review_job(self, claimer, now, lease_for).await
    }

    async fn renew_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<bool> {
        PostgresStore::renew_review_job(self, id, lease_token, now, lease_for).await
    }

    async fn release_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::release_review_job(self, id, lease_token, now).await
    }

    async fn finish_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        end: super::ReviewJobEnd,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::finish_review_job(self, id, lease_token, end, now).await
    }

    async fn cancel_review_jobs_for_older_heads(
        &self,
        repo: &str,
        number: i64,
        current_head: &str,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        PostgresStore::cancel_review_jobs_for_older_heads(self, repo, number, current_head, now)
            .await
    }

    async fn insert_review_receipt(
        &self,
        r: &super::NewReviewReceipt<'_>,
    ) -> StoreResult<Option<super::ReviewReceipt>> {
        PostgresStore::insert_review_receipt(self, r).await
    }

    async fn list_review_receipts(
        &self,
        repo: &str,
        number: i64,
        head_sha: Option<&str>,
    ) -> StoreResult<Vec<super::ReviewReceipt>> {
        PostgresStore::list_review_receipts(self, repo, number, head_sha).await
    }

    async fn prs_by_heads(&self, heads: &[(String, String)]) -> StoreResult<Vec<TaskPr>> {
        PostgresStore::prs_by_heads(self, heads).await
    }

    async fn engine_marks_of(
        &self,
        keys: &[crate::store::PrKey],
    ) -> StoreResult<Vec<crate::store::EngineMark>> {
        PostgresStore::engine_marks_of(self, keys).await
    }

    async fn prs_by_branch(
        &self,
        repo: &str,
        branch: &str,
        side: super::BranchSide,
    ) -> StoreResult<Vec<TaskPr>> {
        PostgresStore::prs_by_branch(self, repo, branch, side).await
    }

    async fn clear_pr_stack_parent(&self, url: &str) -> StoreResult<bool> {
        PostgresStore::clear_pr_stack_parent(self, url).await
    }

    async fn claim_restack(&self, url: &str, parent_sha: &str) -> StoreResult<bool> {
        PostgresStore::claim_restack(self, url, parent_sha).await
    }

    async fn upsert_untracked_pr(
        &self,
        seen: &crate::store::UntrackedSeen,
    ) -> StoreResult<Option<crate::store::UntrackedPr>> {
        PostgresStore::upsert_untracked_pr(self, seen).await
    }

    async fn untracked_prs(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<crate::store::UntrackedPr>> {
        PostgresStore::untracked_prs(self, project).await
    }

    async fn dismiss_untracked_pr(
        &self,
        repo: &str,
        number: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::dismiss_untracked_pr(self, repo, number, now).await
    }

    async fn adopt_untracked_pr(
        &self,
        req: &crate::store::AdoptRequest,
    ) -> StoreResult<Option<Task>> {
        PostgresStore::adopt_untracked_pr(self, req).await
    }

    async fn set_github_health(
        &self,
        scope: &str,
        state: HealthState,
        until: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::set_github_health(self, scope, state, until, now).await
    }

    async fn github_health(&self) -> StoreResult<Vec<GithubHealth>> {
        PostgresStore::github_health(self).await
    }

    async fn upsert_agent(
        &self,
        project: Option<ProjectId>,
        host: &str,
        harness: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Agent> {
        PostgresStore::upsert_agent(self, project, host, harness, now).await
    }

    async fn get_agent(&self, id: AgentId) -> StoreResult<Option<Agent>> {
        PostgresStore::get_agent(self, id).await
    }

    async fn agent_capabilities(&self, id: AgentId) -> StoreResult<Option<CapabilityProfile>> {
        PostgresStore::agent_capabilities(self, id).await
    }

    async fn set_agent_capabilities(
        &self,
        id: AgentId,
        profile: &CapabilityProfile,
    ) -> StoreResult<bool> {
        PostgresStore::set_agent_capabilities(self, id, profile).await
    }

    async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>> {
        PostgresStore::list_agents(self, limit).await
    }

    async fn put_agent_models(
        &self,
        agent: AgentId,
        models: &[super::ReportedModel],
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::put_agent_models(self, agent, models, now).await
    }

    async fn reported_models(&self) -> StoreResult<Vec<super::HarnessModels>> {
        PostgresStore::reported_models(self).await
    }

    async fn agent_options(&self, search: &OptionSearch) -> StoreResult<Vec<AgentMatch>> {
        PostgresStore::agent_options(self, search).await
    }

    async fn create_session(
        &self,
        id: SessionId,
        agent: AgentId,
        token: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<Session> {
        PostgresStore::create_session(self, id, agent, token, now).await
    }

    async fn touch_heartbeat(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        PostgresStore::touch_heartbeat(self, id, now).await
    }

    async fn touch_tool_call(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        PostgresStore::touch_tool_call(self, id, now).await
    }

    async fn get_sessions(&self, ids: &[SessionId]) -> StoreResult<Vec<Session>> {
        PostgresStore::get_sessions(self, ids).await
    }

    async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        PostgresStore::get_session(self, id).await
    }

    async fn set_session_bundle_rev(&self, id: SessionId, rev: &str) -> StoreResult<()> {
        PostgresStore::set_session_bundle_rev(self, id, rev).await
    }
    async fn record_session_skill(&self, skill: &super::SessionSkill) -> StoreResult<()> {
        PostgresStore::record_session_skill(self, skill).await
    }
    async fn session_skills(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<super::SessionSkill>> {
        PostgresStore::session_skills(self, sessions).await
    }

    async fn list_sessions(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        PostgresStore::list_sessions(self, project).await
    }

    async fn list_live_sessions(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        PostgresStore::list_live_sessions(self, since).await
    }

    async fn prune_idle_sessions(
        &self,
        hide_before: OffsetDateTime,
        purge_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::SessionPrune> {
        PostgresStore::prune_idle_sessions(self, hide_before, purge_before, now).await
    }

    async fn host_uses(&self, since: OffsetDateTime) -> StoreResult<Vec<crate::store::HostUse>> {
        PostgresStore::host_uses(self, since).await
    }

    async fn rename_host(
        &self,
        token: TokenId,
        to: &str,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::HostRename> {
        PostgresStore::rename_host(self, token, to, now).await
    }

    async fn release_host(
        &self,
        token: TokenId,
        host: &str,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::HostRelease> {
        PostgresStore::release_host(self, token, host, now).await
    }

    async fn host_alias(&self, token: TokenId, host: &str) -> StoreResult<Option<String>> {
        PostgresStore::host_alias(self, token, host).await
    }

    async fn replace_token(&self, old: TokenId, new_hash: &str) -> StoreResult<()> {
        PostgresStore::replace_token(self, old, new_hash).await
    }

    async fn insert_operator_task_dispatch(
        &self,
        request: &OperatorTaskDispatch,
    ) -> StoreResult<bool> {
        PostgresStore::insert_operator_task_dispatch(self, request).await
    }

    async fn operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Option<OperatorTaskDispatch>> {
        PostgresStore::operator_task_dispatch(self, token, request_id).await
    }

    async fn complete_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<()> {
        PostgresStore::complete_operator_task_dispatch(self, token, request_id).await
    }

    async fn settle_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        payload: Option<&str>,
    ) -> StoreResult<()> {
        PostgresStore::settle_operator_task_dispatch(self, token, request_id, payload).await
    }

    async fn take_over_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        seen_at: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::take_over_operator_task_dispatch(self, token, request_id, seen_at, now).await
    }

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
    ) -> StoreResult<TaskInsert> {
        PostgresStore::insert_task(
            self,
            task,
            extra_projects,
            cover,
            token,
            event,
            first_message,
            blocked_by,
        )
        .await
    }

    async fn insert_task_with_source(
        &self,
        task: &Task,
        extra_projects: &[ProjectId],
        cover: Option<Cover>,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        blocked_by: &[(TaskId, DependUntil)],
        source_ref: &super::ExternalRefDraft,
    ) -> StoreResult<TaskInsert> {
        PostgresStore::insert_task_with_source(
            self,
            task,
            extra_projects,
            cover,
            token,
            event,
            first_message,
            blocked_by,
            source_ref,
        )
        .await
    }

    async fn insert_parent_above(
        &self,
        req: &InsertParentRequest<'_>,
    ) -> StoreResult<Option<ParentInserted>> {
        PostgresStore::insert_parent_above(self, req).await
    }

    async fn add_task_projects(
        &self,
        req: &AddProjectsRequest<'_>,
    ) -> StoreResult<Option<ProjectsAdded>> {
        PostgresStore::add_task_projects(self, req).await
    }

    async fn relate_tasks(&self, req: &RelateRequest<'_>) -> StoreResult<Related> {
        PostgresStore::relate_tasks(self, req).await
    }

    async fn move_task(&self, req: &MoveRequest) -> StoreResult<Moved> {
        PostgresStore::move_task(self, req).await
    }
    async fn set_task_ranks(
        &self,
        writes: &[RankWrite],
        expect: &[RankWrite],
        priority: Option<crate::domain::Priority>,
    ) -> StoreResult<bool> {
        PostgresStore::set_task_ranks(self, writes, expect, priority).await
    }
    async fn set_task_priority(&self, req: &PriorityRequest) -> StoreResult<PriorityOutcome> {
        PostgresStore::set_task_priority(self, req).await
    }

    async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>> {
        PostgresStore::task_links(self, task).await
    }

    async fn get_tasks(&self, ids: &[TaskId]) -> StoreResult<Vec<Task>> {
        PostgresStore::get_tasks(self, ids).await
    }

    async fn task_stages_of(
        &self,
        ids: &[TaskId],
    ) -> StoreResult<Vec<crate::domain::TaskStageRow>> {
        PostgresStore::task_stages_of(self, ids).await
    }

    async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        PostgresStore::get_task(self, id).await
    }

    async fn duplicate_candidates(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::DuplicateCandidate>> {
        PostgresStore::duplicate_candidates(self, project, now).await
    }

    async fn list_settings(&self, scope: SettingScope) -> StoreResult<Vec<StoredSetting>> {
        PostgresStore::list_settings(self, scope).await
    }

    async fn all_settings(&self) -> StoreResult<Vec<(SettingScope, StoredSetting)>> {
        PostgresStore::all_settings(self).await
    }

    async fn put_setting(
        &self,
        scope: SettingScope,
        key: &str,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::put_setting(self, scope, key, value, by, now).await
    }

    async fn put_setting_if(
        &self,
        scope: SettingScope,
        key: &str,
        expected: Option<&serde_json::Value>,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<bool>> {
        PostgresStore::put_setting_if(self, scope, key, expected, value, by, now).await
    }

    async fn apply_settings_pack(
        &self,
        project: ProjectId,
        changes: &[PackSetting<'_>],
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::apply_settings_pack(self, project, changes, by, now).await
    }

    async fn setting_events(
        &self,
        scope: SettingScope,
        limit: u32,
    ) -> StoreResult<Vec<SettingEvent>> {
        PostgresStore::setting_events(self, scope, limit).await
    }

    async fn wake_settings(&self, project: ProjectId) -> StoreResult<ProjectWakeSettings> {
        PostgresStore::wake_settings(self, project).await
    }

    async fn put_wake_settings(
        &self,
        s: &ProjectWakeSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::put_wake_settings(self, s, now).await
    }

    async fn server_settings(&self) -> StoreResult<ServerSettings> {
        PostgresStore::server_settings(self).await
    }

    async fn put_server_settings(
        &self,
        s: &ServerSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::put_server_settings(self, s, now).await
    }

    async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()> {
        PostgresStore::insert_wake_attempt(self, a).await
    }

    async fn insert_wake_attempts(&self, rows: &[WakeAttempt]) -> StoreResult<()> {
        PostgresStore::insert_wake_attempts(self, rows).await
    }

    async fn wake_caps(
        &self,
        q: &super::WakeCapQuery,
    ) -> StoreResult<Vec<(SessionId, super::WakeCaps)>> {
        PostgresStore::wake_caps(self, q).await
    }

    async fn last_wakes_sent(&self, sessions: &[SessionId]) -> StoreResult<Vec<WakeAttempt>> {
        PostgresStore::last_wakes_sent(self, sessions).await
    }

    async fn last_wake_sent(&self, session: SessionId) -> StoreResult<Option<WakeAttempt>> {
        PostgresStore::last_wake_sent(self, session).await
    }

    async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        PostgresStore::count_wake_attempts(self, q).await
    }

    async fn last_wake_attempts(
        &self,
        q: &AttemptQuery,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, OffsetDateTime)>> {
        PostgresStore::last_wake_attempts(self, q, sessions).await
    }

    async fn prune_wake_attempts(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        PostgresStore::prune_wake_attempts(self, before, batch).await
    }

    async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim> {
        PostgresStore::claim_receiver(self, c).await
    }

    async fn renew_receiver(
        &self,
        session: SessionId,
        receiver: &str,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::renew_receiver(self, session, receiver, until).await
    }

    async fn release_receiver(&self, session: SessionId, receiver: &str) -> StoreResult<bool> {
        PostgresStore::release_receiver(self, session, receiver).await
    }

    async fn receiver_lease(&self, session: SessionId) -> StoreResult<Option<ReceiverLease>> {
        PostgresStore::receiver_lease(self, session).await
    }

    async fn expire_receivers(&self, now: OffsetDateTime) -> StoreResult<Vec<SessionId>> {
        PostgresStore::expire_receivers(self, now).await
    }

    async fn find_request(
        &self,
        from: AgentId,
        project: ProjectId,
        dedupe_key: &str,
        since: OffsetDateTime,
    ) -> StoreResult<Option<Task>> {
        PostgresStore::find_request(self, from, project, dedupe_key, since).await
    }

    async fn count_requests_by(&self, from: AgentId, since: OffsetDateTime) -> StoreResult<u32> {
        PostgresStore::count_requests_by(self, from, since).await
    }

    async fn oldest_request_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        PostgresStore::oldest_request_by(self, from, since).await
    }

    async fn count_pending_requests(&self, project: ProjectId) -> StoreResult<u32> {
        PostgresStore::count_pending_requests(self, project).await
    }

    async fn insert_request(
        &self,
        task: &Task,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        admit: &RequestAdmission,
    ) -> StoreResult<RequestInsert> {
        PostgresStore::insert_request(self, task, token, event, first_message, admit).await
    }

    async fn task_projects(&self, id: TaskId) -> StoreResult<Vec<ProjectId>> {
        PostgresStore::task_projects(self, id).await
    }

    async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::TurnReportOutcome> {
        PostgresStore::report_turn_at(self, session, state, channel, reported_at, now).await
    }

    async fn insert_autonomy_turn_reminder(
        &self,
        session: SessionId,
        busy_since: OffsetDateTime,
        now: OffsetDateTime,
        cooldown_minutes: u32,
        candidates: &[TaskId],
        message: &Message,
    ) -> StoreResult<Option<Message>> {
        PostgresStore::insert_autonomy_turn_reminder(
            self,
            session,
            busy_since,
            now,
            cooldown_minutes,
            candidates,
            message,
        )
        .await
    }

    async fn build_claims(
        &self,
        sessions: &[SessionId],
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, TaskId)>> {
        PostgresStore::build_claims(self, sessions, project, now).await
    }

    async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        PostgresStore::reserve_session(self, r).await
    }

    async fn reserve_session_steer(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::reserve_session_steer(self, session, now, live_since, until).await
    }

    async fn clear_session_steer(&self, session: SessionId) -> StoreResult<bool> {
        PostgresStore::clear_session_steer(self, session).await
    }

    async fn cluster_lock(
        &self,
        kind: crate::store::ClusterLock,
        keys: &[String],
    ) -> StoreResult<crate::store::ClusterGuard> {
        PostgresStore::cluster_lock(self, kind, keys).await
    }

    async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        PostgresStore::clear_session_reservation(self, session, task).await
    }

    async fn renew_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::renew_session_reservation(self, session, task, now, until).await
    }

    async fn clear_task_reservations(&self, task: TaskId) -> StoreResult<Vec<SessionId>> {
        PostgresStore::clear_task_reservations(self, task).await
    }

    async fn wake_due_at(&self, now: OffsetDateTime) -> StoreResult<Option<OffsetDateTime>> {
        PostgresStore::wake_due_at(self, now).await
    }

    async fn wake_tick_due(&self, now: OffsetDateTime) -> StoreResult<bool> {
        PostgresStore::wake_tick_due(self, now).await
    }

    async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>> {
        PostgresStore::expire_reservations(self, now).await
    }

    async fn wake_candidates(
        &self,
        live_since: OffsetDateTime,
        idle_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        PostgresStore::wake_candidates(self, live_since, idle_before, now).await
    }

    async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
        PostgresStore::list_queued(self, now).await
    }

    async fn defer_wake(&self, w: &super::PendingWake) -> StoreResult<bool> {
        PostgresStore::defer_wake(self, w).await
    }

    async fn defer_wake_keeping(
        &self,
        w: &super::PendingWake,
        keep: &[crate::domain::WakeTrigger],
    ) -> StoreResult<bool> {
        PostgresStore::defer_wake_keeping(self, w, keep).await
    }

    async fn adopt_orphaned(&self, a: &super::OrphanAdoption) -> StoreResult<Vec<TaskId>> {
        PostgresStore::adopt_orphaned(self, a).await
    }

    async fn release_stuck_turn(
        &self,
        session: SessionId,
        quiet_since: OffsetDateTime,
        own_quiet_since: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::release_stuck_turn(self, session, quiet_since, own_quiet_since, now).await
    }

    async fn defer_wakes(&self, rows: &[super::PendingWake]) -> StoreResult<Vec<bool>> {
        PostgresStore::defer_wakes(self, rows).await
    }

    async fn pending_wakes(
        &self,
        session: Option<SessionId>,
    ) -> StoreResult<Vec<super::PendingWake>> {
        PostgresStore::pending_wakes(self, session).await
    }

    async fn claim_pending_wake_effects(
        &self,
        session: SessionId,
        claim: EffectClaim,
    ) -> StoreResult<Vec<PendingWakeEffect>> {
        PostgresStore::claim_pending_wake_effects(self, session, claim).await
    }

    async fn settle_pending_wake_effect(
        &self,
        settlement: &PendingWakeEffectSettlement,
    ) -> StoreResult<bool> {
        PostgresStore::settle_pending_wake_effect(self, settlement).await
    }

    async fn drop_pending_wake(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        PostgresStore::drop_pending_wake(self, session, task).await
    }

    async fn drop_task_pending_wakes(
        &self,
        task: TaskId,
        trigger: crate::domain::WakeTrigger,
    ) -> StoreResult<u64> {
        PostgresStore::drop_task_pending_wakes(self, task, trigger).await
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        PostgresStore::list_tasks(self, filter).await
    }

    async fn task_options(&self, search: &OptionSearch) -> StoreResult<Vec<TaskMatch>> {
        PostgresStore::task_options(self, search).await
    }

    async fn ack_done_tasks(
        &self,
        ids: &[TaskId],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<TaskId>> {
        PostgresStore::ack_done_tasks(self, ids, now).await
    }

    async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64> {
        PostgresStore::count_tasks(self, filter).await
    }

    async fn set_needs_you_hide(
        &self,
        hide: &super::NeedsYouHide,
        event: Option<&TaskEvent>,
    ) -> StoreResult<()> {
        PostgresStore::set_needs_you_hide(self, hide, event).await
    }

    async fn clear_needs_you_hide(
        &self,
        card_key: &str,
        event: Option<&TaskEvent>,
    ) -> StoreResult<bool> {
        PostgresStore::clear_needs_you_hide(self, card_key, event).await
    }

    async fn needs_you_hides(&self) -> StoreResult<Vec<super::NeedsYouHide>> {
        PostgresStore::needs_you_hides(self).await
    }

    async fn prune_needs_you_hides(&self, stale: &[super::NeedsYouHide]) -> StoreResult<u64> {
        PostgresStore::prune_needs_you_hides(self, stale).await
    }

    async fn task_titles(&self, ids: &[TaskId]) -> StoreResult<Vec<(TaskId, String)>> {
        PostgresStore::task_titles(self, ids).await
    }

    async fn append_task_event(&self, event: &TaskEvent) -> StoreResult<()> {
        PostgresStore::append_task_event(self, event).await
    }

    async fn task_events(&self, id: TaskId) -> StoreResult<Vec<TaskEvent>> {
        PostgresStore::task_events(self, id).await
    }

    async fn task_events_page(
        &self,
        id: TaskId,
        kind: Option<TaskEventKind>,
        before: Option<Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEvent>> {
        PostgresStore::task_events_page(self, id, kind, before, limit).await
    }

    async fn human_event_devices(&self, id: TaskId) -> StoreResult<Vec<(Uuid, String)>> {
        PostgresStore::human_event_devices(self, id).await
    }

    async fn task_events_activity_page(
        &self,
        project: Option<ProjectId>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<super::TaskEventActivity>> {
        PostgresStore::task_events_activity_page(self, project, before, limit).await
    }

    async fn latest_task_events(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        PostgresStore::latest_task_events(self, ids, kind).await
    }

    async fn latest_check(&self, task: TaskId, head: &str) -> StoreResult<Option<TaskEvent>> {
        PostgresStore::latest_check(self, task, head).await
    }

    async fn task_events_of_kind(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        PostgresStore::task_events_of_kind(self, ids, kind).await
    }

    async fn children_of(&self, parents: &[TaskId]) -> StoreResult<Vec<Task>> {
        PostgresStore::children_of(self, parents).await
    }

    async fn sweep_closed_parents(
        &self,
        now: OffsetDateTime,
        unblock: Option<crate::store::UnblockRule>,
    ) -> StoreResult<Vec<Transitioned>> {
        PostgresStore::sweep_closed_parents(self, now, unblock).await
    }

    async fn task_activity(&self, ids: &[TaskId]) -> StoreResult<Vec<crate::store::TaskActivity>> {
        PostgresStore::task_activity(self, ids).await
    }

    async fn claim_task(&self, task: TaskId, req: &ClaimRequest) -> StoreResult<ClaimAttempt> {
        PostgresStore::claim_task(self, task, req).await
    }

    async fn claim_next_task(
        &self,
        project: ProjectId,
        req: &ClaimRequest,
    ) -> StoreResult<Option<Task>> {
        PostgresStore::claim_next_task(self, project, req).await
    }

    async fn unsatisfied_blockers_of(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, crate::store::Blocker)>> {
        PostgresStore::unsatisfied_blockers_of(self, tasks).await
    }

    async fn unsatisfied_blockers(&self, task: TaskId) -> StoreResult<Vec<crate::store::Blocker>> {
        PostgresStore::unsatisfied_blockers(self, task).await
    }

    async fn claimable_tasks(
        &self,
        project: ProjectId,
        claimant: &Claimant,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Claimable> {
        PostgresStore::claimable_tasks(self, project, claimant, now, limit).await
    }

    async fn start_backlog(&self, req: &crate::store::StartRequest) -> StoreResult<Vec<Task>> {
        PostgresStore::start_backlog(self, req).await
    }

    async fn start_backlog_and_assign(
        &self,
        req: &crate::store::StartRequest,
        assignment: &crate::store::BacklogDispatchAssignment,
    ) -> StoreResult<Vec<Task>> {
        PostgresStore::start_backlog_and_assign(self, req, assignment).await
    }

    async fn transition_task(&self, req: &TransitionRequest) -> StoreResult<Option<Transitioned>> {
        PostgresStore::transition_task(self, req).await
    }

    async fn release_stale_holder(
        &self,
        guard: &crate::store::StaleRelease,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        PostgresStore::release_stale_holder(self, guard, req).await
    }

    async fn mark_done_subtree(
        &self,
        req: &SubtreeDoneRequest,
    ) -> StoreResult<Option<SubtreeDone>> {
        PostgresStore::mark_done_subtree(self, req).await
    }

    async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        PostgresStore::edit_task(self, req).await
    }

    async fn revise_task_estimate(
        &self,
        req: &ReviseTaskEstimateRequest,
    ) -> StoreResult<Option<Task>> {
        PostgresStore::revise_task_estimate(self, req).await
    }

    async fn set_task_requirements(
        &self,
        req: &RequirementsRequest,
    ) -> StoreResult<RequirementsOutcome> {
        PostgresStore::set_task_requirements(self, req).await
    }

    async fn session_held_task(&self, task: TaskId, session: SessionId) -> StoreResult<bool> {
        PostgresStore::session_held_task(self, task, session).await
    }

    async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<u64> {
        PostgresStore::extend_session_leases(self, session, now, default_ttl).await
    }

    async fn shortest_live_lease(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<Option<Duration>> {
        PostgresStore::shortest_live_lease(self, session, now, default_ttl).await
    }

    async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        PostgresStore::record_workspace(self, w).await
    }

    async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        PostgresStore::task_workspace(self, task).await
    }

    async fn tasks_at_workspace(
        &self,
        project: ProjectId,
        host: &str,
        path: Option<&str>,
        branch: Option<&str>,
    ) -> StoreResult<Vec<TaskId>> {
        PostgresStore::tasks_at_workspace(self, project, host, path, branch).await
    }

    async fn record_push(&self, w: &PushWrite<'_>) -> StoreResult<Vec<TaskId>> {
        PostgresStore::record_push(self, w).await
    }

    async fn task_push(&self, task: TaskId) -> StoreResult<Option<TaskPush>> {
        PostgresStore::task_push(self, task).await
    }

    async fn record_branch_hunks(&self, w: &super::BranchHunksWrite<'_>) -> StoreResult<bool> {
        PostgresStore::record_branch_hunks(self, w).await
    }

    async fn task_branch_hunks(&self, task: TaskId) -> StoreResult<Vec<super::BranchHunks>> {
        PostgresStore::task_branch_hunks(self, task).await
    }

    async fn post_finding(
        &self,
        f: &super::NewProjectFinding<'_>,
    ) -> StoreResult<super::PostedFinding> {
        PostgresStore::post_finding(self, f).await
    }

    async fn list_findings(
        &self,
        filter: &super::FindingFilter<'_>,
    ) -> StoreResult<Vec<super::Finding>> {
        PostgresStore::list_findings(self, filter).await
    }

    async fn create_standing_job(
        &self,
        d: &super::StandingJobDraft<'_>,
    ) -> StoreResult<super::StandingJobWrite> {
        PostgresStore::create_standing_job(self, d).await
    }

    async fn update_standing_job(
        &self,
        d: &super::StandingJobDraft<'_>,
    ) -> StoreResult<super::StandingJobWrite> {
        PostgresStore::update_standing_job(self, d).await
    }

    async fn list_standing_jobs(&self, project: ProjectId) -> StoreResult<Vec<super::StandingJob>> {
        PostgresStore::list_standing_jobs(self, project).await
    }

    async fn get_standing_job(
        &self,
        id: crate::domain::StandingJobId,
    ) -> StoreResult<Option<super::StandingJob>> {
        PostgresStore::get_standing_job(self, id).await
    }

    async fn set_standing_job_enabled(
        &self,
        id: crate::domain::StandingJobId,
        enabled: bool,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::set_standing_job_enabled(self, id, enabled, now).await
    }

    async fn list_task_standing_jobs(
        &self,
        tasks: &[crate::domain::TaskId],
    ) -> StoreResult<Vec<super::TaskStandingJob>> {
        PostgresStore::list_task_standing_jobs(self, tasks).await
    }

    async fn list_pinned_standing_jobs(&self) -> StoreResult<Vec<super::StandingJob>> {
        PostgresStore::list_pinned_standing_jobs(self).await
    }

    async fn list_standing_job_sources(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<super::StandingJobSource>> {
        PostgresStore::list_standing_job_sources(self, project).await
    }

    async fn set_standing_job_sources(
        &self,
        job: crate::domain::StandingJobId,
        sources: &[(String, String)],
    ) -> StoreResult<bool> {
        PostgresStore::set_standing_job_sources(self, job, sources).await
    }

    async fn fleet_queue_run(
        &self,
        run: &crate::store::NewRun,
    ) -> StoreResult<Result<crate::store::FleetRun, crate::store::QueueRefusal>> {
        PostgresStore::fleet_queue_run(self, run).await
    }

    async fn fleet_queue_operator_run(
        &self,
        run: &crate::store::NewRun,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Result<crate::store::FleetRun, crate::store::QueueRefusal>> {
        PostgresStore::fleet_queue_operator_run(self, run, token, request_id).await
    }

    async fn fleet_claim(
        &self,
        node: crate::domain::FleetNodeId,
        offer: &crate::store::ClaimOffer,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        PostgresStore::fleet_claim(self, node, offer).await
    }

    async fn fleet_heartbeat(
        &self,
        node: crate::domain::FleetNodeId,
        report: &crate::store::HeartbeatReport,
    ) -> StoreResult<Option<crate::store::HeartbeatOutcome>> {
        PostgresStore::fleet_heartbeat(self, node, report).await
    }

    async fn fleet_phase(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        detail: Option<&str>,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::fleet_phase(self, run, epoch, detail, now).await
    }

    async fn fleet_append_log(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        chunks: &[crate::store::LogChunk],
        cap: i64,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::LogAppend>> {
        PostgresStore::fleet_append_log(self, run, epoch, chunks, cap, now).await
    }

    async fn fleet_finish(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        finish: &crate::store::RunFinish,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        PostgresStore::fleet_finish(self, run, epoch, finish).await
    }

    async fn fleet_cancel(
        &self,
        run: crate::domain::FleetRunId,
        by: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        PostgresStore::fleet_cancel(self, run, by, now).await
    }

    async fn fleet_expire(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::ExpiredRun>> {
        PostgresStore::fleet_expire(self, now).await
    }

    async fn fleet_set_outcome(
        &self,
        run: crate::domain::FleetRunId,
        outcome: crate::store::RunOutcome,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::fleet_set_outcome(self, run, outcome, now).await
    }

    async fn fleet_nodes(&self) -> StoreResult<Vec<crate::store::FleetNode>> {
        PostgresStore::fleet_nodes(self).await
    }

    async fn fleet_node_by_token(
        &self,
        token: crate::domain::TokenId,
    ) -> StoreResult<Option<crate::store::FleetNode>> {
        PostgresStore::fleet_node_by_token(self, token).await
    }

    async fn fleet_set_node_status(
        &self,
        node: crate::domain::FleetNodeId,
        status: crate::store::NodeStatus,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::fleet_set_node_status(self, node, status, now).await
    }

    async fn fleet_run(
        &self,
        run: crate::domain::FleetRunId,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        PostgresStore::fleet_run(self, run).await
    }

    async fn fleet_runs(
        &self,
        filter: &crate::store::RunFilter,
    ) -> StoreResult<Vec<crate::store::FleetRun>> {
        PostgresStore::fleet_runs(self, filter).await
    }

    async fn fleet_run_events(
        &self,
        run: crate::domain::FleetRunId,
    ) -> StoreResult<Vec<crate::store::RunEvent>> {
        PostgresStore::fleet_run_events(self, run).await
    }

    async fn fleet_run_logs(
        &self,
        run: crate::domain::FleetRunId,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::RunLogLine>> {
        PostgresStore::fleet_run_logs(self, run, after_seq, limit).await
    }

    async fn fleet_run_log_tail(
        &self,
        run: crate::domain::FleetRunId,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::RunLogLine>> {
        PostgresStore::fleet_run_log_tail(self, run, limit).await
    }

    async fn fleet_run_by_short(
        &self,
        short: &str,
    ) -> StoreResult<Option<crate::domain::FleetRunId>> {
        PostgresStore::fleet_run_by_short(self, short).await
    }

    async fn fleet_credentials(&self) -> StoreResult<Vec<crate::store::FleetCredentialMetadata>> {
        PostgresStore::fleet_credentials(self).await
    }
    async fn fleet_credential_bindings(
        &self,
        credential: &str,
    ) -> StoreResult<Vec<crate::store::FleetCredentialBinding>> {
        PostgresStore::fleet_credential_bindings(self, credential).await
    }
    async fn fleet_credential_audit(
        &self,
    ) -> StoreResult<Vec<crate::store::FleetCredentialAuditRecord>> {
        PostgresStore::fleet_credential_audit(self).await
    }
    async fn fleet_put_credential(
        &self,
        credential: &crate::store::FleetCredentialWrite,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::fleet_put_credential(self, credential, actor, at).await
    }
    async fn fleet_bind_credential(
        &self,
        binding: &crate::store::FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::fleet_bind_credential(self, binding, actor, at).await
    }
    async fn fleet_unbind_credential(
        &self,
        binding: &crate::store::FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::fleet_unbind_credential(self, binding, actor, at).await
    }
    async fn fleet_fetch_run_credential(
        &self,
        fetch: crate::store::FleetCredentialFetch,
    ) -> StoreResult<Option<crate::store::SealedFleetCredential>> {
        PostgresStore::fleet_fetch_run_credential(self, fetch).await
    }

    async fn fleet_put_github_token(
        &self,
        token: &crate::store::RunGithubToken,
        epoch: i64,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::fleet_put_github_token(self, token, epoch, now).await
    }

    async fn fleet_github_token(
        &self,
        run: crate::domain::FleetRunId,
        fresh_until: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::RunGithubToken>> {
        PostgresStore::fleet_github_token(self, run, fresh_until).await
    }

    async fn fleet_github_tokens_to_revoke(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::RunGithubToken>> {
        PostgresStore::fleet_github_tokens_to_revoke(self, now).await
    }

    async fn fleet_mark_github_token_revoked(
        &self,
        id: uuid::Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::fleet_mark_github_token_revoked(self, id, now).await
    }

    async fn fleet_prune_logs(&self, before: time::OffsetDateTime, limit: u32) -> StoreResult<u64> {
        PostgresStore::fleet_prune_logs(self, before, limit).await
    }

    async fn get_finding(
        &self,
        id: crate::domain::FindingId,
    ) -> StoreResult<Option<(super::Finding, Vec<super::FindingEvent>)>> {
        PostgresStore::get_finding(self, id).await
    }

    async fn set_finding_status(&self, c: &super::FindingStatusChange<'_>) -> StoreResult<bool> {
        PostgresStore::set_finding_status(self, c).await
    }

    async fn set_finding_embedding(
        &self,
        w: &super::FindingEmbeddingWrite<'_>,
    ) -> StoreResult<bool> {
        PostgresStore::set_finding_embedding(self, w).await
    }

    async fn list_findings_needing_embedding(
        &self,
        model: &str,
        limit: u32,
    ) -> StoreResult<Vec<super::Finding>> {
        PostgresStore::list_findings_needing_embedding(self, model, limit).await
    }

    async fn live_branch_hunks(
        &self,
        project: Option<crate::domain::ProjectId>,
    ) -> StoreResult<Vec<(crate::domain::ProjectId, super::BranchHunks)>> {
        PostgresStore::live_branch_hunks(self, project).await
    }

    async fn declare_paths(&self, d: &PathsDeclaration<'_>) -> StoreResult<Option<PathsDeclared>> {
        PostgresStore::declare_paths(self, d).await
    }

    async fn live_reservations(
        &self,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<LiveReservation>> {
        PostgresStore::live_reservations(self, project, now).await
    }

    async fn record_pr_paths(
        &self,
        w: &super::PrPathsWrite,
    ) -> StoreResult<Option<super::PrPathsRecorded>> {
        PostgresStore::record_pr_paths(self, w).await
    }

    async fn record_delegation(
        &self,
        d: &super::DelegationDispatch<'_>,
    ) -> StoreResult<super::Delegation> {
        PostgresStore::record_delegation(self, d).await
    }

    async fn delegation_activity(
        &self,
        a: &super::DelegationActivity<'_>,
    ) -> StoreResult<Option<super::Delegation>> {
        PostgresStore::delegation_activity(self, a).await
    }

    async fn mark_delegations_lost(
        &self,
        session: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        PostgresStore::mark_delegations_lost(self, session, now).await
    }

    async fn list_delegations(
        &self,
        q: &super::DelegationQuery,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<super::Delegation>> {
        PostgresStore::list_delegations(self, q, now).await
    }

    async fn get_delegation(
        &self,
        id: crate::domain::DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::Delegation>> {
        PostgresStore::get_delegation(self, id, now).await
    }

    async fn record_session_tool(
        &self,
        session: SessionId,
        tool: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::record_session_tool(self, session, tool, now).await
    }

    async fn session_tools(&self, sessions: &[SessionId]) -> StoreResult<Vec<super::SessionTool>> {
        PostgresStore::session_tools(self, sessions).await
    }

    async fn open_delegations(&self, now: OffsetDateTime) -> StoreResult<Vec<super::Delegation>> {
        PostgresStore::open_delegations(self, now).await
    }

    async fn release_delegation(
        &self,
        id: crate::domain::DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::Delegation>> {
        PostgresStore::release_delegation(self, id, now).await
    }

    async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        PostgresStore::insert_message(self, message, token).await
    }

    async fn insert_message_once(&self, message: &Message) -> StoreResult<Option<Message>> {
        PostgresStore::insert_message_once(self, message).await
    }

    async fn insert_request_reply(
        &self,
        message: &Message,
        version: i64,
    ) -> StoreResult<Option<Message>> {
        PostgresStore::insert_request_reply(self, message, version).await
    }

    async fn insert_free_pusher_note(
        &self,
        req: &super::PusherNoteRequest,
    ) -> StoreResult<Option<Message>> {
        PostgresStore::insert_free_pusher_note(self, req).await
    }

    async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        PostgresStore::insert_human_reply(self, message, now).await
    }

    async fn settle_question(
        &self,
        message: &Message,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Message>> {
        PostgresStore::settle_question(self, message, token, now).await
    }

    async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>> {
        PostgresStore::get_message(self, id).await
    }

    async fn inbox(
        &self,
        to: Recipient,
        filter: &InboxFilter,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<InboxItem>> {
        PostgresStore::inbox(self, to, filter, now).await
    }

    async fn ack_messages(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        PostgresStore::ack_messages(self, to, ids, now).await
    }

    async fn mark_read(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        PostgresStore::mark_read(self, to, ids, now).await
    }

    async fn unread_count(
        &self,
        to: Recipient,
        importance: Option<Importance>,
    ) -> StoreResult<u64> {
        PostgresStore::unread_count(self, to, importance).await
    }

    async fn undelivered_direct_mail(
        &self,
        to: Recipient,
        after: Option<MessageId>,
    ) -> StoreResult<Vec<Message>> {
        PostgresStore::undelivered_direct_mail(self, to, after).await
    }

    async fn search_messages(
        &self,
        query: &str,
        project: Option<ProjectId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        PostgresStore::search_messages(self, query, project, limit).await
    }

    async fn task_thread(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        PostgresStore::task_thread(self, task).await
    }

    async fn task_thread_page(
        &self,
        task: TaskId,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        PostgresStore::task_thread_page(self, task, before, limit).await
    }

    async fn latest_thread_messages(
        &self,
        ids: &[TaskId],
        kind: crate::domain::MessageKind,
    ) -> StoreResult<Vec<Message>> {
        PostgresStore::latest_thread_messages(self, ids, kind).await
    }

    async fn list_messages(
        &self,
        project: Option<ProjectId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        PostgresStore::list_messages(self, project, before, limit).await
    }

    async fn human_attention(
        &self,
        limit: u32,
        min: &crate::store::AttentionThresholds,
    ) -> StoreResult<Vec<Message>> {
        PostgresStore::human_attention(self, limit, min).await
    }

    async fn human_attention_split(
        &self,
        limit: u32,
        min: &crate::store::AttentionThresholds,
        now: OffsetDateTime,
    ) -> StoreResult<(Vec<Message>, Vec<Message>)> {
        PostgresStore::human_attention_split(self, limit, min, now).await
    }

    async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>> {
        PostgresStore::urgent_attention_tasks(self).await
    }

    async fn message_receipts(&self, ids: &[MessageId]) -> StoreResult<Vec<MessageReceipt>> {
        PostgresStore::message_receipts(self, ids).await
    }

    async fn conversation(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<ConversationItem>> {
        PostgresStore::conversation(self, agent, before, limit).await
    }

    async fn direct_chats(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<super::DirectChatMessage>> {
        PostgresStore::direct_chats(self, agent, before, limit).await
    }

    async fn human_unread_counts(&self) -> StoreResult<crate::store::HumanUnread> {
        PostgresStore::human_unread_counts(self).await
    }

    async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten> {
        PostgresStore::insert_usage(self, batch, pricer).await
    }

    async fn get_usage(&self, harness: &str, key: &str) -> StoreResult<Option<StoredUsage>> {
        PostgresStore::get_usage(self, harness, key).await
    }

    async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        PostgresStore::usage_summary(self, filter, group).await
    }

    async fn usage_summary_raw(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        PostgresStore::usage_summary_raw(self, filter, group).await
    }

    async fn rebuild_rollup(
        &self,
        domain: crate::store::rollup::RollupDomain,
        since: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::rollup::RollupRebuilt> {
        PostgresStore::rebuild_rollup(self, domain, since, now).await
    }

    async fn rollup_state(
        &self,
        domain: crate::store::rollup::RollupDomain,
    ) -> StoreResult<Option<crate::store::rollup::RollupState>> {
        PostgresStore::rollup_state(self, domain).await
    }

    async fn usage_to_reprice(
        &self,
        since: Option<OffsetDateTime>,
        unpriced_only: bool,
        after: Option<UsageId>,
        limit: u32,
    ) -> StoreResult<Vec<RepriceRow>> {
        PostgresStore::usage_to_reprice(self, since, unpriced_only, after, limit).await
    }

    async fn set_usage_costs(&self, costs: &[(UsageId, Option<Priced>)]) -> StoreResult<()> {
        PostgresStore::set_usage_costs(self, costs).await
    }

    // ---- autonomy ----

    async fn wake_attempts(&self, q: &AttemptQuery, limit: u32) -> StoreResult<Vec<WakeAttempt>> {
        PostgresStore::wake_attempts(self, q, limit).await
    }

    async fn retained_wake_attempts(
        &self,
        task: Option<TaskId>,
        session: Option<SessionId>,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        PostgresStore::retained_wake_attempts(self, task, session, limit).await
    }

    async fn project_wake_attempts(
        &self,
        project: ProjectId,
        triggers: &[crate::domain::WakeTrigger],
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        PostgresStore::project_wake_attempts(self, project, triggers, limit).await
    }

    async fn autonomy_marks(
        &self,
        task: TaskId,
        owner: AgentId,
    ) -> StoreResult<crate::store::AutonomyMarks> {
        PostgresStore::autonomy_marks(self, task, owner).await
    }

    async fn autonomy_open_tasks(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<Task>> {
        PostgresStore::autonomy_open_tasks(self, project, now, limit).await
    }

    async fn autonomy_marks_many(
        &self,
        pairs: &[(TaskId, AgentId)],
    ) -> StoreResult<Vec<(TaskId, crate::store::AutonomyMarks)>> {
        PostgresStore::autonomy_marks_many(self, pairs).await
    }

    async fn autonomy_wake_counts(
        &self,
        tasks: &[(TaskId, OffsetDateTime)],
        triggers: Option<&[crate::domain::WakeTrigger]>,
    ) -> StoreResult<Vec<crate::store::TaskWakes>> {
        PostgresStore::autonomy_wake_counts(self, tasks, triggers).await
    }

    async fn autonomy_reopened_at(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, OffsetDateTime)>> {
        PostgresStore::autonomy_reopened_at(self, tasks).await
    }

    async fn autonomy_open_tasks_many(
        &self,
        projects: &[ProjectId],
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<(ProjectId, Task)>> {
        PostgresStore::autonomy_open_tasks_many(self, projects, now, limit).await
    }

    async fn autonomy_unblocks(&self, tasks: &[TaskId]) -> StoreResult<Vec<(TaskId, u32)>> {
        PostgresStore::autonomy_unblocks(self, tasks).await
    }

    async fn block_for_autonomy(
        &self,
        guard: &crate::store::AutonomyBlock,
        req: &TransitionRequest,
    ) -> StoreResult<Option<crate::store::Transitioned>> {
        PostgresStore::block_for_autonomy(self, guard, req).await
    }

    async fn put_autonomy_snapshot(
        &self,
        row: &crate::store::AutonomySnapshotRow,
    ) -> StoreResult<bool> {
        PostgresStore::put_autonomy_snapshot(self, row).await
    }

    async fn autonomy_snapshot(&self) -> StoreResult<Option<crate::store::AutonomySnapshotRow>> {
        PostgresStore::autonomy_snapshot(self).await
    }

    async fn write_leader_heartbeat(
        &self,
        holder: &str,
        beat_at: time::OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::write_leader_heartbeat(self, holder, beat_at).await
    }

    async fn leader_heartbeat(&self) -> StoreResult<Option<crate::store::LeaderHeartbeat>> {
        PostgresStore::leader_heartbeat(self).await
    }

    async fn create_ui_session(&self, session: &crate::store::UiSessionRow) -> StoreResult<()> {
        PostgresStore::create_ui_session(self, session).await
    }

    async fn ui_session(
        &self,
        id: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::UiSessionRow>> {
        PostgresStore::ui_session(self, id, now).await
    }

    async fn touch_ui_session(
        &self,
        id: &str,
        now: time::OffsetDateTime,
        stale_before: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::touch_ui_session(self, id, now, stale_before).await
    }

    async fn ui_session_realms(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<(String, String)>> {
        PostgresStore::ui_session_realms(self, now).await
    }

    async fn delete_ui_session(&self, id: &str) -> StoreResult<bool> {
        PostgresStore::delete_ui_session(self, id).await
    }

    async fn prune_ui_sessions(&self, now: time::OffsetDateTime) -> StoreResult<u64> {
        PostgresStore::prune_ui_sessions(self, now).await
    }

    async fn take_rate_token(
        &self,
        take: &crate::store::RateTake<'_>,
    ) -> StoreResult<crate::store::RateTaken> {
        PostgresStore::take_rate_token(self, take).await
    }

    async fn create_admin_grant(
        &self,
        row: &crate::store::AdminGrantRow,
        device_hash: &str,
        user_code_hash: &str,
    ) -> StoreResult<()> {
        PostgresStore::create_admin_grant(self, row, device_hash, user_code_hash).await
    }

    async fn pending_admin_grant(
        &self,
        user_code_hash: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::AdminGrantRow>> {
        PostgresStore::pending_admin_grant(self, user_code_hash, now).await
    }

    async fn decide_admin_grant(
        &self,
        id: uuid::Uuid,
        approve: bool,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::decide_admin_grant(self, id, approve, now).await
    }

    async fn poll_admin_grant(
        &self,
        device_hash: &str,
        grant_hash: &str,
        grant_expires_at: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<crate::store::AdminGrantPolled> {
        PostgresStore::poll_admin_grant(self, device_hash, grant_hash, grant_expires_at, now).await
    }

    async fn admin_grant_purpose(
        &self,
        grant_hash: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        PostgresStore::admin_grant_purpose(self, grant_hash, now).await
    }

    async fn set_github_token_expiry(
        &self,
        expiry: Option<(time::OffsetDateTime, &str)>,
    ) -> StoreResult<bool> {
        PostgresStore::set_github_token_expiry(self, expiry).await
    }

    async fn session_billing(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, crate::domain::Billing)>> {
        PostgresStore::session_billing(self, sessions).await
    }

    // ---- limits ----

    async fn record_account_limits(&self, r: &crate::store::LimitReport) -> StoreResult<u32> {
        PostgresStore::record_account_limits(self, r).await
    }

    async fn account_limits(
        &self,
        host: Option<&str>,
    ) -> StoreResult<Vec<crate::store::AccountLimit>> {
        PostgresStore::account_limits(self, host).await
    }

    async fn session_accounts(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, crate::store::AccountKey)>> {
        PostgresStore::session_accounts(self, sessions).await
    }

    async fn sweep_account_limits(&self, before: OffsetDateTime) -> StoreResult<u64> {
        PostgresStore::sweep_account_limits(self, before).await
    }

    async fn record_limit_stop(
        &self,
        r: &crate::store::LimitStopReport,
    ) -> StoreResult<crate::store::LimitWait> {
        PostgresStore::record_limit_stop(self, r).await
    }

    async fn limit_waits_for_session(
        &self,
        session: SessionId,
    ) -> StoreResult<Vec<crate::store::LimitWait>> {
        PostgresStore::limit_waits_for_session(self, session).await
    }

    async fn cancel_limit_continue(
        &self,
        session: SessionId,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::cancel_limit_continue(self, session, id, now).await
    }

    async fn due_limit_continues(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::LimitWait>> {
        PostgresStore::due_limit_continues(self, now, limit).await
    }

    async fn claim_limit_continue(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool> {
        PostgresStore::claim_limit_continue(self, id, now).await
    }

    async fn mark_limit_continue_sent(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool> {
        PostgresStore::mark_limit_continue_sent(self, id, now).await
    }

    // ---- metrics ----

    async fn record_delivery_merge(&self, w: &DeliveryMergeWrite<'_>) -> StoreResult<()> {
        PostgresStore::record_delivery_merge(self, w).await
    }

    async fn delivery_merge_hunks(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Vec<DeliveryMergeHunkRange>> {
        PostgresStore::delivery_merge_hunks(self, repo, number).await
    }

    async fn delivery_merge(&self, repo: &str, number: i64) -> StoreResult<Option<DeliveryMerge>> {
        PostgresStore::delivery_merge(self, repo, number).await
    }

    async fn velocity_merges(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<crate::store::VelocityMerge>> {
        PostgresStore::velocity_merges(self, filter).await
    }

    async fn feature_flow(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<crate::store::FeatureFlow>> {
        PostgresStore::feature_flow(self, filter).await
    }

    async fn wip_spans(&self, filter: &DeliveryMergeFilter) -> StoreResult<Vec<TaskSpan>> {
        PostgresStore::wip_spans(self, filter).await
    }

    async fn release_cadence(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<crate::store::ReleaseCadence> {
        PostgresStore::release_cadence(self, filter).await
    }

    async fn merge_queue_events(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<crate::store::MergeQueueEvent>> {
        PostgresStore::merge_queue_events(self, filter).await
    }

    async fn record_merge_queue_event(
        &self,
        w: &crate::store::MergeQueueEventWrite<'_>,
    ) -> StoreResult<bool> {
        PostgresStore::record_merge_queue_event(self, w).await
    }

    async fn delivery_merge_outcomes(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeOutcome>> {
        PostgresStore::delivery_merge_outcomes(self, filter).await
    }

    async fn delivery_merge_outcomes_by_project(
        &self,
        since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<Vec<(ProjectId, MergeOutcome)>> {
        PostgresStore::delivery_merge_outcomes_by_project(self, since, until).await
    }

    async fn delivery_followup_days(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<super::FollowupDay>> {
        PostgresStore::delivery_followup_days(self, filter).await
    }

    async fn process_metrics(&self, filter: &ProcessMetricsFilter) -> StoreResult<ProcessMetrics> {
        PostgresStore::process_metrics(self, filter).await
    }

    async fn record_ready_wait(&self, w: &ReadyWaitWrite<'_>) -> StoreResult<bool> {
        PostgresStore::record_ready_wait(self, w).await
    }

    async fn task_spans(&self, task: TaskId) -> StoreResult<Vec<TaskSpan>> {
        PostgresStore::task_spans(self, task).await
    }
    async fn backfill_task_spans(
        &self,
        limit: u32,
        now: OffsetDateTime,
    ) -> StoreResult<SpanBackfill> {
        PostgresStore::backfill_task_spans(self, limit, now).await
    }

    async fn task_spans_page(&self, q: &crate::store::SpanPage<'_>) -> StoreResult<Vec<TaskSpan>> {
        PostgresStore::task_spans_page(self, q).await
    }

    async fn task_delivery_waits(&self, task: TaskId) -> StoreResult<Vec<DeliveryWait>> {
        PostgresStore::task_delivery_waits(self, task).await
    }

    async fn delivery_wait_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<WaitSample>> {
        PostgresStore::delivery_wait_samples(self, filter).await
    }

    async fn process_metrics_raw(
        &self,
        filter: &ProcessMetricsFilter,
    ) -> StoreResult<ProcessMetrics> {
        PostgresStore::process_metrics_raw(self, filter).await
    }

    async fn push_to_deploy_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<FlowSample>> {
        PostgresStore::push_to_deploy_samples(self, filter).await
    }

    async fn metrics_counts(
        &self,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
    ) -> StoreResult<crate::store::MetricsCounts> {
        PostgresStore::metrics_counts(self, now, live_since).await
    }

    async fn db_stats(&self, table_rows: bool) -> StoreResult<crate::store::DbStats> {
        PostgresStore::db_stats(self, table_rows).await
    }

    fn forget_identity(&self) {}

    fn observe_pool_acquire(&self, observer: crate::store::AcquireObserver) {
        PostgresStore::observe_pool_acquire(self, observer);
    }

    async fn archive_schema(&self) -> StoreResult<super::archive::ArchiveSchema> {
        PostgresStore::archive_schema(self).await
    }

    async fn sqlite_backup_into(&self, dest: &std::path::Path) -> StoreResult<()> {
        PostgresStore::sqlite_backup_into(self, dest).await
    }

    async fn archive_counts(&self) -> StoreResult<std::collections::BTreeMap<String, u64>> {
        PostgresStore::archive_counts(self).await
    }

    async fn archive_export(&self, sink: &mut dyn super::archive::ArchiveSink) -> StoreResult<()> {
        PostgresStore::archive_export(self, sink).await
    }

    async fn archive_import(
        &self,
        plan: &super::archive::ImportPlan,
        source: &mut dyn super::archive::ArchiveSource,
    ) -> StoreResult<super::archive::ImportOutcome> {
        PostgresStore::archive_import(self, plan, source).await
    }

    // ---- session handoff ----

    async fn create_handoff(&self, h: &super::NewHandoff) -> StoreResult<Option<super::Handoff>> {
        PostgresStore::create_handoff(self, h).await
    }

    async fn handoffs_of_sessions(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<crate::store::Handoff>> {
        PostgresStore::handoffs_of_sessions(self, sessions).await
    }

    async fn live_handoff(&self, session: SessionId) -> StoreResult<Option<super::Handoff>> {
        PostgresStore::live_handoff(self, session).await
    }

    async fn get_handoff(
        &self,
        id: crate::domain::HandoffId,
    ) -> StoreResult<Option<super::Handoff>> {
        PostgresStore::get_handoff(self, id).await
    }

    async fn transition_handoff(
        &self,
        id: crate::domain::HandoffId,
        from: &[crate::domain::HandoffState],
        c: &super::HandoffChange<'_>,
    ) -> StoreResult<Option<super::Handoff>> {
        PostgresStore::transition_handoff(self, id, from, c).await
    }

    async fn list_handoffs(&self, q: &super::HandoffQuery) -> StoreResult<Vec<super::Handoff>> {
        PostgresStore::list_handoffs(self, q).await
    }

    async fn due_handoffs(
        &self,
        composing_before: OffsetDateTime,
        resetting_before: OffsetDateTime,
    ) -> StoreResult<Vec<super::Handoff>> {
        PostgresStore::due_handoffs(self, composing_before, resetting_before).await
    }

    async fn handoff_tick_due(&self, consumed_since: OffsetDateTime) -> StoreResult<bool> {
        PostgresStore::handoff_tick_due(self, consumed_since).await
    }

    async fn record_runtime(&self, r: &super::RuntimeReport<'_>) -> StoreResult<()> {
        PostgresStore::record_runtime(self, r).await
    }

    async fn session_runtime(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<super::SessionRuntime>> {
        PostgresStore::session_runtime(self, sessions).await
    }

    async fn rekey_match(&self, m: &super::RekeyMatch<'_>) -> StoreResult<Option<super::Handoff>> {
        PostgresStore::rekey_match(self, m).await
    }

    async fn rekey_session(
        &self,
        from: SessionId,
        to: SessionId,
        handoff: crate::domain::HandoffId,
        trigger: crate::domain::HandoffTrigger,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::RekeyOutcome>> {
        PostgresStore::rekey_session(self, from, to, handoff, trigger, now).await
    }

    async fn retarget_handoff(
        &self,
        id: crate::domain::HandoffId,
        from: SessionId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::Handoff>> {
        PostgresStore::retarget_handoff(self, id, from, to, now).await
    }

    async fn consume_handoff(
        &self,
        id: crate::domain::HandoffId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::Handoff>> {
        PostgresStore::consume_handoff(self, id, to, now).await
    }

    async fn enqueue_engine_work(
        &self,
        w: &super::NewEngineWork<'_>,
    ) -> StoreResult<super::EngineWork> {
        PostgresStore::enqueue_engine_work(self, w).await
    }

    async fn claim_engine_work(
        &self,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<super::EngineWork>> {
        PostgresStore::claim_engine_work(self, now, lease_for).await
    }

    async fn finish_engine_work(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: super::WorkEnd<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::finish_engine_work(self, id, lease_token, end, now).await
    }

    async fn engine_work(&self, key: &super::PrKey) -> StoreResult<Option<super::EngineWork>> {
        PostgresStore::engine_work(self, key).await
    }

    async fn next_engine_work_due(&self) -> StoreResult<Option<time::OffsetDateTime>> {
        PostgresStore::next_engine_work_due(self).await
    }

    async fn upsert_pr_snapshot(&self, s: &super::SnapshotWrite<'_>) -> StoreResult<bool> {
        PostgresStore::upsert_pr_snapshot(self, s).await
    }

    async fn insert_pr_snapshot(&self, s: &super::SnapshotWrite<'_>) -> StoreResult<bool> {
        PostgresStore::insert_pr_snapshot(self, s).await
    }

    async fn replace_pr_snapshot(
        &self,
        s: &super::SnapshotWrite<'_>,
        expected_revision: i64,
    ) -> StoreResult<bool> {
        PostgresStore::replace_pr_snapshot(self, s, expected_revision).await
    }

    async fn write_pr_snapshot_merge(
        &self,
        s: &super::SnapshotWrite<'_>,
        expected_revision: Option<i64>,
        merge: Option<&DeliveryMergeWrite<'_>>,
    ) -> StoreResult<bool> {
        PostgresStore::write_pr_snapshot_merge(self, s, expected_revision, merge).await
    }

    async fn record_patch_drift(&self, rows: &[super::PatchDriftWrite<'_>]) -> StoreResult<()> {
        PostgresStore::record_patch_drift(self, rows).await
    }

    async fn patch_drift(&self, since: time::Date) -> StoreResult<Vec<super::PatchDriftRow>> {
        PostgresStore::patch_drift(self, since).await
    }

    async fn prune_patch_drift(&self, before: time::Date) -> StoreResult<u64> {
        PostgresStore::prune_patch_drift(self, before).await
    }

    async fn pr_snapshot(&self, key: &super::PrKey) -> StoreResult<Option<super::StoredSnapshot>> {
        PostgresStore::pr_snapshot(self, key).await
    }

    async fn pr_snapshots(&self, keys: &[super::PrKey]) -> StoreResult<Vec<super::StoredSnapshot>> {
        PostgresStore::pr_snapshots(self, keys).await
    }

    async fn repo_pr_snapshots(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<super::StoredSnapshot>> {
        PostgresStore::repo_pr_snapshots(self, forge, host, repo_path).await
    }

    async fn mark_pr_gone(&self, key: &super::PrKey, at: time::OffsetDateTime) -> StoreResult<()> {
        PostgresStore::mark_pr_gone(self, key, at).await
    }

    async fn clear_found_prs(&self, forge: &str, host: &str, repo_path: &str) -> StoreResult<u64> {
        PostgresStore::clear_found_prs(self, forge, host, repo_path).await
    }

    async fn repo_prs_gone(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<(i64, time::OffsetDateTime)>> {
        PostgresStore::repo_prs_gone(self, forge, host, repo_path).await
    }

    async fn open_snapshots_by_branch(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
        branch: &str,
        side: super::BranchSide,
    ) -> StoreResult<Vec<super::StoredSnapshot>> {
        PostgresStore::open_snapshots_by_branch(self, forge, host, repo_path, branch, side).await
    }

    async fn prune_engine_log(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<super::EnginePruned> {
        PostgresStore::prune_engine_log(self, before, batch).await
    }

    async fn record_engine_action(
        &self,
        w: &super::EngineActionWrite<'_>,
    ) -> StoreResult<super::EngineAction> {
        PostgresStore::record_engine_action(self, w).await
    }

    async fn engine_action_done(&self, idempotency_key: &str) -> StoreResult<bool> {
        PostgresStore::engine_action_done(self, idempotency_key).await
    }

    async fn list_engine_actions(
        &self,
        f: &super::EngineActionFilter,
    ) -> StoreResult<Vec<super::EngineAction>> {
        PostgresStore::list_engine_actions(self, f).await
    }

    async fn engine_dequeue_removal_counts_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<super::EngineDequeueReasonCount>> {
        PostgresStore::engine_dequeue_removal_counts_since(self, since).await
    }

    async fn repeated_dequeues_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<super::RepeatedDequeue>> {
        PostgresStore::repeated_dequeues_since(self, since).await
    }

    async fn latest_engine_actions_for_task(
        &self,
        task: uuid::Uuid,
    ) -> StoreResult<Vec<super::EngineAction>> {
        PostgresStore::latest_engine_actions_for_task(self, task).await
    }

    async fn put_engine_mark(&self, m: &super::EngineMarkWrite<'_>) -> StoreResult<bool> {
        PostgresStore::put_engine_mark(self, m).await
    }

    async fn put_engine_mark_and_enqueue(
        &self,
        marks: &[super::EngineMarkWrite<'_>],
        w: &super::NewEngineWork<'_>,
    ) -> StoreResult<()> {
        PostgresStore::put_engine_mark_and_enqueue(self, marks, w).await
    }

    async fn put_engine_mark_capped(
        &self,
        m: &super::EngineMarkWrite<'_>,
        rules: &[&str],
        cap: i64,
    ) -> StoreResult<bool> {
        PostgresStore::put_engine_mark_capped(self, m, rules, cap).await
    }

    async fn update_engine_mark(&self, m: &super::EngineMarkWrite<'_>) -> StoreResult<bool> {
        PostgresStore::update_engine_mark(self, m).await
    }

    async fn merge_engine_mark(&self, m: &super::EngineMarkWrite<'_>) -> StoreResult<()> {
        PostgresStore::merge_engine_mark(self, m).await
    }

    async fn engine_marks(&self, key: &super::PrKey) -> StoreResult<Vec<super::EngineMark>> {
        PostgresStore::engine_marks(self, key).await
    }

    async fn latest_engine_actions_of_rule(
        &self,
        rule: &str,
        keys: &[super::PrKey],
    ) -> StoreResult<Vec<super::EngineAction>> {
        PostgresStore::latest_engine_actions_of_rule(self, rule, keys).await
    }

    async fn engine_marks_of_rule(
        &self,
        rule: &str,
        keys: &[super::PrKey],
    ) -> StoreResult<Vec<super::EngineMark>> {
        PostgresStore::engine_marks_of_rule(self, rule, keys).await
    }

    async fn live_task_marks(
        &self,
        rule: &str,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<super::EngineMark>> {
        PostgresStore::live_task_marks(self, rule, forge, host, repo_path).await
    }

    async fn ended_followup_prs(&self) -> StoreResult<Vec<(TaskId, super::PrKey)>> {
        PostgresStore::ended_followup_prs(self).await
    }

    async fn claim_engine_send(
        &self,
        c: &super::EngineSendClaim<'_>,
    ) -> StoreResult<super::SendClaim> {
        PostgresStore::claim_engine_send(self, c).await
    }

    async fn finish_engine_send(&self, f: &super::EngineSendFinish<'_>) -> StoreResult<bool> {
        PostgresStore::finish_engine_send(self, f).await
    }

    async fn seed_engine_send(&self, s: &super::EngineSendSeed<'_>) -> StoreResult<bool> {
        PostgresStore::seed_engine_send(self, s).await
    }

    async fn engine_send(&self, send_key: &str) -> StoreResult<Option<super::EngineSend>> {
        PostgresStore::engine_send(self, send_key).await
    }

    async fn upsert_shadow_diff(
        &self,
        d: &super::ShadowDiffWrite<'_>,
    ) -> StoreResult<super::ShadowDiff> {
        PostgresStore::upsert_shadow_diff(self, d).await
    }

    async fn list_shadow_diffs(
        &self,
        f: &super::ShadowDiffFilter,
    ) -> StoreResult<Vec<super::ShadowDiff>> {
        PostgresStore::list_shadow_diffs(self, f).await
    }

    async fn record_engine_observation(
        &self,
        o: &super::NewEngineObservation<'_>,
    ) -> StoreResult<()> {
        PostgresStore::record_engine_observation(self, o).await
    }

    async fn finish_engine_work_logged(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: super::WorkEnd<'_>,
        now: OffsetDateTime,
        log: &super::NewEngineObservation<'_>,
    ) -> StoreResult<bool> {
        PostgresStore::finish_engine_work_logged(self, id, lease_token, end, now, Some(log)).await
    }

    async fn latest_engine_observations(&self) -> StoreResult<Vec<super::EngineObservation>> {
        PostgresStore::latest_engine_observations(self).await
    }

    async fn record_engine_pass(&self, pass: &super::EnginePass) -> StoreResult<()> {
        PostgresStore::record_engine_pass(self, pass).await
    }

    async fn last_engine_pass(&self) -> StoreResult<Option<super::EnginePass>> {
        PostgresStore::last_engine_pass(self).await
    }

    async fn engine_observation_tally(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<super::ObservationTally>> {
        PostgresStore::engine_observation_tally(self, since).await
    }

    async fn list_engine_work(&self, limit: u32) -> StoreResult<Vec<super::EngineWork>> {
        PostgresStore::list_engine_work(self, limit).await
    }

    async fn engine_snapshot_counts(&self) -> StoreResult<Vec<super::RepoSnapshotCount>> {
        PostgresStore::engine_snapshot_counts(self).await
    }

    async fn put_forge_credential(
        &self,
        c: &super::NewForgeCredential<'_>,
    ) -> StoreResult<super::ForgeCredentialInfo> {
        PostgresStore::put_forge_credential(self, c).await
    }

    async fn forge_credential_sealed(
        &self,
        forge: &str,
        host: &str,
        kind: super::ForgeCredentialKind,
        purpose: super::CredentialPurpose,
    ) -> StoreResult<Option<super::SealedForgeCredential>> {
        PostgresStore::forge_credential_sealed(self, forge, host, kind, purpose).await
    }

    async fn list_forge_credentials(&self) -> StoreResult<Vec<super::ForgeCredentialInfo>> {
        PostgresStore::list_forge_credentials(self).await
    }

    async fn set_forge_credential_status(
        &self,
        id: uuid::Uuid,
        status: super::ForgeCredentialStatus,
        reason: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::set_forge_credential_status(self, id, status, reason, now).await
    }

    async fn touch_forge_credential(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<()> {
        PostgresStore::touch_forge_credential(self, id, now).await
    }

    async fn upsert_forge_account(
        &self,
        a: &super::ForgeAccountWrite<'_>,
    ) -> StoreResult<super::ForgeAccount> {
        PostgresStore::upsert_forge_account(self, a).await
    }

    async fn list_forge_accounts(
        &self,
        forge: &str,
        host: &str,
    ) -> StoreResult<Vec<super::ForgeAccount>> {
        PostgresStore::list_forge_accounts(self, forge, host).await
    }

    async fn set_forge_account_status(
        &self,
        forge: &str,
        host: &str,
        external_id: &str,
        status: super::AccountStatus,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::set_forge_account_status(self, forge, host, external_id, status, now).await
    }

    async fn put_config_snapshot(&self, x: &ConfigSnapshotWrite) -> StoreResult<ConfigSnapshot> {
        PostgresStore::put_config_snapshot(self, x).await
    }
    async fn put_config_blob(&self, x: &ConfigBlobWrite) -> StoreResult<()> {
        PostgresStore::put_config_blob(self, x).await
    }
    async fn apply_config_snapshot(
        &self,
        snapshot: &ConfigSnapshotWrite,
        replaces: Option<uuid::Uuid>,
        supersede: Option<&str>,
        changes: &[PendingChangeWrite],
        fence: Option<&str>,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        PostgresStore::apply_config_snapshot(self, snapshot, replaces, supersede, changes, fence)
            .await
    }
    async fn live_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        PostgresStore::live_config_snapshots(self).await
    }
    async fn open_pending_changes(&self) -> StoreResult<Vec<PendingChange>> {
        PostgresStore::open_pending_changes(self).await
    }
    async fn approve_pending_change(
        &self,
        id: uuid::Uuid,
        actor: &str,
        snapshot: &ConfigSnapshotWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<bool> {
        PostgresStore::approve_pending_change(self, id, actor, snapshot, replaces).await
    }
    async fn refused_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        PostgresStore::refused_config_snapshots(self).await
    }
    async fn put_snapshot_file(&self, x: &SnapshotFileWrite) -> StoreResult<()> {
        PostgresStore::put_snapshot_file(self, x).await
    }
    async fn create_pending_change(&self, x: &PendingChangeWrite) -> StoreResult<PendingChange> {
        PostgresStore::create_pending_change(self, x).await
    }
    async fn replace_pending_change(
        &self,
        x: &PendingChangeWrite,
        replace: &crate::store::PendingChangeReplace,
    ) -> StoreResult<Option<PendingChange>> {
        PostgresStore::replace_pending_change(self, x, replace).await
    }
    async fn find_pending_change(
        &self,
        kind: &str,
        subject: &str,
    ) -> StoreResult<Option<PendingChange>> {
        PostgresStore::find_pending_change(self, kind, subject).await
    }
    async fn decide_pending_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
    ) -> StoreResult<PendingChange> {
        PostgresStore::decide_pending_change(self, id, state, actor, now).await
    }
    async fn approve_extension_config_change(
        &self,
        review: &ExtensionConfigReviewWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<()> {
        PostgresStore::approve_extension_config_change(self, review, replaces).await
    }
    async fn approve_registry_config_change(
        &self,
        review: &RegistryConfigReviewWrite,
    ) -> StoreResult<()> {
        PostgresStore::approve_registry_config_change(self, review).await
    }
    async fn put_extension_registry(
        &self,
        x: &ExtensionRegistryWrite,
    ) -> StoreResult<ExtensionRegistry> {
        PostgresStore::put_extension_registry(self, x).await
    }
    async fn list_extension_registries(&self) -> StoreResult<Vec<ExtensionRegistry>> {
        PostgresStore::list_extension_registries(self).await
    }
    async fn latest_config_snapshot(
        &self,
        source_id: uuid::Uuid,
        commit_sha: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        PostgresStore::latest_config_snapshot(self, source_id, commit_sha).await
    }
    async fn registry_entry_read(
        &self,
        source_id: uuid::Uuid,
        name: &str,
        version: &str,
        checksum: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        PostgresStore::registry_entry_read(self, source_id, name, version, checksum).await
    }
    async fn publish_registry_read(
        &self,
        read: &super::RegistryReadWrite,
    ) -> StoreResult<super::RegistryReadOutcome> {
        PostgresStore::publish_registry_read(self, read).await
    }
    async fn update_extension_registry(
        &self,
        id: uuid::Uuid,
        commit_sha: Option<&str>,
        state: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<ExtensionRegistry>> {
        PostgresStore::update_extension_registry(self, id, commit_sha, state, now).await
    }
    async fn put_config_binding(
        &self,
        x: &super::ConfigBindingWrite,
    ) -> StoreResult<super::ConfigBinding> {
        PostgresStore::put_config_binding(self, x).await
    }
    async fn get_config_binding(&self) -> StoreResult<Option<super::ConfigBinding>> {
        PostgresStore::get_config_binding(self).await
    }
    async fn queue_config_sync(
        &self,
        repo: &str,
        branch: &str,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::queue_config_sync(self, repo, branch, commit, now).await
    }
    async fn claim_config_sync(
        &self,
        token: &str,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::ConfigBinding>> {
        PostgresStore::claim_config_sync(self, token, until, now).await
    }
    async fn finish_config_sync(
        &self,
        token: &str,
        seen: Option<&str>,
        synced: Option<&str>,
        error: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::finish_config_sync(self, token, seen, synced, error, now).await
    }
    async fn queue_project_config_sync(
        &self,
        project: ProjectId,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::queue_project_config_sync(self, project, commit, now).await
    }
    async fn claim_project_config_syncs(
        &self,
        projects: &[ProjectId],
        limit: u32,
        stale_before: OffsetDateTime,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        PostgresStore::claim_project_config_syncs(self, projects, limit, stale_before, until, now)
            .await
    }
    async fn finish_project_config_sync(
        &self,
        finish: &super::ProjectConfigSyncFinish,
    ) -> StoreResult<bool> {
        PostgresStore::finish_project_config_sync(self, finish).await
    }
    async fn project_config_sync_error(&self, project: ProjectId) -> StoreResult<Option<String>> {
        PostgresStore::project_config_sync_error(self, project).await
    }
    async fn record_source_poll(&self, poll: &crate::store::SourcePollWrite) -> StoreResult<bool> {
        PostgresStore::record_source_poll(self, poll).await
    }
    async fn decide_source_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
        apply: Option<&crate::store::SourceMove>,
    ) -> StoreResult<bool> {
        PostgresStore::decide_source_change(self, id, state, actor, now, apply).await
    }
    async fn put_source(&self, x: &AgentSourceWrite) -> StoreResult<AgentSource> {
        PostgresStore::put_source(self, x).await
    }
    async fn put_source_guarded(
        &self,
        x: &AgentSourceWrite,
        expect_rev: &str,
        expect_policy: &str,
    ) -> StoreResult<AgentSource> {
        PostgresStore::put_source_guarded(self, x, expect_rev, expect_policy).await
    }
    async fn list_sources(&self) -> StoreResult<Vec<AgentSource>> {
        PostgresStore::list_sources(self).await
    }
    async fn set_source_facts(
        &self,
        id: uuid::Uuid,
        license: Option<&str>,
        behind: Option<(i64, &str)>,
    ) -> StoreResult<()> {
        PostgresStore::set_source_facts(self, id, license, behind).await
    }
    async fn remove_source(&self, id: uuid::Uuid) -> StoreResult<()> {
        PostgresStore::remove_source(self, id).await
    }
    async fn set_source_auto_install(&self, id: uuid::Uuid, on: bool) -> StoreResult<bool> {
        PostgresStore::set_source_auto_install(self, id, on).await
    }
    async fn set_source_applies_to(
        &self,
        id: uuid::Uuid,
        applies_to: &serde_json::Value,
    ) -> StoreResult<bool> {
        PostgresStore::set_source_applies_to(self, id, applies_to).await
    }
    async fn set_source_disable(
        &self,
        project: uuid::Uuid,
        kind: &str,
        target: &str,
        disabled: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::set_source_disable(self, project, kind, target, disabled, now).await
    }
    async fn source_disables(&self, project: uuid::Uuid) -> StoreResult<Vec<SourceDisable>> {
        PostgresStore::source_disables(self, project).await
    }
    async fn replace_plugin_installs(
        &self,
        report: &crate::store::PluginInstallReport,
    ) -> StoreResult<()> {
        PostgresStore::replace_plugin_installs(self, report).await
    }
    async fn list_plugin_installs(&self) -> StoreResult<Vec<crate::store::PluginInstall>> {
        PostgresStore::list_plugin_installs(self).await
    }
    async fn put_plugin_answer(&self, answer: &crate::store::PluginAnswer) -> StoreResult<()> {
        PostgresStore::put_plugin_answer(self, answer).await
    }
    async fn plugin_answers(
        &self,
        host: &str,
        harness: &str,
    ) -> StoreResult<Vec<crate::store::PluginAnswer>> {
        PostgresStore::plugin_answers(self, host, harness).await
    }
    async fn list_plugin_answers(&self) -> StoreResult<Vec<crate::store::PluginAnswer>> {
        PostgresStore::list_plugin_answers(self).await
    }
    async fn delete_plugin_answer(&self, key: &crate::store::PluginAnswerKey) -> StoreResult<bool> {
        PostgresStore::delete_plugin_answer(self, key).await
    }
    async fn put_extension_approval(&self, x: &ExtensionApprovalWrite) -> StoreResult<()> {
        PostgresStore::put_extension_approval(self, x).await
    }
    async fn extension_approvals(
        &self,
        project_id: uuid::Uuid,
    ) -> StoreResult<Vec<ExtensionApproval>> {
        PostgresStore::extension_approvals(self, project_id).await
    }
    async fn all_extension_approvals(&self) -> StoreResult<Vec<ExtensionApproval>> {
        PostgresStore::all_extension_approvals(self).await
    }
    async fn event_sinks(&self) -> StoreResult<Vec<EventSink>> {
        PostgresStore::event_sinks(self).await
    }
    async fn claim_event_sink(&self, claim: &EventSinkClaim) -> StoreResult<Option<EventSink>> {
        PostgresStore::claim_event_sink(self, claim).await
    }
    async fn settle_event_sink(&self, settle: &EventSinkSettle) -> StoreResult<bool> {
        PostgresStore::settle_event_sink(self, settle).await
    }
    async fn set_registry_secret(
        &self,
        id: uuid::Uuid,
        sealed: &[u8],
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::set_registry_secret(self, id, sealed, now).await
    }
    async fn registry_secret(&self, id: uuid::Uuid) -> StoreResult<Option<Vec<u8>>> {
        PostgresStore::registry_secret(self, id).await
    }
    async fn pin_extension_tools(
        &self,
        key: &crate::store::ExtensionKey,
        tools_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        PostgresStore::pin_extension_tools(self, key, tools_hash, now).await
    }
    async fn append_extension_audit(&self, x: &ExtensionAuditWrite) -> StoreResult<()> {
        PostgresStore::append_extension_audit(self, x).await
    }
    async fn extension_audit(&self, limit: u32) -> StoreResult<Vec<ExtensionAudit>> {
        PostgresStore::extension_audit(self, limit).await
    }

    async fn claim_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::claim_webhook_delivery(self, forge, host, delivery_id, now).await
    }

    async fn finish_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        PostgresStore::finish_webhook_delivery(self, forge, host, delivery_id, now).await
    }

    async fn enqueue_webhook_delivery(&self, w: &super::WebhookEnqueue<'_>) -> StoreResult<bool> {
        PostgresStore::enqueue_webhook_delivery(self, w).await
    }

    async fn claim_webhook_deliveries(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<super::QueuedWebhook>> {
        PostgresStore::claim_webhook_deliveries(self, now, limit).await
    }

    async fn renew_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::renew_webhook_delivery(self, forge, host, delivery_id, attempts, now).await
    }

    async fn settle_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        settle: &super::WebhookSettle,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        PostgresStore::settle_webhook_delivery(
            self,
            forge,
            host,
            delivery_id,
            attempts,
            settle,
            now,
        )
        .await
    }

    async fn record_webhook(&self, r: &super::WebhookRecord<'_>) -> StoreResult<()> {
        PostgresStore::add_webhook_health(self, &[super::WebhookHealthRow::of(r)]).await
    }

    async fn add_webhook_health(&self, rows: &[super::WebhookHealthRow]) -> StoreResult<()> {
        PostgresStore::add_webhook_health(self, rows).await
    }

    async fn webhook_health(
        &self,
        forge: &str,
        since: time::Date,
    ) -> StoreResult<Vec<super::WebhookHealthRow>> {
        PostgresStore::webhook_health(self, forge, since).await
    }

    async fn prune_webhook_log(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        PostgresStore::prune_webhook_log(self, before, batch).await
    }
}

#[cfg(test)]
mod pool_options_tests {
    use super::pg_pool_options;
    use crate::store::DatabasePoolOptions;

    #[test]
    fn postgres_pool_size_preserves_default_and_accepts_override() {
        let default = pg_pool_options(&DatabasePoolOptions::default());
        assert_eq!(default.get_max_connections(), 10);
        assert_eq!(default.get_min_connections(), 0);
        assert_eq!(
            default.get_idle_timeout(),
            Some(std::time::Duration::from_secs(600))
        );
        let tuned = pg_pool_options(&DatabasePoolOptions {
            max_connections: Some(6),
            min_connections: Some(2),
            idle_timeout_secs: Some(45),
            ..DatabasePoolOptions::default()
        });
        assert_eq!(tuned.get_max_connections(), 6);
        assert_eq!(tuned.get_min_connections(), 2);
        assert_eq!(
            tuned.get_idle_timeout(),
            Some(std::time::Duration::from_secs(45))
        );
    }

    #[cfg(feature = "pg-tests")]
    #[tokio::test]
    async fn postgres_runtime_pool_disables_jit() {
        use sqlx::postgres::PgConnectOptions;
        let url = std::env::var("AXL_TEST_PG_URL")
            .expect("AXL_TEST_PG_URL must be set when running with --features pg-tests");
        let connect: PgConnectOptions = url.parse().expect("parse AXL_TEST_PG_URL");
        let pool = pg_pool_options(&DatabasePoolOptions::default())
            .connect_with(connect.options([("jit", "on")]))
            .await
            .expect("connect");
        // Two connections at once, so each is its own physical connection.
        let mut first = pool.acquire().await.expect("first connection");
        let mut second = pool.acquire().await.expect("second connection");
        for conn in [&mut first, &mut second] {
            let jit: String = sqlx::query_scalar("SHOW jit")
                .fetch_one(&mut **conn)
                .await
                .expect("SHOW jit");
            assert_eq!(jit, "off");
        }
    }
}
