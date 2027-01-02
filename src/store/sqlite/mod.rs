//! `Store` on SQLite. Ids are stored as hyphenated UUID text and timestamps as fixed-width
//! UTC RFC3339 text (see `ts`), so both compare correctly in SQL.
//!
//! `impl Store` below only delegates: each method lives with its area in `<area>.rs` as an
//! inherent method of the same name, and helpers more than one area uses are in `common.rs`.

use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use time::{Duration as TimeDuration, OffsetDateTime};

use super::DatabasePoolOptions;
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
mod leader;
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
mod ci_episodes;
mod plan_auto;
mod plugin_installs;
mod projects;
mod registry;
mod reservations;
mod review_jobs;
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

pub use messages::{
    human_attention_sql, human_inbox_sql, human_unread_sql, urgent_attention_tasks_sql,
};
pub use tasks::{count_tasks_sql, list_tasks_sql};

/// A `Store` bound to the database's one scope. It reaches the database only through
/// `ScopedPool`.
pub struct SqliteStore {
    db: ScopedPool,
}

impl SqliteStore {
    /// Opens (creating if missing) the database at `url` and runs migrations.
    /// In-memory URLs get a single, never-recycled connection so the data survives.
    pub async fn connect(url: &str) -> StoreResult<Self> {
        Self::connect_with_options(url, DatabasePoolOptions::default()).await
    }

    /// Opens SQLite with the runtime pool settings. In-memory databases remain pinned to one
    /// connection; the configured pool size applies to file-backed databases.
    pub async fn connect_with_options(
        url: &str,
        options: DatabasePoolOptions,
    ) -> StoreResult<Self> {
        let in_memory = url.contains(":memory:") || url.contains("mode=memory");
        let mut opts = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(u64::from(
                options.sqlite_busy_timeout_secs,
            )));
        let pool = sqlite_pool_options(in_memory, &options);
        if !in_memory {
            opts = opts.journal_mode(SqliteJournalMode::Wal);
        }
        // Locked from the connect on: switching a new file to WAL races another process too.
        let _lock =
            super::migrate::lock_sqlite_file(opts.get_filename(), super::migrate::to_stderr).await;
        Self::from_pool_locked(pool.connect_with(opts).await?).await
    }

    /// Wraps an existing pool, runs migrations and binds the database's `default` scope.
    pub async fn from_pool(pool: SqlitePool) -> StoreResult<Self> {
        // sqlx's SQLite migrator does not lock: another process opening the same file
        // (`axl token create` while `axl serve` migrates) would race it.
        let filename = pool.connect_options().get_filename().to_path_buf();
        let _lock = super::migrate::lock_sqlite_file(&filename, super::migrate::to_stderr).await;
        Self::from_pool_locked(pool).await
    }

    /// `from_pool` under the migration lock the caller holds.
    async fn from_pool_locked(pool: SqlitePool) -> StoreResult<Self> {
        {
            let mut conn = pool.acquire().await?;
            super::migrate::run_logged(
                &super::migrate::SQLITE,
                &mut *conn,
                super::migrate::MigrationLock::Take,
                super::migrate::to_stderr,
            )
            .await?;
        }
        // The scope this store binds: the database's `default` scope (unscoped read, before
        // any handle exists).
        let scope: Option<String> =
            sqlx::query_scalar("SELECT id FROM scopes /* unscoped: the scopes */ WHERE name = ?1")
                .bind(DEFAULT_SCOPE_NAME)
                .fetch_optional(&pool)
                .await?;
        let scope = scope.ok_or(super::StoreError::NotFound("scope"))?;
        Ok(Self {
            db: ScopedPool::new(pool, common::uuid_of(&scope)?),
        })
    }
}

fn sqlite_pool_options(in_memory: bool, options: &DatabasePoolOptions) -> SqlitePoolOptions {
    if in_memory {
        SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
    } else {
        options.apply(SqlitePoolOptions::new())
    }
}

#[async_trait]
impl Store for SqliteStore {
    async fn ping(&self) -> StoreResult<()> {
        SqliteStore::ping(self).await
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
        SqliteStore::insert_token(self, id, label, hash, now).await
    }

    async fn check_token(&self, hash: &str, now: OffsetDateTime) -> StoreResult<Option<TokenId>> {
        SqliteStore::check_token(self, hash, now).await
    }

    async fn stamp_token_used(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        SqliteStore::stamp_token_used(self, id, now).await
    }

    async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        SqliteStore::revoke_token(self, id, now).await
    }

    async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>> {
        SqliteStore::list_tokens(self).await
    }

    async fn token_scopes(&self, token: TokenId) -> StoreResult<Vec<ScopeInfo>> {
        SqliteStore::token_scopes(self, token).await
    }

    async fn check_token_scopes(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<crate::store::VerifiedToken>> {
        SqliteStore::check_token_scopes(self, hash, now).await
    }

    async fn list_operator_tokens(&self) -> StoreResult<Vec<crate::store::OperatorToken>> {
        SqliteStore::list_operator_tokens(self).await
    }

    async fn listed_token_scopes(
        &self,
    ) -> StoreResult<std::collections::HashMap<TokenId, Vec<ScopeInfo>>> {
        SqliteStore::listed_token_scopes(self).await
    }

    async fn grant_token_scope(
        &self,
        token: TokenId,
        scope: ScopeId,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::grant_token_scope(self, token, scope, now).await
    }

    async fn revoke_token_scope(&self, token: TokenId, scope: ScopeId) -> StoreResult<bool> {
        SqliteStore::revoke_token_scope(self, token, scope).await
    }

    async fn insert_enrollment(&self, e: &NewEnrollment<'_>) -> StoreResult<()> {
        SqliteStore::insert_enrollment(self, e).await
    }

    async fn consume_code(
        &self,
        secret_hash: &str,
        host: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<Option<Enrollment>> {
        SqliteStore::consume_code(self, secret_hash, host, now, token).await
    }

    async fn device_by_user_code(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        SqliteStore::device_by_user_code(self, user_code_hash, now).await
    }

    async fn decide_device(
        &self,
        id: EnrollmentId,
        approve: bool,
        role: Option<crate::domain::OperatorRole>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        SqliteStore::decide_device(self, id, approve, role, now).await
    }

    async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        interval: time::Duration,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        SqliteStore::poll_device(self, secret_hash, now, interval, token).await
    }

    async fn cancel_enrollment(&self, id: EnrollmentId, now: OffsetDateTime) -> StoreResult<bool> {
        SqliteStore::cancel_enrollment(self, id, now).await
    }

    async fn list_pending_enrollments(&self, now: OffsetDateTime) -> StoreResult<Vec<Enrollment>> {
        SqliteStore::list_pending_enrollments(self, now).await
    }

    async fn insert_outbox(
        &self,
        kind: &str,
        project: Option<ProjectId>,
        payload: &serde_json::Value,
        now: OffsetDateTime,
    ) -> StoreResult<i64> {
        SqliteStore::insert_outbox(self, kind, project, payload, now).await
    }

    async fn outbox_high_watermark(&self) -> StoreResult<i64> {
        SqliteStore::outbox_high_watermark(self).await
    }

    async fn outbox_start_cursor(&self, lookback: i64) -> StoreResult<OutboxCursor> {
        SqliteStore::outbox_start_cursor(self, lookback).await
    }

    async fn relay_outbox_since(&self, after: i64, limit: u32) -> StoreResult<Vec<OutboxRow>> {
        SqliteStore::relay_outbox_since(self, after, limit).await
    }

    async fn outbox_listener(&self) -> StoreResult<Option<sqlx::postgres::PgListener>> {
        SqliteStore::outbox_listener(self).await
    }

    async fn prune_outbox(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        SqliteStore::prune_outbox(self, before, batch).await
    }

    async fn outbox_since(
        &self,
        session: SessionId,
        kinds: &[&str],
        since: OffsetDateTime,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::OutboxEvent>> {
        SqliteStore::outbox_since(self, session, kinds, since, after_seq, limit).await
    }

    async fn upsert_project(
        &self,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        SqliteStore::upsert_project(self, key, display_name, now).await
    }

    async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>> {
        SqliteStore::get_project_by_key(self, key).await
    }

    async fn get_project(&self, id: ProjectId) -> StoreResult<Option<Project>> {
        SqliteStore::get_project(self, id).await
    }

    async fn list_projects(&self) -> StoreResult<Vec<Project>> {
        SqliteStore::list_projects(self).await
    }

    async fn set_task_source_config(&self, c: &super::TaskSourceConfig) -> StoreResult<()> {
        SqliteStore::set_task_source_config(self, c).await
    }
    async fn get_task_source_config(
        &self,
        p: ProjectId,
        s: &str,
        h: &str,
    ) -> StoreResult<Option<super::TaskSourceConfig>> {
        SqliteStore::get_task_source_config(self, p, s, h).await
    }
    async fn list_task_source_configs(
        &self,
        s: &str,
        h: &str,
    ) -> StoreResult<Vec<super::TaskSourceConfig>> {
        SqliteStore::list_task_source_configs(self, s, h).await
    }
    async fn list_all_task_source_configs(&self) -> StoreResult<Vec<super::TaskSourceConfig>> {
        SqliteStore::list_all_task_source_configs(self).await
    }
    async fn insert_external_ref(&self, r: &super::ExternalRef) -> StoreResult<bool> {
        SqliteStore::insert_external_ref(self, r).await
    }
    async fn get_external_ref(
        &self,
        s: &str,
        h: &str,
        id: &str,
    ) -> StoreResult<Option<super::ExternalRef>> {
        SqliteStore::get_external_ref(self, s, h, id).await
    }
    async fn latest_external_ref(
        &self,
        s: &str,
        h: &str,
    ) -> StoreResult<Option<super::ExternalRef>> {
        SqliteStore::latest_external_ref(self, s, h).await
    }
    async fn count_external_refs_since(
        &self,
        s: &str,
        p: crate::domain::ProjectId,
        since: time::OffsetDateTime,
    ) -> StoreResult<u32> {
        SqliteStore::count_external_refs_since(self, s, p, since).await
    }
    async fn list_external_refs_for_task(
        &self,
        task: crate::domain::TaskId,
    ) -> StoreResult<Vec<super::ExternalRef>> {
        SqliteStore::list_external_refs_for_task(self, task).await
    }
    async fn list_external_refs_for_tasks(
        &self,
        tasks: &[crate::domain::TaskId],
    ) -> StoreResult<Vec<super::ExternalRef>> {
        SqliteStore::list_external_refs_for_tasks(self, tasks).await
    }
    async fn enqueue_task_source_effect(
        &self,
        e: &super::NewTaskSourceEffect,
    ) -> StoreResult<bool> {
        SqliteStore::enqueue_task_source_effect(self, e).await
    }
    async fn claim_task_source_effects(
        &self,
        c: super::TaskSourceEffectClaim,
    ) -> StoreResult<Vec<super::TaskSourceEffect>> {
        SqliteStore::claim_task_source_effects(self, c).await
    }
    async fn complete_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::complete_task_source_effect(self, id, attempt, lease_token, now).await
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
        SqliteStore::retry_task_source_effect(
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
        SqliteStore::task_source_effect_health(self, project, source, host).await
    }
    async fn enqueue_effect(&self, effect: &super::NewQueuedEffect) -> StoreResult<bool> {
        SqliteStore::enqueue_effect(self, effect).await
    }
    async fn claim_effects(
        &self,
        claim: super::EffectClaim,
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        SqliteStore::claim_effects(self, claim).await
    }
    async fn settle_effect(&self, settlement: &super::EffectSettlement) -> StoreResult<bool> {
        SqliteStore::settle_effect(self, settlement).await
    }
    async fn hold_effect(&self, settlement: &super::EffectSettlement) -> StoreResult<bool> {
        SqliteStore::hold_effect(self, settlement).await
    }
    async fn renew_effect(&self, renewal: super::EffectRenewal) -> StoreResult<bool> {
        SqliteStore::renew_effect(self, renewal).await
    }
    async fn retry_dead_effect(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<bool> {
        SqliteStore::retry_dead_effect(self, id, now).await
    }
    async fn retry_dead_effect_audited(
        &self,
        id: uuid::Uuid,
        now: OffsetDateTime,
        audit: &super::ExtensionAuditWrite,
    ) -> StoreResult<bool> {
        SqliteStore::retry_dead_effect_audited(self, id, now, audit).await
    }
    async fn list_stuck_effects(
        &self,
        query: super::StuckEffectsQuery,
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        SqliteStore::list_stuck_effects(self, query).await
    }
    async fn claim_effects_of_kind(
        &self,
        kind: &str,
        claim: super::EffectClaim,
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        SqliteStore::claim_effects_of_kind(self, kind, claim).await
    }
    async fn effects_by_key(
        &self,
        kind: &str,
        keys: &[String],
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        SqliteStore::effects_by_key(self, kind, keys).await
    }
    async fn cancel_effect_by_key(
        &self,
        kind: &str,
        key: &str,
        reason: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::cancel_effect_by_key(self, kind, key, reason, now).await
    }
    async fn transition_task_with_effect(
        &self,
        req: &TransitionRequest,
        effect: &super::NewQueuedEffect,
    ) -> StoreResult<Option<Transitioned>> {
        SqliteStore::transition_task_with_effect(self, req, effect).await
    }
    async fn open_owner_mail(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        SqliteStore::open_owner_mail(self, task).await
    }
    async fn approve_plan_auto(
        &self,
        a: &super::PlanAutoApproval,
    ) -> StoreResult<super::PlanAutoApproved> {
        SqliteStore::approve_plan_auto(self, a).await
    }
    async fn project_activity(&self) -> StoreResult<Vec<ProjectActivity>> {
        SqliteStore::project_activity(self).await
    }

    async fn local_project(
        &self,
        host: &str,
        folder: &str,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        SqliteStore::local_project(self, host, folder, key, display_name, now).await
    }

    async fn find_local_project(&self, host: &str, folder: &str) -> StoreResult<Option<Project>> {
        SqliteStore::find_local_project(self, host, folder).await
    }

    async fn local_route_is_mine(
        &self,
        host: &str,
        folder: &str,
        token: TokenId,
    ) -> StoreResult<bool> {
        SqliteStore::local_route_is_mine(self, host, folder, token).await
    }

    async fn note_adoption(&self, id: ProjectId, key: &str) -> StoreResult<()> {
        SqliteStore::note_adoption(self, id, key).await
    }

    async fn adopt_project(
        &self,
        id: ProjectId,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Adoption> {
        SqliteStore::adopt_project(self, id, display_name, now).await
    }

    async fn move_project(
        &self,
        id: ProjectId,
        target: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        SqliteStore::move_project(self, id, target, now).await
    }

    async fn rename_project(&self, id: ProjectId, display_name: &str) -> StoreResult<()> {
        SqliteStore::rename_project(self, id, display_name).await
    }

    async fn sync_forge_repos(&self, sync: ForgeRepoSync<'_>) -> StoreResult<ForgeRepoSyncOutcome> {
        SqliteStore::sync_forge_repos(self, sync).await
    }

    async fn set_project_hidden(
        &self,
        id: ProjectId,
        hidden: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::set_project_hidden(self, id, hidden, now).await
    }

    async fn list_project_forge_links(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<super::ProjectForgeLink>> {
        SqliteStore::list_project_forge_links(self, project).await
    }

    async fn get_project_delivery(
        &self,
        project: ProjectId,
    ) -> StoreResult<Option<ProjectDelivery>> {
        SqliteStore::get_project_delivery(self, project).await
    }

    async fn list_project_delivery(&self) -> StoreResult<Vec<ProjectDelivery>> {
        SqliteStore::list_project_delivery(self).await
    }

    async fn set_project_delivery(
        &self,
        d: &ProjectDelivery,
        token: Option<TokenId>,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        SqliteStore::set_project_delivery(self, d, token, unblock).await
    }

    async fn reconcile_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        SqliteStore::reconcile_project_delivery(self, project, now, unblock).await
    }
    async fn sync_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        force: bool,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<StagesApplied>> {
        SqliteStore::sync_project_delivery(self, project, now, force, unblock).await
    }

    async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
        SqliteStore::link_pr(self, req).await
    }

    async fn link_pr_and_transition(
        &self,
        link: &LinkPrRequest,
        req: &TransitionRequest,
    ) -> StoreResult<LinkedTransition> {
        SqliteStore::link_pr_and_transition(self, link, req).await
    }

    async fn unlink_pr(
        &self,
        task: TaskId,
        url: &str,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        SqliteStore::unlink_pr(self, task, url, actor, token, now).await
    }

    async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>> {
        SqliteStore::task_pr(self, task).await
    }

    async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>> {
        SqliteStore::task_prs(self, tasks).await
    }

    async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        SqliteStore::task_stages(self, task).await
    }

    async fn record_notice_wake(
        &self,
        key: &NoticeKey,
        woke: NoticeWoke,
        reason: &str,
    ) -> StoreResult<bool> {
        SqliteStore::record_notice_wake(self, key, woke, reason).await
    }

    async fn task_notices(&self, task: TaskId) -> StoreResult<Vec<DependencyNotice>> {
        SqliteStore::task_notices(self, task).await
    }

    async fn recent_notices(&self, limit: u32) -> StoreResult<Vec<DependencyNotice>> {
        SqliteStore::recent_notices(self, limit).await
    }

    async fn subtask_releases(
        &self,
        parents: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, TaskStageRow)>> {
        SqliteStore::subtask_releases(self, parents).await
    }

    async fn complete_task(&self, req: &CompleteRequest) -> StoreResult<Option<Completed>> {
        SqliteStore::complete_task(self, req).await
    }

    async fn released_stranded(&self) -> StoreResult<Vec<(Task, bool)>> {
        SqliteStore::released_stranded(self).await
    }

    async fn advance_stage(&self, m: &StageMove) -> StoreResult<Option<StageMoved>> {
        SqliteStore::advance_stage(self, m).await
    }

    async fn mark_delivered(
        &self,
        task: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<Transitioned>> {
        SqliteStore::mark_delivered(self, task, actor, token, now, unblock).await
    }

    async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert> {
        SqliteStore::insert_signal(self, s).await
    }

    async fn record_version(&self, v: &DeliveryVersion) -> StoreResult<bool> {
        SqliteStore::record_version(self, v).await
    }

    async fn get_version(
        &self,
        project: ProjectId,
        version: &str,
    ) -> StoreResult<Option<DeliveryVersion>> {
        SqliteStore::get_version(self, project, version).await
    }

    async fn latest_versions(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliveryVersion>> {
        SqliteStore::latest_versions(self, project, limit).await
    }

    async fn tasks_by_merge_sha(
        &self,
        project: ProjectId,
        sha_prefix: &str,
    ) -> StoreResult<Vec<TaskId>> {
        SqliteStore::tasks_by_merge_sha(self, project, sha_prefix).await
    }

    async fn task_by_short_id(
        &self,
        project: ProjectId,
        short: &str,
    ) -> StoreResult<Option<TaskId>> {
        SqliteStore::task_by_short_id(self, project, short).await
    }

    async fn recent_signals(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliverySignal>> {
        SqliteStore::recent_signals(self, project, limit).await
    }

    async fn claim_signal(
        &self,
        s: &DeliverySignal,
        token: uuid::Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<super::SignalClaim> {
        SqliteStore::claim_signal(self, s, token, lease_until, now).await
    }

    async fn tasks_moved_by(&self, signal: uuid::Uuid) -> StoreResult<Vec<TaskId>> {
        SqliteStore::tasks_moved_by(self, signal).await
    }

    async fn append_signal_note(
        &self,
        event: &TaskEvent,
        signal: uuid::Uuid,
        token: uuid::Uuid,
    ) -> StoreResult<bool> {
        SqliteStore::append_signal_note(self, event, signal, token).await
    }

    async fn abandon_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::abandon_signal(self, id, token, now).await
    }

    async fn settle_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        outcome: crate::domain::SignalOutcome,
        matched: u32,
    ) -> StoreResult<bool> {
        SqliteStore::settle_signal(self, id, token, outcome, matched).await
    }

    async fn signal_seen(&self, project: ProjectId, delivery_id: &str) -> StoreResult<bool> {
        SqliteStore::signal_seen(self, project, delivery_id).await
    }

    async fn put_hook(&self, h: &DeliveryHook) -> StoreResult<()> {
        SqliteStore::put_hook(self, h).await
    }

    async fn delete_hook(&self, project: ProjectId) -> StoreResult<bool> {
        SqliteStore::delete_hook(self, project).await
    }

    async fn hook_by_id(&self, hook_id: &str) -> StoreResult<Option<DeliveryHook>> {
        SqliteStore::hook_by_id(self, hook_id).await
    }

    async fn hook_for_project(&self, project: ProjectId) -> StoreResult<Option<DeliveryHook>> {
        SqliteStore::hook_for_project(self, project).await
    }

    async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        SqliteStore::get_etag(self, key).await
    }

    async fn put_etag(&self, key: &str, etag: &str, now: OffsetDateTime) -> StoreResult<()> {
        SqliteStore::put_etag(self, key, etag, now).await
    }

    async fn pending_pr_merge(&self, task: TaskId) -> StoreResult<Option<super::PendingPrMerge>> {
        SqliteStore::pending_pr_merge(self, task).await
    }

    async fn pending_pr_merge_tasks(&self) -> StoreResult<Vec<TaskId>> {
        SqliteStore::pending_pr_merge_tasks(self).await
    }

    async fn start_pr_merge(
        &self,
        task: TaskId,
        pending: &super::PendingPrMerge,
    ) -> StoreResult<bool> {
        SqliteStore::start_pr_merge(self, task, pending).await
    }

    async fn finish_pr_merge(
        &self,
        event: &TaskEvent,
        note: Option<&Message>,
        pending_uuid: Option<&str>,
    ) -> StoreResult<bool> {
        SqliteStore::finish_pr_merge(self, event, note, pending_uuid).await
    }

    async fn delivery_in_flight(&self) -> StoreResult<Vec<InFlight>> {
        SqliteStore::delivery_in_flight(self).await
    }

    async fn resume_late_links(
        &self,
        host: &str,
        now: OffsetDateTime,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<Task>> {
        SqliteStore::resume_late_links(self, host, now, since).await
    }

    async fn delivery_settled(&self, since: OffsetDateTime) -> StoreResult<Vec<InFlight>> {
        SqliteStore::delivery_settled(self, since).await
    }

    async fn followed_pr_repos(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(crate::domain::ProjectId, String)>> {
        SqliteStore::followed_pr_repos(self, since).await
    }

    async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>> {
        SqliteStore::fallback_candidates(self, repo).await
    }

    async fn linked_pr_numbers(&self, repo: &str, numbers: &[i64]) -> StoreResult<Vec<i64>> {
        SqliteStore::linked_pr_numbers(self, repo, numbers).await
    }

    async fn update_pr_snapshot(
        &self,
        s: &PrSnapshot,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        SqliteStore::update_pr_snapshot(self, s, now).await
    }

    async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>> {
        SqliteStore::set_ci(self, w).await
    }

    async fn record_review(&self, w: &ReviewWrite) -> StoreResult<bool> {
        SqliteStore::record_review(self, w).await
    }

    async fn mark_review(&self, w: &ReviewMarkWrite) -> StoreResult<bool> {
        SqliteStore::mark_review(self, w).await
    }

    async fn review_findings(
        &self,
        task: TaskId,
    ) -> StoreResult<Vec<crate::domain::ReviewFinding>> {
        SqliteStore::review_findings(self, task).await
    }

    async fn reviewed_open_prs(&self) -> StoreResult<Vec<TaskPr>> {
        SqliteStore::reviewed_open_prs(self).await
    }

    async fn set_pr_stack_parent(&self, url: &str, task: TaskId, number: i64) -> StoreResult<bool> {
        SqliteStore::set_pr_stack_parent(self, url, task, number).await
    }

    async fn set_pr_queue(&self, w: &super::PrQueueWrite) -> StoreResult<Option<bool>> {
        SqliteStore::set_pr_queue(self, w).await
    }

    async fn enqueue_review_job(
        &self,
        j: &super::NewReviewJob<'_>,
    ) -> StoreResult<super::ReviewJob> {
        SqliteStore::enqueue_review_job(self, j).await
    }

    async fn review_job(&self, id: uuid::Uuid) -> StoreResult<Option<super::ReviewJob>> {
        SqliteStore::review_job(self, id).await
    }

    async fn claim_review_job(
        &self,
        claimer: super::ReviewClaimer<'_>,
        now: OffsetDateTime,
        lease_for: TimeDuration,
    ) -> StoreResult<Option<super::ReviewJob>> {
        SqliteStore::claim_review_job(self, claimer, now, lease_for).await
    }

    async fn renew_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
        lease_for: TimeDuration,
    ) -> StoreResult<bool> {
        SqliteStore::renew_review_job(self, id, lease_token, now, lease_for).await
    }

    async fn release_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::release_review_job(self, id, lease_token, now).await
    }

    async fn finish_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: super::ReviewJobEnd,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::finish_review_job(self, id, lease_token, end, now).await
    }

    async fn cancel_review_jobs_for_older_heads(
        &self,
        repo: &str,
        number: i64,
        current_head: &str,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        SqliteStore::cancel_review_jobs_for_older_heads(self, repo, number, current_head, now).await
    }

    async fn insert_review_receipt(
        &self,
        r: &super::NewReviewReceipt<'_>,
    ) -> StoreResult<Option<super::ReviewReceipt>> {
        SqliteStore::insert_review_receipt(self, r).await
    }

    async fn list_review_receipts(
        &self,
        repo: &str,
        number: i64,
        head_sha: Option<&str>,
    ) -> StoreResult<Vec<super::ReviewReceipt>> {
        SqliteStore::list_review_receipts(self, repo, number, head_sha).await
    }

    async fn prs_by_heads(&self, heads: &[(String, String)]) -> StoreResult<Vec<TaskPr>> {
        SqliteStore::prs_by_heads(self, heads).await
    }

    async fn engine_marks_of(
        &self,
        keys: &[crate::store::PrKey],
    ) -> StoreResult<Vec<crate::store::EngineMark>> {
        SqliteStore::engine_marks_of(self, keys).await
    }

    async fn prs_by_branch(
        &self,
        repo: &str,
        branch: &str,
        side: super::BranchSide,
    ) -> StoreResult<Vec<TaskPr>> {
        SqliteStore::prs_by_branch(self, repo, branch, side).await
    }

    async fn clear_pr_stack_parent(&self, url: &str) -> StoreResult<bool> {
        SqliteStore::clear_pr_stack_parent(self, url).await
    }

    async fn claim_restack(&self, url: &str, parent_sha: &str) -> StoreResult<bool> {
        SqliteStore::claim_restack(self, url, parent_sha).await
    }

    async fn upsert_untracked_pr(
        &self,
        seen: &crate::store::UntrackedSeen,
    ) -> StoreResult<Option<crate::store::UntrackedPr>> {
        SqliteStore::upsert_untracked_pr(self, seen).await
    }

    async fn untracked_prs(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<crate::store::UntrackedPr>> {
        SqliteStore::untracked_prs(self, project).await
    }

    async fn dismiss_untracked_pr(
        &self,
        repo: &str,
        number: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::dismiss_untracked_pr(self, repo, number, now).await
    }

    async fn adopt_untracked_pr(
        &self,
        req: &crate::store::AdoptRequest,
    ) -> StoreResult<Option<Task>> {
        SqliteStore::adopt_untracked_pr(self, req).await
    }

    async fn set_github_health(
        &self,
        scope: &str,
        state: HealthState,
        until: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::set_github_health(self, scope, state, until, now).await
    }

    async fn github_health(&self) -> StoreResult<Vec<GithubHealth>> {
        SqliteStore::github_health(self).await
    }

    async fn upsert_agent(
        &self,
        project: Option<ProjectId>,
        host: &str,
        harness: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Agent> {
        SqliteStore::upsert_agent(self, project, host, harness, now).await
    }

    async fn get_agent(&self, id: AgentId) -> StoreResult<Option<Agent>> {
        SqliteStore::get_agent(self, id).await
    }

    async fn agent_capabilities(&self, id: AgentId) -> StoreResult<Option<CapabilityProfile>> {
        SqliteStore::agent_capabilities(self, id).await
    }

    async fn set_agent_capabilities(
        &self,
        id: AgentId,
        profile: &CapabilityProfile,
    ) -> StoreResult<bool> {
        SqliteStore::set_agent_capabilities(self, id, profile).await
    }

    async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>> {
        SqliteStore::list_agents(self, limit).await
    }

    async fn put_agent_models(
        &self,
        agent: AgentId,
        models: &[super::ReportedModel],
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::put_agent_models(self, agent, models, now).await
    }

    async fn reported_models(&self) -> StoreResult<Vec<super::HarnessModels>> {
        SqliteStore::reported_models(self).await
    }

    async fn agent_options(&self, search: &OptionSearch) -> StoreResult<Vec<AgentMatch>> {
        SqliteStore::agent_options(self, search).await
    }

    async fn create_session(
        &self,
        id: SessionId,
        agent: AgentId,
        token: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<Session> {
        SqliteStore::create_session(self, id, agent, token, now).await
    }

    async fn touch_heartbeat(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        SqliteStore::touch_heartbeat(self, id, now).await
    }

    async fn touch_tool_call(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        SqliteStore::touch_tool_call(self, id, now).await
    }

    async fn get_sessions(&self, ids: &[SessionId]) -> StoreResult<Vec<Session>> {
        SqliteStore::get_sessions(self, ids).await
    }

    async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        SqliteStore::get_session(self, id).await
    }

    async fn set_session_bundle_rev(&self, id: SessionId, rev: &str) -> StoreResult<()> {
        SqliteStore::set_session_bundle_rev(self, id, rev).await
    }
    async fn record_session_skill(&self, skill: &super::SessionSkill) -> StoreResult<()> {
        SqliteStore::record_session_skill(self, skill).await
    }
    async fn session_skills(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<super::SessionSkill>> {
        SqliteStore::session_skills(self, sessions).await
    }

    async fn list_sessions(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        SqliteStore::list_sessions(self, project).await
    }

    async fn list_live_sessions(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        SqliteStore::list_live_sessions(self, since).await
    }

    async fn prune_idle_sessions(
        &self,
        hide_before: OffsetDateTime,
        purge_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::SessionPrune> {
        SqliteStore::prune_idle_sessions(self, hide_before, purge_before, now).await
    }

    async fn host_uses(&self, since: OffsetDateTime) -> StoreResult<Vec<crate::store::HostUse>> {
        SqliteStore::host_uses(self, since).await
    }

    async fn rename_host(
        &self,
        token: TokenId,
        to: &str,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::HostRename> {
        SqliteStore::rename_host(self, token, to, now).await
    }

    async fn release_host(
        &self,
        token: TokenId,
        host: &str,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::HostRelease> {
        SqliteStore::release_host(self, token, host, now).await
    }

    async fn host_alias(&self, token: TokenId, host: &str) -> StoreResult<Option<String>> {
        SqliteStore::host_alias(self, token, host).await
    }

    async fn replace_token(&self, old: TokenId, new_hash: &str) -> StoreResult<()> {
        SqliteStore::replace_token(self, old, new_hash).await
    }

    async fn insert_operator_task_dispatch(
        &self,
        request: &OperatorTaskDispatch,
    ) -> StoreResult<bool> {
        SqliteStore::insert_operator_task_dispatch(self, request).await
    }

    async fn operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Option<OperatorTaskDispatch>> {
        SqliteStore::operator_task_dispatch(self, token, request_id).await
    }

    async fn complete_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<()> {
        SqliteStore::complete_operator_task_dispatch(self, token, request_id).await
    }

    async fn settle_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        payload: Option<&str>,
    ) -> StoreResult<()> {
        SqliteStore::settle_operator_task_dispatch(self, token, request_id, payload).await
    }

    async fn take_over_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        seen_at: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::take_over_operator_task_dispatch(self, token, request_id, seen_at, now).await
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
        SqliteStore::insert_task(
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
        SqliteStore::insert_task_with_source(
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
        SqliteStore::insert_parent_above(self, req).await
    }

    async fn add_task_projects(
        &self,
        req: &AddProjectsRequest<'_>,
    ) -> StoreResult<Option<ProjectsAdded>> {
        SqliteStore::add_task_projects(self, req).await
    }

    async fn relate_tasks(&self, req: &RelateRequest<'_>) -> StoreResult<Related> {
        SqliteStore::relate_tasks(self, req).await
    }

    async fn move_task(&self, req: &MoveRequest) -> StoreResult<Moved> {
        SqliteStore::move_task(self, req).await
    }
    async fn set_task_ranks(
        &self,
        writes: &[RankWrite],
        expect: &[RankWrite],
        priority: Option<crate::domain::Priority>,
    ) -> StoreResult<bool> {
        SqliteStore::set_task_ranks(self, writes, expect, priority).await
    }
    async fn set_task_priority(&self, req: &PriorityRequest) -> StoreResult<PriorityOutcome> {
        SqliteStore::set_task_priority(self, req).await
    }

    async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>> {
        SqliteStore::task_links(self, task).await
    }

    async fn get_tasks(&self, ids: &[TaskId]) -> StoreResult<Vec<Task>> {
        SqliteStore::get_tasks(self, ids).await
    }

    async fn task_stages_of(
        &self,
        ids: &[TaskId],
    ) -> StoreResult<Vec<crate::domain::TaskStageRow>> {
        SqliteStore::task_stages_of(self, ids).await
    }

    async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        SqliteStore::get_task(self, id).await
    }

    async fn duplicate_candidates(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::DuplicateCandidate>> {
        SqliteStore::duplicate_candidates(self, project, now).await
    }

    async fn list_settings(&self, scope: SettingScope) -> StoreResult<Vec<StoredSetting>> {
        SqliteStore::list_settings(self, scope).await
    }

    async fn all_settings(&self) -> StoreResult<Vec<(SettingScope, StoredSetting)>> {
        SqliteStore::all_settings(self).await
    }

    async fn put_setting(
        &self,
        scope: SettingScope,
        key: &str,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::put_setting(self, scope, key, value, by, now).await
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
        SqliteStore::put_setting_if(self, scope, key, expected, value, by, now).await
    }

    async fn apply_settings_pack(
        &self,
        project: ProjectId,
        changes: &[PackSetting<'_>],
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::apply_settings_pack(self, project, changes, by, now).await
    }

    async fn setting_events(
        &self,
        scope: SettingScope,
        limit: u32,
    ) -> StoreResult<Vec<SettingEvent>> {
        SqliteStore::setting_events(self, scope, limit).await
    }

    async fn wake_settings(&self, project: ProjectId) -> StoreResult<ProjectWakeSettings> {
        SqliteStore::wake_settings(self, project).await
    }

    async fn put_wake_settings(
        &self,
        s: &ProjectWakeSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::put_wake_settings(self, s, now).await
    }

    async fn server_settings(&self) -> StoreResult<ServerSettings> {
        SqliteStore::server_settings(self).await
    }

    async fn put_server_settings(
        &self,
        s: &ServerSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::put_server_settings(self, s, now).await
    }

    async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()> {
        SqliteStore::insert_wake_attempt(self, a).await
    }

    async fn insert_wake_attempts(&self, rows: &[WakeAttempt]) -> StoreResult<()> {
        SqliteStore::insert_wake_attempts(self, rows).await
    }

    async fn wake_caps(
        &self,
        q: &super::WakeCapQuery,
    ) -> StoreResult<Vec<(SessionId, super::WakeCaps)>> {
        SqliteStore::wake_caps(self, q).await
    }

    async fn last_wakes_sent(&self, sessions: &[SessionId]) -> StoreResult<Vec<WakeAttempt>> {
        SqliteStore::last_wakes_sent(self, sessions).await
    }

    async fn last_wake_sent(&self, session: SessionId) -> StoreResult<Option<WakeAttempt>> {
        SqliteStore::last_wake_sent(self, session).await
    }

    async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        SqliteStore::count_wake_attempts(self, q).await
    }

    async fn last_wake_attempts(
        &self,
        q: &AttemptQuery,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, OffsetDateTime)>> {
        SqliteStore::last_wake_attempts(self, q, sessions).await
    }

    async fn prune_wake_attempts(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        SqliteStore::prune_wake_attempts(self, before, batch).await
    }

    async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim> {
        SqliteStore::claim_receiver(self, c).await
    }

    async fn renew_receiver(
        &self,
        session: SessionId,
        receiver: &str,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::renew_receiver(self, session, receiver, until).await
    }

    async fn release_receiver(&self, session: SessionId, receiver: &str) -> StoreResult<bool> {
        SqliteStore::release_receiver(self, session, receiver).await
    }

    async fn receiver_lease(&self, session: SessionId) -> StoreResult<Option<ReceiverLease>> {
        SqliteStore::receiver_lease(self, session).await
    }

    async fn expire_receivers(&self, now: OffsetDateTime) -> StoreResult<Vec<SessionId>> {
        SqliteStore::expire_receivers(self, now).await
    }

    async fn find_request(
        &self,
        from: AgentId,
        project: ProjectId,
        dedupe_key: &str,
        since: OffsetDateTime,
    ) -> StoreResult<Option<Task>> {
        SqliteStore::find_request(self, from, project, dedupe_key, since).await
    }

    async fn count_requests_by(&self, from: AgentId, since: OffsetDateTime) -> StoreResult<u32> {
        SqliteStore::count_requests_by(self, from, since).await
    }

    async fn oldest_request_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        SqliteStore::oldest_request_by(self, from, since).await
    }

    async fn count_pending_requests(&self, project: ProjectId) -> StoreResult<u32> {
        SqliteStore::count_pending_requests(self, project).await
    }

    async fn insert_request(
        &self,
        task: &Task,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        admit: &RequestAdmission,
    ) -> StoreResult<RequestInsert> {
        SqliteStore::insert_request(self, task, token, event, first_message, admit).await
    }

    async fn task_projects(&self, id: TaskId) -> StoreResult<Vec<ProjectId>> {
        SqliteStore::task_projects(self, id).await
    }

    async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::TurnReportOutcome> {
        SqliteStore::report_turn_at(self, session, state, channel, reported_at, now).await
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
        SqliteStore::insert_autonomy_turn_reminder(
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
        SqliteStore::build_claims(self, sessions, project, now).await
    }

    async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        SqliteStore::reserve_session(self, r).await
    }

    async fn reserve_session_steer(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::reserve_session_steer(self, session, now, live_since, until).await
    }

    async fn clear_session_steer(&self, session: SessionId) -> StoreResult<bool> {
        SqliteStore::clear_session_steer(self, session).await
    }

    async fn cluster_lock(
        &self,
        kind: crate::store::ClusterLock,
        keys: &[String],
    ) -> StoreResult<crate::store::ClusterGuard> {
        SqliteStore::cluster_lock(self, kind, keys).await
    }

    async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        SqliteStore::clear_session_reservation(self, session, task).await
    }

    async fn renew_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::renew_session_reservation(self, session, task, now, until).await
    }

    async fn clear_task_reservations(&self, task: TaskId) -> StoreResult<Vec<SessionId>> {
        SqliteStore::clear_task_reservations(self, task).await
    }

    async fn wake_due_at(&self, now: OffsetDateTime) -> StoreResult<Option<OffsetDateTime>> {
        SqliteStore::wake_due_at(self, now).await
    }

    async fn wake_tick_due(&self, now: OffsetDateTime) -> StoreResult<bool> {
        SqliteStore::wake_tick_due(self, now).await
    }

    async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>> {
        SqliteStore::expire_reservations(self, now).await
    }

    async fn wake_candidates(
        &self,
        live_since: OffsetDateTime,
        idle_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        SqliteStore::wake_candidates(self, live_since, idle_before, now).await
    }

    async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
        SqliteStore::list_queued(self, now).await
    }

    async fn defer_wake(&self, w: &super::PendingWake) -> StoreResult<bool> {
        SqliteStore::defer_wake(self, w).await
    }

    async fn defer_wake_keeping(
        &self,
        w: &super::PendingWake,
        keep: &[crate::domain::WakeTrigger],
    ) -> StoreResult<bool> {
        SqliteStore::defer_wake_keeping(self, w, keep).await
    }

    async fn adopt_orphaned(&self, a: &super::OrphanAdoption) -> StoreResult<Vec<TaskId>> {
        SqliteStore::adopt_orphaned(self, a).await
    }

    async fn release_stuck_turn(
        &self,
        session: SessionId,
        quiet_since: OffsetDateTime,
        own_quiet_since: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::release_stuck_turn(self, session, quiet_since, own_quiet_since, now).await
    }

    async fn defer_wakes(&self, rows: &[super::PendingWake]) -> StoreResult<Vec<bool>> {
        SqliteStore::defer_wakes(self, rows).await
    }

    async fn pending_wakes(
        &self,
        session: Option<SessionId>,
    ) -> StoreResult<Vec<super::PendingWake>> {
        SqliteStore::pending_wakes(self, session).await
    }

    async fn claim_pending_wake_effects(
        &self,
        session: SessionId,
        claim: EffectClaim,
    ) -> StoreResult<Vec<PendingWakeEffect>> {
        SqliteStore::claim_pending_wake_effects(self, session, claim).await
    }

    async fn settle_pending_wake_effect(
        &self,
        settlement: &PendingWakeEffectSettlement,
    ) -> StoreResult<bool> {
        SqliteStore::settle_pending_wake_effect(self, settlement).await
    }

    async fn drop_pending_wake(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        SqliteStore::drop_pending_wake(self, session, task).await
    }

    async fn drop_task_pending_wakes(
        &self,
        task: TaskId,
        trigger: crate::domain::WakeTrigger,
    ) -> StoreResult<u64> {
        SqliteStore::drop_task_pending_wakes(self, task, trigger).await
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        SqliteStore::list_tasks(self, filter).await
    }

    async fn task_options(&self, search: &OptionSearch) -> StoreResult<Vec<TaskMatch>> {
        SqliteStore::task_options(self, search).await
    }

    async fn ack_done_tasks(
        &self,
        ids: &[TaskId],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<TaskId>> {
        SqliteStore::ack_done_tasks(self, ids, now).await
    }

    async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64> {
        SqliteStore::count_tasks(self, filter).await
    }

    async fn set_needs_you_hide(
        &self,
        hide: &super::NeedsYouHide,
        event: Option<&TaskEvent>,
    ) -> StoreResult<()> {
        SqliteStore::set_needs_you_hide(self, hide, event).await
    }

    async fn clear_needs_you_hide(
        &self,
        card_key: &str,
        event: Option<&TaskEvent>,
    ) -> StoreResult<bool> {
        SqliteStore::clear_needs_you_hide(self, card_key, event).await
    }

    async fn needs_you_hides(&self) -> StoreResult<Vec<super::NeedsYouHide>> {
        SqliteStore::needs_you_hides(self).await
    }

    async fn prune_needs_you_hides(&self, stale: &[super::NeedsYouHide]) -> StoreResult<u64> {
        SqliteStore::prune_needs_you_hides(self, stale).await
    }

    async fn task_titles(&self, ids: &[TaskId]) -> StoreResult<Vec<(TaskId, String)>> {
        SqliteStore::task_titles(self, ids).await
    }

    async fn append_task_event(&self, event: &TaskEvent) -> StoreResult<()> {
        SqliteStore::append_task_event(self, event).await
    }

    async fn task_events(&self, id: TaskId) -> StoreResult<Vec<TaskEvent>> {
        SqliteStore::task_events(self, id).await
    }

    async fn task_events_page(
        &self,
        id: TaskId,
        kind: Option<TaskEventKind>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEvent>> {
        SqliteStore::task_events_page(self, id, kind, before, limit).await
    }

    async fn human_event_devices(&self, id: TaskId) -> StoreResult<Vec<(uuid::Uuid, String)>> {
        SqliteStore::human_event_devices(self, id).await
    }

    async fn task_events_activity_page(
        &self,
        project: Option<ProjectId>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<super::TaskEventActivity>> {
        SqliteStore::task_events_activity_page(self, project, before, limit).await
    }

    async fn latest_task_events(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        SqliteStore::latest_task_events(self, ids, kind).await
    }

    async fn task_events_of_kind(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        SqliteStore::task_events_of_kind(self, ids, kind).await
    }

    async fn latest_check(&self, task: TaskId, head: &str) -> StoreResult<Option<TaskEvent>> {
        SqliteStore::latest_check(self, task, head).await
    }

    async fn children_of(&self, parents: &[TaskId]) -> StoreResult<Vec<Task>> {
        SqliteStore::children_of(self, parents).await
    }

    async fn sweep_closed_parents(
        &self,
        now: OffsetDateTime,
        unblock: Option<crate::store::UnblockRule>,
    ) -> StoreResult<Vec<Transitioned>> {
        SqliteStore::sweep_closed_parents(self, now, unblock).await
    }

    async fn task_activity(&self, ids: &[TaskId]) -> StoreResult<Vec<crate::store::TaskActivity>> {
        SqliteStore::task_activity(self, ids).await
    }

    async fn claim_task(&self, task: TaskId, req: &ClaimRequest) -> StoreResult<ClaimAttempt> {
        SqliteStore::claim_task(self, task, req).await
    }

    async fn claim_next_task(
        &self,
        project: ProjectId,
        req: &ClaimRequest,
    ) -> StoreResult<Option<Task>> {
        SqliteStore::claim_next_task(self, project, req).await
    }

    async fn unsatisfied_blockers_of(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, crate::store::Blocker)>> {
        SqliteStore::unsatisfied_blockers_of(self, tasks).await
    }

    async fn unsatisfied_blockers(&self, task: TaskId) -> StoreResult<Vec<crate::store::Blocker>> {
        SqliteStore::unsatisfied_blockers(self, task).await
    }

    async fn claimable_tasks(
        &self,
        project: ProjectId,
        claimant: &Claimant,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Claimable> {
        SqliteStore::claimable_tasks(self, project, claimant, now, limit).await
    }

    async fn start_backlog(&self, req: &crate::store::StartRequest) -> StoreResult<Vec<Task>> {
        SqliteStore::start_backlog(self, req).await
    }

    async fn start_backlog_and_assign(
        &self,
        req: &crate::store::StartRequest,
        assignment: &crate::store::BacklogDispatchAssignment,
    ) -> StoreResult<Vec<Task>> {
        SqliteStore::start_backlog_and_assign(self, req, assignment).await
    }

    async fn transition_task(&self, req: &TransitionRequest) -> StoreResult<Option<Transitioned>> {
        SqliteStore::transition_task(self, req).await
    }

    async fn release_stale_holder(
        &self,
        guard: &crate::store::StaleRelease,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        SqliteStore::release_stale_holder(self, guard, req).await
    }

    async fn mark_done_subtree(
        &self,
        req: &SubtreeDoneRequest,
    ) -> StoreResult<Option<SubtreeDone>> {
        SqliteStore::mark_done_subtree(self, req).await
    }

    async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        SqliteStore::edit_task(self, req).await
    }

    async fn revise_task_estimate(
        &self,
        req: &ReviseTaskEstimateRequest,
    ) -> StoreResult<Option<Task>> {
        SqliteStore::revise_task_estimate(self, req).await
    }

    async fn set_task_requirements(
        &self,
        req: &RequirementsRequest,
    ) -> StoreResult<RequirementsOutcome> {
        SqliteStore::set_task_requirements(self, req).await
    }

    async fn session_held_task(&self, task: TaskId, session: SessionId) -> StoreResult<bool> {
        SqliteStore::session_held_task(self, task, session).await
    }

    async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: TimeDuration,
    ) -> StoreResult<u64> {
        SqliteStore::extend_session_leases(self, session, now, default_ttl).await
    }

    async fn shortest_live_lease(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: TimeDuration,
    ) -> StoreResult<Option<TimeDuration>> {
        SqliteStore::shortest_live_lease(self, session, now, default_ttl).await
    }

    async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        SqliteStore::record_workspace(self, w).await
    }

    async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        SqliteStore::task_workspace(self, task).await
    }

    async fn tasks_at_workspace(
        &self,
        project: ProjectId,
        host: &str,
        path: Option<&str>,
        branch: Option<&str>,
    ) -> StoreResult<Vec<TaskId>> {
        SqliteStore::tasks_at_workspace(self, project, host, path, branch).await
    }

    async fn record_push(&self, w: &PushWrite<'_>) -> StoreResult<Vec<TaskId>> {
        SqliteStore::record_push(self, w).await
    }

    async fn task_push(&self, task: TaskId) -> StoreResult<Option<TaskPush>> {
        SqliteStore::task_push(self, task).await
    }

    async fn record_branch_hunks(&self, w: &super::BranchHunksWrite<'_>) -> StoreResult<bool> {
        SqliteStore::record_branch_hunks(self, w).await
    }

    async fn task_branch_hunks(&self, task: TaskId) -> StoreResult<Vec<super::BranchHunks>> {
        SqliteStore::task_branch_hunks(self, task).await
    }

    async fn post_finding(
        &self,
        f: &super::NewProjectFinding<'_>,
    ) -> StoreResult<super::PostedFinding> {
        SqliteStore::post_finding(self, f).await
    }

    async fn list_findings(
        &self,
        filter: &super::FindingFilter<'_>,
    ) -> StoreResult<Vec<super::Finding>> {
        SqliteStore::list_findings(self, filter).await
    }

    async fn create_standing_job(
        &self,
        d: &super::StandingJobDraft<'_>,
    ) -> StoreResult<super::StandingJobWrite> {
        SqliteStore::create_standing_job(self, d).await
    }

    async fn update_standing_job(
        &self,
        d: &super::StandingJobDraft<'_>,
    ) -> StoreResult<super::StandingJobWrite> {
        SqliteStore::update_standing_job(self, d).await
    }

    async fn list_standing_jobs(&self, project: ProjectId) -> StoreResult<Vec<super::StandingJob>> {
        SqliteStore::list_standing_jobs(self, project).await
    }

    async fn get_standing_job(
        &self,
        id: crate::domain::StandingJobId,
    ) -> StoreResult<Option<super::StandingJob>> {
        SqliteStore::get_standing_job(self, id).await
    }

    async fn set_standing_job_enabled(
        &self,
        id: crate::domain::StandingJobId,
        enabled: bool,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::set_standing_job_enabled(self, id, enabled, now).await
    }

    async fn list_task_standing_jobs(
        &self,
        tasks: &[crate::domain::TaskId],
    ) -> StoreResult<Vec<super::TaskStandingJob>> {
        SqliteStore::list_task_standing_jobs(self, tasks).await
    }

    async fn list_pinned_standing_jobs(&self) -> StoreResult<Vec<super::StandingJob>> {
        SqliteStore::list_pinned_standing_jobs(self).await
    }

    async fn list_standing_job_sources(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<super::StandingJobSource>> {
        SqliteStore::list_standing_job_sources(self, project).await
    }

    async fn set_standing_job_sources(
        &self,
        job: crate::domain::StandingJobId,
        sources: &[(String, String)],
    ) -> StoreResult<bool> {
        SqliteStore::set_standing_job_sources(self, job, sources).await
    }

    async fn fleet_queue_run(
        &self,
        run: &crate::store::NewRun,
    ) -> StoreResult<Result<crate::store::FleetRun, crate::store::QueueRefusal>> {
        SqliteStore::fleet_queue_run(self, run).await
    }

    async fn fleet_queue_operator_run(
        &self,
        run: &crate::store::NewRun,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Result<crate::store::FleetRun, crate::store::QueueRefusal>> {
        SqliteStore::fleet_queue_operator_run(self, run, token, request_id).await
    }

    async fn fleet_claim(
        &self,
        node: crate::domain::FleetNodeId,
        offer: &crate::store::ClaimOffer,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        SqliteStore::fleet_claim(self, node, offer).await
    }

    async fn fleet_heartbeat(
        &self,
        node: crate::domain::FleetNodeId,
        report: &crate::store::HeartbeatReport,
    ) -> StoreResult<Option<crate::store::HeartbeatOutcome>> {
        SqliteStore::fleet_heartbeat(self, node, report).await
    }

    async fn fleet_phase(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        detail: Option<&str>,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::fleet_phase(self, run, epoch, detail, now).await
    }

    async fn fleet_append_log(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        chunks: &[crate::store::LogChunk],
        cap: i64,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::LogAppend>> {
        SqliteStore::fleet_append_log(self, run, epoch, chunks, cap, now).await
    }

    async fn fleet_finish(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        finish: &crate::store::RunFinish,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        SqliteStore::fleet_finish(self, run, epoch, finish).await
    }

    async fn fleet_cancel(
        &self,
        run: crate::domain::FleetRunId,
        by: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        SqliteStore::fleet_cancel(self, run, by, now).await
    }

    async fn fleet_expire(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::ExpiredRun>> {
        SqliteStore::fleet_expire(self, now).await
    }

    async fn fleet_set_outcome(
        &self,
        run: crate::domain::FleetRunId,
        outcome: crate::store::RunOutcome,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::fleet_set_outcome(self, run, outcome, now).await
    }

    async fn fleet_nodes(&self) -> StoreResult<Vec<crate::store::FleetNode>> {
        SqliteStore::fleet_nodes(self).await
    }

    async fn fleet_node_by_token(
        &self,
        token: crate::domain::TokenId,
    ) -> StoreResult<Option<crate::store::FleetNode>> {
        SqliteStore::fleet_node_by_token(self, token).await
    }

    async fn fleet_set_node_status(
        &self,
        node: crate::domain::FleetNodeId,
        status: crate::store::NodeStatus,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::fleet_set_node_status(self, node, status, now).await
    }

    async fn fleet_run(
        &self,
        run: crate::domain::FleetRunId,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        SqliteStore::fleet_run(self, run).await
    }

    async fn fleet_runs(
        &self,
        filter: &crate::store::RunFilter,
    ) -> StoreResult<Vec<crate::store::FleetRun>> {
        SqliteStore::fleet_runs(self, filter).await
    }

    async fn fleet_run_events(
        &self,
        run: crate::domain::FleetRunId,
    ) -> StoreResult<Vec<crate::store::RunEvent>> {
        SqliteStore::fleet_run_events(self, run).await
    }

    async fn fleet_run_logs(
        &self,
        run: crate::domain::FleetRunId,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::RunLogLine>> {
        SqliteStore::fleet_run_logs(self, run, after_seq, limit).await
    }

    async fn fleet_run_log_tail(
        &self,
        run: crate::domain::FleetRunId,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::RunLogLine>> {
        SqliteStore::fleet_run_log_tail(self, run, limit).await
    }

    async fn fleet_run_by_short(
        &self,
        short: &str,
    ) -> StoreResult<Option<crate::domain::FleetRunId>> {
        SqliteStore::fleet_run_by_short(self, short).await
    }

    async fn fleet_credentials(&self) -> StoreResult<Vec<crate::store::FleetCredentialMetadata>> {
        SqliteStore::fleet_credentials(self).await
    }
    async fn fleet_credential_bindings(
        &self,
        credential: &str,
    ) -> StoreResult<Vec<crate::store::FleetCredentialBinding>> {
        SqliteStore::fleet_credential_bindings(self, credential).await
    }
    async fn fleet_credential_audit(
        &self,
    ) -> StoreResult<Vec<crate::store::FleetCredentialAuditRecord>> {
        SqliteStore::fleet_credential_audit(self).await
    }
    async fn fleet_put_credential(
        &self,
        credential: &crate::store::FleetCredentialWrite,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::fleet_put_credential(self, credential, actor, at).await
    }
    async fn fleet_bind_credential(
        &self,
        binding: &crate::store::FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::fleet_bind_credential(self, binding, actor, at).await
    }
    async fn fleet_unbind_credential(
        &self,
        binding: &crate::store::FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::fleet_unbind_credential(self, binding, actor, at).await
    }
    async fn fleet_fetch_run_credential(
        &self,
        fetch: crate::store::FleetCredentialFetch,
    ) -> StoreResult<Option<crate::store::SealedFleetCredential>> {
        SqliteStore::fleet_fetch_run_credential(self, fetch).await
    }

    async fn fleet_put_github_token(
        &self,
        token: &crate::store::RunGithubToken,
        epoch: i64,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::fleet_put_github_token(self, token, epoch, now).await
    }

    async fn fleet_github_token(
        &self,
        run: crate::domain::FleetRunId,
        fresh_until: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::RunGithubToken>> {
        SqliteStore::fleet_github_token(self, run, fresh_until).await
    }

    async fn fleet_github_tokens_to_revoke(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::RunGithubToken>> {
        SqliteStore::fleet_github_tokens_to_revoke(self, now).await
    }

    async fn fleet_mark_github_token_revoked(
        &self,
        id: uuid::Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::fleet_mark_github_token_revoked(self, id, now).await
    }

    async fn fleet_prune_logs(&self, before: time::OffsetDateTime, limit: u32) -> StoreResult<u64> {
        SqliteStore::fleet_prune_logs(self, before, limit).await
    }

    async fn get_finding(
        &self,
        id: crate::domain::FindingId,
    ) -> StoreResult<Option<(super::Finding, Vec<super::FindingEvent>)>> {
        SqliteStore::get_finding(self, id).await
    }

    async fn set_finding_status(&self, c: &super::FindingStatusChange<'_>) -> StoreResult<bool> {
        SqliteStore::set_finding_status(self, c).await
    }

    async fn set_finding_embedding(
        &self,
        w: &super::FindingEmbeddingWrite<'_>,
    ) -> StoreResult<bool> {
        SqliteStore::set_finding_embedding(self, w).await
    }

    async fn list_findings_needing_embedding(
        &self,
        model: &str,
        limit: u32,
    ) -> StoreResult<Vec<super::Finding>> {
        SqliteStore::list_findings_needing_embedding(self, model, limit).await
    }

    async fn live_branch_hunks(
        &self,
        project: Option<crate::domain::ProjectId>,
    ) -> StoreResult<Vec<(crate::domain::ProjectId, super::BranchHunks)>> {
        SqliteStore::live_branch_hunks(self, project).await
    }

    async fn declare_paths(&self, d: &PathsDeclaration<'_>) -> StoreResult<Option<PathsDeclared>> {
        SqliteStore::declare_paths(self, d).await
    }

    async fn live_reservations(
        &self,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<LiveReservation>> {
        SqliteStore::live_reservations(self, project, now).await
    }

    async fn record_pr_paths(
        &self,
        w: &super::PrPathsWrite,
    ) -> StoreResult<Option<super::PrPathsRecorded>> {
        SqliteStore::record_pr_paths(self, w).await
    }

    async fn record_delegation(
        &self,
        d: &super::DelegationDispatch<'_>,
    ) -> StoreResult<super::Delegation> {
        SqliteStore::record_delegation(self, d).await
    }

    async fn delegation_activity(
        &self,
        a: &super::DelegationActivity<'_>,
    ) -> StoreResult<Option<super::Delegation>> {
        SqliteStore::delegation_activity(self, a).await
    }

    async fn mark_delegations_lost(
        &self,
        session: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        SqliteStore::mark_delegations_lost(self, session, now).await
    }

    async fn list_delegations(
        &self,
        q: &super::DelegationQuery,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<super::Delegation>> {
        SqliteStore::list_delegations(self, q, now).await
    }

    async fn get_delegation(
        &self,
        id: crate::domain::DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::Delegation>> {
        SqliteStore::get_delegation(self, id, now).await
    }

    async fn record_session_tool(
        &self,
        session: SessionId,
        tool: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::record_session_tool(self, session, tool, now).await
    }

    async fn session_tools(&self, sessions: &[SessionId]) -> StoreResult<Vec<super::SessionTool>> {
        SqliteStore::session_tools(self, sessions).await
    }

    async fn open_delegations(&self, now: OffsetDateTime) -> StoreResult<Vec<super::Delegation>> {
        SqliteStore::open_delegations(self, now).await
    }

    async fn release_delegation(
        &self,
        id: crate::domain::DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::Delegation>> {
        SqliteStore::release_delegation(self, id, now).await
    }

    async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        SqliteStore::insert_message(self, message, token).await
    }

    async fn insert_message_once(&self, message: &Message) -> StoreResult<Option<Message>> {
        SqliteStore::insert_message_once(self, message).await
    }

    async fn insert_request_reply(
        &self,
        message: &Message,
        version: i64,
    ) -> StoreResult<Option<Message>> {
        SqliteStore::insert_request_reply(self, message, version).await
    }

    async fn insert_free_pusher_note(
        &self,
        req: &super::PusherNoteRequest,
    ) -> StoreResult<Option<Message>> {
        SqliteStore::insert_free_pusher_note(self, req).await
    }

    async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        SqliteStore::insert_human_reply(self, message, now).await
    }

    async fn settle_question(
        &self,
        message: &Message,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Message>> {
        SqliteStore::settle_question(self, message, token, now).await
    }

    async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>> {
        SqliteStore::get_message(self, id).await
    }

    async fn inbox(
        &self,
        to: Recipient,
        filter: &InboxFilter,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<InboxItem>> {
        SqliteStore::inbox(self, to, filter, now).await
    }

    async fn ack_messages(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        SqliteStore::ack_messages(self, to, ids, now).await
    }

    async fn mark_read(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        SqliteStore::mark_read(self, to, ids, now).await
    }

    async fn unread_count(
        &self,
        to: Recipient,
        importance: Option<Importance>,
    ) -> StoreResult<u64> {
        SqliteStore::unread_count(self, to, importance).await
    }

    async fn undelivered_direct_mail(
        &self,
        to: Recipient,
        after: Option<MessageId>,
    ) -> StoreResult<Vec<Message>> {
        SqliteStore::undelivered_direct_mail(self, to, after).await
    }

    async fn search_messages(
        &self,
        query: &str,
        project: Option<ProjectId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        SqliteStore::search_messages(self, query, project, limit).await
    }

    async fn task_thread(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        SqliteStore::task_thread(self, task).await
    }

    async fn task_thread_page(
        &self,
        task: TaskId,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        SqliteStore::task_thread_page(self, task, before, limit).await
    }

    async fn latest_thread_messages(
        &self,
        ids: &[TaskId],
        kind: crate::domain::MessageKind,
    ) -> StoreResult<Vec<Message>> {
        SqliteStore::latest_thread_messages(self, ids, kind).await
    }

    async fn list_messages(
        &self,
        project: Option<ProjectId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        SqliteStore::list_messages(self, project, before, limit).await
    }

    async fn human_attention(
        &self,
        limit: u32,
        min: &crate::store::AttentionThresholds,
    ) -> StoreResult<Vec<Message>> {
        SqliteStore::human_attention(self, limit, min).await
    }

    async fn human_attention_split(
        &self,
        limit: u32,
        min: &crate::store::AttentionThresholds,
        now: OffsetDateTime,
    ) -> StoreResult<(Vec<Message>, Vec<Message>)> {
        SqliteStore::human_attention_split(self, limit, min, now).await
    }

    async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>> {
        SqliteStore::urgent_attention_tasks(self).await
    }

    async fn message_receipts(&self, ids: &[MessageId]) -> StoreResult<Vec<MessageReceipt>> {
        SqliteStore::message_receipts(self, ids).await
    }

    async fn conversation(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<ConversationItem>> {
        SqliteStore::conversation(self, agent, before, limit).await
    }

    async fn direct_chats(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<super::DirectChatMessage>> {
        SqliteStore::direct_chats(self, agent, before, limit).await
    }

    async fn human_unread_counts(&self) -> StoreResult<crate::store::HumanUnread> {
        SqliteStore::human_unread_counts(self).await
    }

    async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten> {
        SqliteStore::insert_usage(self, batch, pricer).await
    }

    async fn get_usage(&self, harness: &str, key: &str) -> StoreResult<Option<StoredUsage>> {
        SqliteStore::get_usage(self, harness, key).await
    }

    async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        SqliteStore::usage_summary(self, filter, group).await
    }

    async fn usage_summary_raw(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        SqliteStore::usage_summary_raw(self, filter, group).await
    }

    async fn rebuild_rollup(
        &self,
        domain: crate::store::rollup::RollupDomain,
        since: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::rollup::RollupRebuilt> {
        SqliteStore::rebuild_rollup(self, domain, since, now).await
    }

    async fn rollup_state(
        &self,
        domain: crate::store::rollup::RollupDomain,
    ) -> StoreResult<Option<crate::store::rollup::RollupState>> {
        SqliteStore::rollup_state(self, domain).await
    }

    async fn usage_to_reprice(
        &self,
        since: Option<OffsetDateTime>,
        unpriced_only: bool,
        after: Option<UsageId>,
        limit: u32,
    ) -> StoreResult<Vec<RepriceRow>> {
        SqliteStore::usage_to_reprice(self, since, unpriced_only, after, limit).await
    }

    async fn set_usage_costs(&self, costs: &[(UsageId, Option<Priced>)]) -> StoreResult<()> {
        SqliteStore::set_usage_costs(self, costs).await
    }

    // ---- autonomy ----

    async fn wake_attempts(&self, q: &AttemptQuery, limit: u32) -> StoreResult<Vec<WakeAttempt>> {
        SqliteStore::wake_attempts(self, q, limit).await
    }

    async fn retained_wake_attempts(
        &self,
        task: Option<TaskId>,
        session: Option<SessionId>,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        SqliteStore::retained_wake_attempts(self, task, session, limit).await
    }

    async fn project_wake_attempts(
        &self,
        project: ProjectId,
        triggers: &[crate::domain::WakeTrigger],
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        SqliteStore::project_wake_attempts(self, project, triggers, limit).await
    }

    async fn autonomy_marks(
        &self,
        task: TaskId,
        owner: AgentId,
    ) -> StoreResult<crate::store::AutonomyMarks> {
        SqliteStore::autonomy_marks(self, task, owner).await
    }

    async fn autonomy_open_tasks(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<Task>> {
        SqliteStore::autonomy_open_tasks(self, project, now, limit).await
    }

    async fn autonomy_marks_many(
        &self,
        pairs: &[(TaskId, AgentId)],
    ) -> StoreResult<Vec<(TaskId, crate::store::AutonomyMarks)>> {
        SqliteStore::autonomy_marks_many(self, pairs).await
    }

    async fn autonomy_wake_counts(
        &self,
        tasks: &[(TaskId, OffsetDateTime)],
        triggers: Option<&[crate::domain::WakeTrigger]>,
    ) -> StoreResult<Vec<crate::store::TaskWakes>> {
        SqliteStore::autonomy_wake_counts(self, tasks, triggers).await
    }

    async fn autonomy_reopened_at(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, OffsetDateTime)>> {
        SqliteStore::autonomy_reopened_at(self, tasks).await
    }

    async fn autonomy_open_tasks_many(
        &self,
        projects: &[ProjectId],
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<(ProjectId, Task)>> {
        SqliteStore::autonomy_open_tasks_many(self, projects, now, limit).await
    }

    async fn autonomy_unblocks(&self, tasks: &[TaskId]) -> StoreResult<Vec<(TaskId, u32)>> {
        SqliteStore::autonomy_unblocks(self, tasks).await
    }

    async fn block_for_autonomy(
        &self,
        guard: &crate::store::AutonomyBlock,
        req: &TransitionRequest,
    ) -> StoreResult<Option<crate::store::Transitioned>> {
        SqliteStore::block_for_autonomy(self, guard, req).await
    }

    async fn put_autonomy_snapshot(
        &self,
        row: &crate::store::AutonomySnapshotRow,
    ) -> StoreResult<bool> {
        SqliteStore::put_autonomy_snapshot(self, row).await
    }

    async fn autonomy_snapshot(&self) -> StoreResult<Option<crate::store::AutonomySnapshotRow>> {
        SqliteStore::autonomy_snapshot(self).await
    }

    async fn write_leader_heartbeat(
        &self,
        holder: &str,
        beat_at: time::OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::write_leader_heartbeat(self, holder, beat_at).await
    }

    async fn leader_heartbeat(&self) -> StoreResult<Option<crate::store::LeaderHeartbeat>> {
        SqliteStore::leader_heartbeat(self).await
    }

    async fn create_ui_session(&self, session: &crate::store::UiSessionRow) -> StoreResult<()> {
        SqliteStore::create_ui_session(self, session).await
    }

    async fn ui_session(
        &self,
        id: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::UiSessionRow>> {
        SqliteStore::ui_session(self, id, now).await
    }

    async fn touch_ui_session(
        &self,
        id: &str,
        now: time::OffsetDateTime,
        stale_before: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::touch_ui_session(self, id, now, stale_before).await
    }

    async fn ui_session_realms(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<(String, String)>> {
        SqliteStore::ui_session_realms(self, now).await
    }

    async fn delete_ui_session(&self, id: &str) -> StoreResult<bool> {
        SqliteStore::delete_ui_session(self, id).await
    }

    async fn prune_ui_sessions(&self, now: time::OffsetDateTime) -> StoreResult<u64> {
        SqliteStore::prune_ui_sessions(self, now).await
    }

    async fn take_rate_token(
        &self,
        take: &crate::store::RateTake<'_>,
    ) -> StoreResult<crate::store::RateTaken> {
        SqliteStore::take_rate_token(self, take).await
    }

    async fn create_admin_grant(
        &self,
        row: &crate::store::AdminGrantRow,
        device_hash: &str,
        user_code_hash: &str,
    ) -> StoreResult<()> {
        SqliteStore::create_admin_grant(self, row, device_hash, user_code_hash).await
    }

    async fn pending_admin_grant(
        &self,
        user_code_hash: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::AdminGrantRow>> {
        SqliteStore::pending_admin_grant(self, user_code_hash, now).await
    }

    async fn decide_admin_grant(
        &self,
        id: uuid::Uuid,
        approve: bool,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::decide_admin_grant(self, id, approve, now).await
    }

    async fn poll_admin_grant(
        &self,
        device_hash: &str,
        grant_hash: &str,
        grant_expires_at: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<crate::store::AdminGrantPolled> {
        SqliteStore::poll_admin_grant(self, device_hash, grant_hash, grant_expires_at, now).await
    }

    async fn admin_grant_purpose(
        &self,
        grant_hash: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        SqliteStore::admin_grant_purpose(self, grant_hash, now).await
    }

    async fn set_github_token_expiry(
        &self,
        expiry: Option<(time::OffsetDateTime, &str)>,
    ) -> StoreResult<bool> {
        SqliteStore::set_github_token_expiry(self, expiry).await
    }

    async fn session_billing(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, crate::domain::Billing)>> {
        SqliteStore::session_billing(self, sessions).await
    }

    // ---- limits ----

    async fn record_account_limits(&self, r: &crate::store::LimitReport) -> StoreResult<u32> {
        SqliteStore::record_account_limits(self, r).await
    }

    async fn account_limits(
        &self,
        host: Option<&str>,
    ) -> StoreResult<Vec<crate::store::AccountLimit>> {
        SqliteStore::account_limits(self, host).await
    }

    async fn session_accounts(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, crate::store::AccountKey)>> {
        SqliteStore::session_accounts(self, sessions).await
    }

    async fn sweep_account_limits(&self, before: OffsetDateTime) -> StoreResult<u64> {
        SqliteStore::sweep_account_limits(self, before).await
    }

    async fn record_limit_stop(
        &self,
        r: &crate::store::LimitStopReport,
    ) -> StoreResult<crate::store::LimitWait> {
        SqliteStore::record_limit_stop(self, r).await
    }

    async fn limit_waits_for_session(
        &self,
        session: SessionId,
    ) -> StoreResult<Vec<crate::store::LimitWait>> {
        SqliteStore::limit_waits_for_session(self, session).await
    }

    async fn cancel_limit_continue(
        &self,
        session: SessionId,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::cancel_limit_continue(self, session, id, now).await
    }

    async fn due_limit_continues(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::LimitWait>> {
        SqliteStore::due_limit_continues(self, now, limit).await
    }

    async fn claim_limit_continue(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool> {
        SqliteStore::claim_limit_continue(self, id, now).await
    }

    async fn mark_limit_continue_sent(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool> {
        SqliteStore::mark_limit_continue_sent(self, id, now).await
    }

    // ---- metrics ----

    async fn record_delivery_merge(&self, w: &DeliveryMergeWrite<'_>) -> StoreResult<()> {
        SqliteStore::record_delivery_merge(self, w).await
    }

    async fn delivery_merge_hunks(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Vec<DeliveryMergeHunkRange>> {
        SqliteStore::delivery_merge_hunks(self, repo, number).await
    }

    async fn delivery_merge(&self, repo: &str, number: i64) -> StoreResult<Option<DeliveryMerge>> {
        SqliteStore::delivery_merge(self, repo, number).await
    }

    async fn velocity_merges(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<crate::store::VelocityMerge>> {
        SqliteStore::velocity_merges(self, filter).await
    }

    async fn feature_flow(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<crate::store::FeatureFlow>> {
        SqliteStore::feature_flow(self, filter).await
    }

    async fn wip_spans(&self, filter: &DeliveryMergeFilter) -> StoreResult<Vec<TaskSpan>> {
        SqliteStore::wip_spans(self, filter).await
    }

    async fn release_cadence(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<crate::store::ReleaseCadence> {
        SqliteStore::release_cadence(self, filter).await
    }

    async fn merge_queue_events(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<crate::store::MergeQueueEvent>> {
        SqliteStore::merge_queue_events(self, filter).await
    }

    async fn record_merge_queue_event(
        &self,
        w: &crate::store::MergeQueueEventWrite<'_>,
    ) -> StoreResult<bool> {
        SqliteStore::record_merge_queue_event(self, w).await
    }

    async fn delivery_merge_outcomes(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeOutcome>> {
        SqliteStore::delivery_merge_outcomes(self, filter).await
    }

    async fn delivery_merge_outcomes_by_project(
        &self,
        since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<Vec<(ProjectId, MergeOutcome)>> {
        SqliteStore::delivery_merge_outcomes_by_project(self, since, until).await
    }

    async fn delivery_followup_days(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<super::FollowupDay>> {
        SqliteStore::delivery_followup_days(self, filter).await
    }

    async fn process_metrics(&self, filter: &ProcessMetricsFilter) -> StoreResult<ProcessMetrics> {
        SqliteStore::process_metrics(self, filter).await
    }

    async fn record_ready_wait(&self, w: &ReadyWaitWrite<'_>) -> StoreResult<bool> {
        SqliteStore::record_ready_wait(self, w).await
    }

    async fn task_spans(&self, task: TaskId) -> StoreResult<Vec<TaskSpan>> {
        SqliteStore::task_spans(self, task).await
    }
    async fn backfill_task_spans(
        &self,
        limit: u32,
        now: OffsetDateTime,
    ) -> StoreResult<SpanBackfill> {
        SqliteStore::backfill_task_spans(self, limit, now).await
    }

    async fn task_spans_page(&self, q: &crate::store::SpanPage<'_>) -> StoreResult<Vec<TaskSpan>> {
        SqliteStore::task_spans_page(self, q).await
    }

    async fn task_delivery_waits(&self, task: TaskId) -> StoreResult<Vec<DeliveryWait>> {
        SqliteStore::task_delivery_waits(self, task).await
    }

    async fn delivery_wait_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<WaitSample>> {
        SqliteStore::delivery_wait_samples(self, filter).await
    }

    async fn process_metrics_raw(
        &self,
        filter: &ProcessMetricsFilter,
    ) -> StoreResult<ProcessMetrics> {
        SqliteStore::process_metrics_raw(self, filter).await
    }

    async fn push_to_deploy_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<FlowSample>> {
        SqliteStore::push_to_deploy_samples(self, filter).await
    }

    async fn metrics_counts(
        &self,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
    ) -> StoreResult<crate::store::MetricsCounts> {
        SqliteStore::metrics_counts(self, now, live_since).await
    }

    async fn db_stats(&self, table_rows: bool) -> StoreResult<crate::store::DbStats> {
        SqliteStore::db_stats(self, table_rows).await
    }

    fn forget_identity(&self) {}

    fn observe_pool_acquire(&self, observer: crate::store::AcquireObserver) {
        SqliteStore::observe_pool_acquire(self, observer);
    }

    async fn archive_schema(&self) -> StoreResult<super::archive::ArchiveSchema> {
        SqliteStore::archive_schema(self).await
    }

    async fn sqlite_backup_into(&self, dest: &std::path::Path) -> StoreResult<()> {
        SqliteStore::sqlite_backup_into(self, dest).await
    }

    async fn archive_counts(&self) -> StoreResult<std::collections::BTreeMap<String, u64>> {
        SqliteStore::archive_counts(self).await
    }

    async fn archive_export(&self, sink: &mut dyn super::archive::ArchiveSink) -> StoreResult<()> {
        SqliteStore::archive_export(self, sink).await
    }

    async fn archive_import(
        &self,
        plan: &super::archive::ImportPlan,
        source: &mut dyn super::archive::ArchiveSource,
    ) -> StoreResult<super::archive::ImportOutcome> {
        SqliteStore::archive_import(self, plan, source).await
    }

    // ---- session handoff ----

    async fn create_handoff(&self, h: &super::NewHandoff) -> StoreResult<Option<super::Handoff>> {
        SqliteStore::create_handoff(self, h).await
    }

    async fn handoffs_of_sessions(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<crate::store::Handoff>> {
        SqliteStore::handoffs_of_sessions(self, sessions).await
    }

    async fn live_handoff(&self, session: SessionId) -> StoreResult<Option<super::Handoff>> {
        SqliteStore::live_handoff(self, session).await
    }

    async fn get_handoff(
        &self,
        id: crate::domain::HandoffId,
    ) -> StoreResult<Option<super::Handoff>> {
        SqliteStore::get_handoff(self, id).await
    }

    async fn transition_handoff(
        &self,
        id: crate::domain::HandoffId,
        from: &[crate::domain::HandoffState],
        c: &super::HandoffChange<'_>,
    ) -> StoreResult<Option<super::Handoff>> {
        SqliteStore::transition_handoff(self, id, from, c).await
    }

    async fn list_handoffs(&self, q: &super::HandoffQuery) -> StoreResult<Vec<super::Handoff>> {
        SqliteStore::list_handoffs(self, q).await
    }

    async fn due_handoffs(
        &self,
        composing_before: OffsetDateTime,
        resetting_before: OffsetDateTime,
    ) -> StoreResult<Vec<super::Handoff>> {
        SqliteStore::due_handoffs(self, composing_before, resetting_before).await
    }

    async fn handoff_tick_due(&self, consumed_since: OffsetDateTime) -> StoreResult<bool> {
        SqliteStore::handoff_tick_due(self, consumed_since).await
    }

    async fn record_runtime(&self, r: &super::RuntimeReport<'_>) -> StoreResult<()> {
        SqliteStore::record_runtime(self, r).await
    }

    async fn session_runtime(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<super::SessionRuntime>> {
        SqliteStore::session_runtime(self, sessions).await
    }

    async fn rekey_match(&self, m: &super::RekeyMatch<'_>) -> StoreResult<Option<super::Handoff>> {
        SqliteStore::rekey_match(self, m).await
    }

    async fn rekey_session(
        &self,
        from: SessionId,
        to: SessionId,
        handoff: crate::domain::HandoffId,
        trigger: crate::domain::HandoffTrigger,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::RekeyOutcome>> {
        SqliteStore::rekey_session(self, from, to, handoff, trigger, now).await
    }

    async fn retarget_handoff(
        &self,
        id: crate::domain::HandoffId,
        from: SessionId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::Handoff>> {
        SqliteStore::retarget_handoff(self, id, from, to, now).await
    }

    async fn consume_handoff(
        &self,
        id: crate::domain::HandoffId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::Handoff>> {
        SqliteStore::consume_handoff(self, id, to, now).await
    }

    async fn enqueue_engine_work(
        &self,
        w: &super::NewEngineWork<'_>,
    ) -> StoreResult<super::EngineWork> {
        SqliteStore::enqueue_engine_work(self, w).await
    }

    async fn claim_engine_work(
        &self,
        now: OffsetDateTime,
        lease_for: TimeDuration,
    ) -> StoreResult<Option<super::EngineWork>> {
        SqliteStore::claim_engine_work(self, now, lease_for).await
    }

    async fn finish_engine_work(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: super::WorkEnd<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::finish_engine_work(self, id, lease_token, end, now).await
    }

    async fn engine_work(&self, key: &super::PrKey) -> StoreResult<Option<super::EngineWork>> {
        SqliteStore::engine_work(self, key).await
    }

    async fn next_engine_work_due(&self) -> StoreResult<Option<time::OffsetDateTime>> {
        SqliteStore::next_engine_work_due(self).await
    }

    async fn upsert_pr_snapshot(&self, s: &super::SnapshotWrite<'_>) -> StoreResult<bool> {
        SqliteStore::upsert_pr_snapshot(self, s).await
    }

    async fn insert_pr_snapshot(&self, s: &super::SnapshotWrite<'_>) -> StoreResult<bool> {
        SqliteStore::insert_pr_snapshot(self, s).await
    }

    async fn replace_pr_snapshot(
        &self,
        s: &super::SnapshotWrite<'_>,
        expected_revision: i64,
    ) -> StoreResult<bool> {
        SqliteStore::replace_pr_snapshot(self, s, expected_revision).await
    }

    async fn write_pr_snapshot_merge(
        &self,
        s: &super::SnapshotWrite<'_>,
        expected_revision: Option<i64>,
        merge: Option<&DeliveryMergeWrite<'_>>,
    ) -> StoreResult<bool> {
        SqliteStore::write_pr_snapshot_merge(self, s, expected_revision, merge).await
    }

    async fn record_patch_drift(&self, rows: &[super::PatchDriftWrite<'_>]) -> StoreResult<()> {
        SqliteStore::record_patch_drift(self, rows).await
    }

    async fn patch_drift(&self, since: time::Date) -> StoreResult<Vec<super::PatchDriftRow>> {
        SqliteStore::patch_drift(self, since).await
    }

    async fn prune_patch_drift(&self, before: time::Date) -> StoreResult<u64> {
        SqliteStore::prune_patch_drift(self, before).await
    }

    async fn pr_snapshot(&self, key: &super::PrKey) -> StoreResult<Option<super::StoredSnapshot>> {
        SqliteStore::pr_snapshot(self, key).await
    }

    async fn pr_snapshots(&self, keys: &[super::PrKey]) -> StoreResult<Vec<super::StoredSnapshot>> {
        SqliteStore::pr_snapshots(self, keys).await
    }

    async fn repo_pr_snapshots(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<super::StoredSnapshot>> {
        SqliteStore::repo_pr_snapshots(self, forge, host, repo_path).await
    }

    async fn mark_pr_gone(&self, key: &super::PrKey, at: time::OffsetDateTime) -> StoreResult<()> {
        SqliteStore::mark_pr_gone(self, key, at).await
    }

    async fn clear_found_prs(&self, forge: &str, host: &str, repo_path: &str) -> StoreResult<u64> {
        SqliteStore::clear_found_prs(self, forge, host, repo_path).await
    }

    async fn repo_prs_gone(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<(i64, time::OffsetDateTime)>> {
        SqliteStore::repo_prs_gone(self, forge, host, repo_path).await
    }

    async fn open_snapshots_by_branch(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
        branch: &str,
        side: super::BranchSide,
    ) -> StoreResult<Vec<super::StoredSnapshot>> {
        SqliteStore::open_snapshots_by_branch(self, forge, host, repo_path, branch, side).await
    }

    async fn prune_engine_log(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<super::EnginePruned> {
        SqliteStore::prune_engine_log(self, before, batch).await
    }

    async fn record_engine_action(
        &self,
        w: &super::EngineActionWrite<'_>,
    ) -> StoreResult<super::EngineAction> {
        SqliteStore::record_engine_action(self, w).await
    }

    async fn engine_action_done(&self, idempotency_key: &str) -> StoreResult<bool> {
        SqliteStore::engine_action_done(self, idempotency_key).await
    }

    async fn list_engine_actions(
        &self,
        f: &super::EngineActionFilter,
    ) -> StoreResult<Vec<super::EngineAction>> {
        SqliteStore::list_engine_actions(self, f).await
    }

    async fn engine_dequeue_removal_counts_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<super::EngineDequeueReasonCount>> {
        SqliteStore::engine_dequeue_removal_counts_since(self, since).await
    }

    async fn repeated_dequeues_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<super::RepeatedDequeue>> {
        SqliteStore::repeated_dequeues_since(self, since).await
    }

    async fn latest_engine_actions_for_task(
        &self,
        task: uuid::Uuid,
    ) -> StoreResult<Vec<super::EngineAction>> {
        SqliteStore::latest_engine_actions_for_task(self, task).await
    }

    async fn put_engine_mark(&self, m: &super::EngineMarkWrite<'_>) -> StoreResult<bool> {
        SqliteStore::put_engine_mark(self, m).await
    }

    async fn put_engine_mark_and_enqueue(
        &self,
        marks: &[super::EngineMarkWrite<'_>],
        w: &super::NewEngineWork<'_>,
    ) -> StoreResult<()> {
        SqliteStore::put_engine_mark_and_enqueue(self, marks, w).await
    }

    async fn put_engine_mark_capped(
        &self,
        m: &super::EngineMarkWrite<'_>,
        rules: &[&str],
        cap: i64,
    ) -> StoreResult<bool> {
        SqliteStore::put_engine_mark_capped(self, m, rules, cap).await
    }

    async fn update_engine_mark(&self, m: &super::EngineMarkWrite<'_>) -> StoreResult<bool> {
        SqliteStore::update_engine_mark(self, m).await
    }

    async fn merge_engine_mark(&self, m: &super::EngineMarkWrite<'_>) -> StoreResult<()> {
        SqliteStore::merge_engine_mark(self, m).await
    }

    async fn engine_marks(&self, key: &super::PrKey) -> StoreResult<Vec<super::EngineMark>> {
        SqliteStore::engine_marks(self, key).await
    }

    async fn latest_engine_actions_of_rule(
        &self,
        rule: &str,
        keys: &[super::PrKey],
    ) -> StoreResult<Vec<super::EngineAction>> {
        SqliteStore::latest_engine_actions_of_rule(self, rule, keys).await
    }

    async fn engine_marks_of_rule(
        &self,
        rule: &str,
        keys: &[super::PrKey],
    ) -> StoreResult<Vec<super::EngineMark>> {
        SqliteStore::engine_marks_of_rule(self, rule, keys).await
    }

    async fn live_task_marks(
        &self,
        rule: &str,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<super::EngineMark>> {
        SqliteStore::live_task_marks(self, rule, forge, host, repo_path).await
    }

    async fn ended_followup_prs(&self) -> StoreResult<Vec<(TaskId, super::PrKey)>> {
        SqliteStore::ended_followup_prs(self).await
    }

    async fn claim_engine_send(
        &self,
        c: &super::EngineSendClaim<'_>,
    ) -> StoreResult<super::SendClaim> {
        SqliteStore::claim_engine_send(self, c).await
    }

    async fn finish_engine_send(&self, f: &super::EngineSendFinish<'_>) -> StoreResult<bool> {
        SqliteStore::finish_engine_send(self, f).await
    }

    async fn seed_engine_send(&self, s: &super::EngineSendSeed<'_>) -> StoreResult<bool> {
        SqliteStore::seed_engine_send(self, s).await
    }

    async fn engine_send(&self, send_key: &str) -> StoreResult<Option<super::EngineSend>> {
        SqliteStore::engine_send(self, send_key).await
    }

    async fn upsert_shadow_diff(
        &self,
        d: &super::ShadowDiffWrite<'_>,
    ) -> StoreResult<super::ShadowDiff> {
        SqliteStore::upsert_shadow_diff(self, d).await
    }

    async fn list_shadow_diffs(
        &self,
        f: &super::ShadowDiffFilter,
    ) -> StoreResult<Vec<super::ShadowDiff>> {
        SqliteStore::list_shadow_diffs(self, f).await
    }

    async fn record_engine_observation(
        &self,
        o: &super::NewEngineObservation<'_>,
    ) -> StoreResult<()> {
        SqliteStore::record_engine_observation(self, o).await
    }

    async fn finish_engine_work_logged(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: super::WorkEnd<'_>,
        now: OffsetDateTime,
        log: &super::NewEngineObservation<'_>,
    ) -> StoreResult<bool> {
        SqliteStore::finish_engine_work_logged(self, id, lease_token, end, now, Some(log)).await
    }

    async fn latest_engine_observations(&self) -> StoreResult<Vec<super::EngineObservation>> {
        SqliteStore::latest_engine_observations(self).await
    }

    async fn record_engine_pass(&self, pass: &super::EnginePass) -> StoreResult<()> {
        SqliteStore::record_engine_pass(self, pass).await
    }

    async fn last_engine_pass(&self) -> StoreResult<Option<super::EnginePass>> {
        SqliteStore::last_engine_pass(self).await
    }

    async fn engine_observation_tally(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<super::ObservationTally>> {
        SqliteStore::engine_observation_tally(self, since).await
    }

    async fn list_engine_work(&self, limit: u32) -> StoreResult<Vec<super::EngineWork>> {
        SqliteStore::list_engine_work(self, limit).await
    }

    async fn engine_snapshot_counts(&self) -> StoreResult<Vec<super::RepoSnapshotCount>> {
        SqliteStore::engine_snapshot_counts(self).await
    }

    async fn put_forge_credential(
        &self,
        c: &super::NewForgeCredential<'_>,
    ) -> StoreResult<super::ForgeCredentialInfo> {
        SqliteStore::put_forge_credential(self, c).await
    }

    async fn forge_credential_sealed(
        &self,
        forge: &str,
        host: &str,
        kind: super::ForgeCredentialKind,
        purpose: super::CredentialPurpose,
    ) -> StoreResult<Option<super::SealedForgeCredential>> {
        SqliteStore::forge_credential_sealed(self, forge, host, kind, purpose).await
    }

    async fn list_forge_credentials(&self) -> StoreResult<Vec<super::ForgeCredentialInfo>> {
        SqliteStore::list_forge_credentials(self).await
    }

    async fn set_forge_credential_status(
        &self,
        id: uuid::Uuid,
        status: super::ForgeCredentialStatus,
        reason: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::set_forge_credential_status(self, id, status, reason, now).await
    }

    async fn touch_forge_credential(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<()> {
        SqliteStore::touch_forge_credential(self, id, now).await
    }

    async fn upsert_forge_account(
        &self,
        a: &super::ForgeAccountWrite<'_>,
    ) -> StoreResult<super::ForgeAccount> {
        SqliteStore::upsert_forge_account(self, a).await
    }

    async fn list_forge_accounts(
        &self,
        forge: &str,
        host: &str,
    ) -> StoreResult<Vec<super::ForgeAccount>> {
        SqliteStore::list_forge_accounts(self, forge, host).await
    }

    async fn set_forge_account_status(
        &self,
        forge: &str,
        host: &str,
        external_id: &str,
        status: super::AccountStatus,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::set_forge_account_status(self, forge, host, external_id, status, now).await
    }

    async fn put_config_snapshot(&self, x: &ConfigSnapshotWrite) -> StoreResult<ConfigSnapshot> {
        SqliteStore::put_config_snapshot(self, x).await
    }
    async fn put_config_blob(&self, x: &ConfigBlobWrite) -> StoreResult<()> {
        SqliteStore::put_config_blob(self, x).await
    }
    async fn apply_config_snapshot(
        &self,
        snapshot: &ConfigSnapshotWrite,
        replaces: Option<uuid::Uuid>,
        supersede: Option<&str>,
        changes: &[PendingChangeWrite],
        fence: Option<&str>,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        SqliteStore::apply_config_snapshot(self, snapshot, replaces, supersede, changes, fence)
            .await
    }
    async fn live_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        SqliteStore::live_config_snapshots(self).await
    }
    async fn open_pending_changes(&self) -> StoreResult<Vec<PendingChange>> {
        SqliteStore::open_pending_changes(self).await
    }
    async fn approve_pending_change(
        &self,
        id: uuid::Uuid,
        actor: &str,
        snapshot: &ConfigSnapshotWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<bool> {
        SqliteStore::approve_pending_change(self, id, actor, snapshot, replaces).await
    }
    async fn refused_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        SqliteStore::refused_config_snapshots(self).await
    }
    async fn put_snapshot_file(&self, x: &SnapshotFileWrite) -> StoreResult<()> {
        SqliteStore::put_snapshot_file(self, x).await
    }
    async fn create_pending_change(&self, x: &PendingChangeWrite) -> StoreResult<PendingChange> {
        SqliteStore::create_pending_change(self, x).await
    }
    async fn replace_pending_change(
        &self,
        x: &PendingChangeWrite,
        replace: &crate::store::PendingChangeReplace,
    ) -> StoreResult<Option<PendingChange>> {
        SqliteStore::replace_pending_change(self, x, replace).await
    }
    async fn find_pending_change(
        &self,
        kind: &str,
        subject: &str,
    ) -> StoreResult<Option<PendingChange>> {
        SqliteStore::find_pending_change(self, kind, subject).await
    }
    async fn decide_pending_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
    ) -> StoreResult<PendingChange> {
        SqliteStore::decide_pending_change(self, id, state, actor, now).await
    }
    async fn approve_extension_config_change(
        &self,
        review: &ExtensionConfigReviewWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<()> {
        SqliteStore::approve_extension_config_change(self, review, replaces).await
    }
    async fn approve_registry_config_change(
        &self,
        review: &RegistryConfigReviewWrite,
    ) -> StoreResult<()> {
        SqliteStore::approve_registry_config_change(self, review).await
    }
    async fn put_extension_registry(
        &self,
        x: &ExtensionRegistryWrite,
    ) -> StoreResult<ExtensionRegistry> {
        SqliteStore::put_extension_registry(self, x).await
    }
    async fn list_extension_registries(&self) -> StoreResult<Vec<ExtensionRegistry>> {
        SqliteStore::list_extension_registries(self).await
    }
    async fn latest_config_snapshot(
        &self,
        source_id: uuid::Uuid,
        commit_sha: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        SqliteStore::latest_config_snapshot(self, source_id, commit_sha).await
    }
    async fn registry_entry_read(
        &self,
        source_id: uuid::Uuid,
        name: &str,
        version: &str,
        checksum: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        SqliteStore::registry_entry_read(self, source_id, name, version, checksum).await
    }
    async fn publish_registry_read(
        &self,
        read: &super::RegistryReadWrite,
    ) -> StoreResult<super::RegistryReadOutcome> {
        SqliteStore::publish_registry_read(self, read).await
    }
    async fn update_extension_registry(
        &self,
        id: uuid::Uuid,
        commit_sha: Option<&str>,
        state: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<ExtensionRegistry>> {
        SqliteStore::update_extension_registry(self, id, commit_sha, state, now).await
    }
    async fn put_config_binding(
        &self,
        x: &super::ConfigBindingWrite,
    ) -> StoreResult<super::ConfigBinding> {
        SqliteStore::put_config_binding(self, x).await
    }
    async fn get_config_binding(&self) -> StoreResult<Option<super::ConfigBinding>> {
        SqliteStore::get_config_binding(self).await
    }
    async fn queue_config_sync(
        &self,
        repo: &str,
        branch: &str,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::queue_config_sync(self, repo, branch, commit, now).await
    }
    async fn claim_config_sync(
        &self,
        token: &str,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Option<super::ConfigBinding>> {
        SqliteStore::claim_config_sync(self, token, until, now).await
    }
    async fn finish_config_sync(
        &self,
        token: &str,
        seen: Option<&str>,
        synced: Option<&str>,
        error: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::finish_config_sync(self, token, seen, synced, error, now).await
    }
    async fn queue_project_config_sync(
        &self,
        project: ProjectId,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::queue_project_config_sync(self, project, commit, now).await
    }
    async fn claim_project_config_syncs(
        &self,
        projects: &[ProjectId],
        limit: u32,
        stale_before: OffsetDateTime,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<super::QueuedEffect>> {
        SqliteStore::claim_project_config_syncs(self, projects, limit, stale_before, until, now)
            .await
    }
    async fn finish_project_config_sync(
        &self,
        finish: &super::ProjectConfigSyncFinish,
    ) -> StoreResult<bool> {
        SqliteStore::finish_project_config_sync(self, finish).await
    }
    async fn project_config_sync_error(&self, project: ProjectId) -> StoreResult<Option<String>> {
        SqliteStore::project_config_sync_error(self, project).await
    }
    async fn record_source_poll(&self, poll: &crate::store::SourcePollWrite) -> StoreResult<bool> {
        SqliteStore::record_source_poll(self, poll).await
    }
    async fn decide_source_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
        apply: Option<&crate::store::SourceMove>,
    ) -> StoreResult<bool> {
        SqliteStore::decide_source_change(self, id, state, actor, now, apply).await
    }
    async fn put_source(&self, x: &AgentSourceWrite) -> StoreResult<AgentSource> {
        SqliteStore::put_source(self, x).await
    }
    async fn put_source_guarded(
        &self,
        x: &AgentSourceWrite,
        expect_rev: &str,
        expect_policy: &str,
    ) -> StoreResult<AgentSource> {
        SqliteStore::put_source_guarded(self, x, expect_rev, expect_policy).await
    }
    async fn list_sources(&self) -> StoreResult<Vec<AgentSource>> {
        SqliteStore::list_sources(self).await
    }
    async fn set_source_facts(
        &self,
        id: uuid::Uuid,
        license: Option<&str>,
        behind: Option<(i64, &str)>,
    ) -> StoreResult<()> {
        SqliteStore::set_source_facts(self, id, license, behind).await
    }
    async fn remove_source(&self, id: uuid::Uuid) -> StoreResult<()> {
        SqliteStore::remove_source(self, id).await
    }
    async fn set_source_auto_install(&self, id: uuid::Uuid, on: bool) -> StoreResult<bool> {
        SqliteStore::set_source_auto_install(self, id, on).await
    }
    async fn set_source_applies_to(
        &self,
        id: uuid::Uuid,
        applies_to: &serde_json::Value,
    ) -> StoreResult<bool> {
        SqliteStore::set_source_applies_to(self, id, applies_to).await
    }
    async fn set_source_disable(
        &self,
        project: uuid::Uuid,
        kind: &str,
        target: &str,
        disabled: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::set_source_disable(self, project, kind, target, disabled, now).await
    }
    async fn source_disables(&self, project: uuid::Uuid) -> StoreResult<Vec<SourceDisable>> {
        SqliteStore::source_disables(self, project).await
    }
    async fn replace_plugin_installs(
        &self,
        report: &crate::store::PluginInstallReport,
    ) -> StoreResult<()> {
        SqliteStore::replace_plugin_installs(self, report).await
    }
    async fn list_plugin_installs(&self) -> StoreResult<Vec<crate::store::PluginInstall>> {
        SqliteStore::list_plugin_installs(self).await
    }
    async fn put_plugin_answer(&self, answer: &crate::store::PluginAnswer) -> StoreResult<()> {
        SqliteStore::put_plugin_answer(self, answer).await
    }
    async fn plugin_answers(
        &self,
        host: &str,
        harness: &str,
    ) -> StoreResult<Vec<crate::store::PluginAnswer>> {
        SqliteStore::plugin_answers(self, host, harness).await
    }
    async fn list_plugin_answers(&self) -> StoreResult<Vec<crate::store::PluginAnswer>> {
        SqliteStore::list_plugin_answers(self).await
    }
    async fn delete_plugin_answer(&self, key: &crate::store::PluginAnswerKey) -> StoreResult<bool> {
        SqliteStore::delete_plugin_answer(self, key).await
    }
    async fn put_extension_approval(&self, x: &ExtensionApprovalWrite) -> StoreResult<()> {
        SqliteStore::put_extension_approval(self, x).await
    }
    async fn extension_approvals(
        &self,
        project_id: uuid::Uuid,
    ) -> StoreResult<Vec<ExtensionApproval>> {
        SqliteStore::extension_approvals(self, project_id).await
    }
    async fn all_extension_approvals(&self) -> StoreResult<Vec<ExtensionApproval>> {
        SqliteStore::all_extension_approvals(self).await
    }
    async fn event_sinks(&self) -> StoreResult<Vec<EventSink>> {
        SqliteStore::event_sinks(self).await
    }
    async fn claim_event_sink(&self, claim: &EventSinkClaim) -> StoreResult<Option<EventSink>> {
        SqliteStore::claim_event_sink(self, claim).await
    }
    async fn settle_event_sink(&self, settle: &EventSinkSettle) -> StoreResult<bool> {
        SqliteStore::settle_event_sink(self, settle).await
    }
    async fn set_registry_secret(
        &self,
        id: uuid::Uuid,
        sealed: &[u8],
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::set_registry_secret(self, id, sealed, now).await
    }
    async fn registry_secret(&self, id: uuid::Uuid) -> StoreResult<Option<Vec<u8>>> {
        SqliteStore::registry_secret(self, id).await
    }
    async fn pin_extension_tools(
        &self,
        key: &crate::store::ExtensionKey,
        tools_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        SqliteStore::pin_extension_tools(self, key, tools_hash, now).await
    }
    async fn append_extension_audit(&self, x: &ExtensionAuditWrite) -> StoreResult<()> {
        SqliteStore::append_extension_audit(self, x).await
    }
    async fn extension_audit(&self, limit: u32) -> StoreResult<Vec<ExtensionAudit>> {
        SqliteStore::extension_audit(self, limit).await
    }

    async fn claim_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::claim_webhook_delivery(self, forge, host, delivery_id, now).await
    }

    async fn finish_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        SqliteStore::finish_webhook_delivery(self, forge, host, delivery_id, now).await
    }

    async fn enqueue_webhook_delivery(&self, w: &super::WebhookEnqueue<'_>) -> StoreResult<bool> {
        SqliteStore::enqueue_webhook_delivery(self, w).await
    }

    async fn claim_webhook_deliveries(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<super::QueuedWebhook>> {
        SqliteStore::claim_webhook_deliveries(self, now, limit).await
    }

    async fn renew_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        SqliteStore::renew_webhook_delivery(self, forge, host, delivery_id, attempts, now).await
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
        SqliteStore::settle_webhook_delivery(self, forge, host, delivery_id, attempts, settle, now)
            .await
    }

    async fn record_webhook(&self, r: &super::WebhookRecord<'_>) -> StoreResult<()> {
        SqliteStore::add_webhook_health(self, &[super::WebhookHealthRow::of(r)]).await
    }

    async fn add_webhook_health(&self, rows: &[super::WebhookHealthRow]) -> StoreResult<()> {
        SqliteStore::add_webhook_health(self, rows).await
    }

    async fn webhook_health(
        &self,
        forge: &str,
        since: time::Date,
    ) -> StoreResult<Vec<super::WebhookHealthRow>> {
        SqliteStore::webhook_health(self, forge, since).await
    }

    async fn prune_webhook_log(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        SqliteStore::prune_webhook_log(self, before, batch).await
    }
}

#[cfg(test)]
mod pool_options_tests {
    use super::{DatabasePoolOptions, sqlite_pool_options};
    use std::time::Duration;

    #[test]
    fn sqlite_pool_size_preserves_defaults_and_single_connection_memory() {
        let size = |n| DatabasePoolOptions {
            max_connections: n,
            ..DatabasePoolOptions::default()
        };
        assert_eq!(
            sqlite_pool_options(false, &size(None)).get_max_connections(),
            10
        );
        assert_eq!(
            sqlite_pool_options(false, &size(Some(4))).get_max_connections(),
            4
        );
        assert_eq!(
            sqlite_pool_options(true, &size(Some(4))).get_max_connections(),
            1
        );
    }

    #[test]
    fn sqlite_pool_min_and_idle_apply_to_files_but_not_memory() {
        let default = sqlite_pool_options(false, &DatabasePoolOptions::default());
        assert_eq!(default.get_min_connections(), 0);
        assert_eq!(default.get_idle_timeout(), Some(Duration::from_secs(600)));
        let tuned = DatabasePoolOptions {
            min_connections: Some(2),
            idle_timeout_secs: Some(30),
            ..DatabasePoolOptions::default()
        };
        let file = sqlite_pool_options(false, &tuned);
        assert_eq!(file.get_min_connections(), 2);
        assert_eq!(file.get_idle_timeout(), Some(Duration::from_secs(30)));
        let memory = sqlite_pool_options(true, &tuned);
        assert_eq!(memory.get_min_connections(), 1);
        assert_eq!(memory.get_idle_timeout(), None);
    }
}
