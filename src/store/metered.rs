//! [`MeteredStore`]: a `Store` that times every call into `axl_store_query_seconds{method}`.
//!
//! `AppState::new` wraps the store in it, so every service, handler and loop is measured.
//! Each method is a one-line delegate whose label is the trait method's name; the trait is
//! implemented in full (no default method left to fall through), so a new trait method that
//! is not delegated here does not compile.
//!
//! With a [`StoreCache`] (`with_cache`, which `AppState::new` sets), it also serves the
//! settings and per-host `account_limits` reads from the cache and clears it after the
//! writes that change them. A cache hit is not a query, so it is not timed: the histogram
//! counts only the reads that reached the database. The cache also holds the server settings
//! and the identity rows (projects and agents; see `store::cache`), cleared after
//! the writes that change them here.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use time::{Duration, OffsetDateTime};

use super::cache::{IdentityKey, IdentityRow, StoreCache};
use super::*;
use crate::domain::*;
use crate::metrics::Metrics;
use crate::settings::{SettingEvent, SettingScope, StoredSetting};

/// Delegates every call to `inner`, recording how long it took in `metrics`.
/// The most agents `list_agents` puts in the identity cache (a quarter of its capacity).
const IDENTITY_FILL_MAX: usize = crate::store::cache::MAX_ENTRIES / 4;

pub struct MeteredStore {
    inner: Arc<dyn Store>,
    metrics: Arc<Metrics>,
    cache: Option<Arc<StoreCache>>,
}

impl MeteredStore {
    /// Also installs the inner store's pool-checkout observer, so checkout waits land in
    /// `axl_db_pool_acquire_seconds`.
    pub fn new(inner: Arc<dyn Store>, metrics: Arc<Metrics>) -> Self {
        let observer = metrics.clone();
        inner.observe_pool_acquire(Arc::new(move |waited| {
            observer.pool_acquire(waited);
            let _ = REQUEST_TALLY.try_with(|t| t.acquired(waited));
        }));
        Self {
            inner,
            metrics,
            cache: None,
        }
    }

    /// Serves settings and `account_limits` reads from `cache` (see the module docs).
    pub fn with_cache(mut self, cache: Arc<StoreCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    fn clear_settings(&self) {
        if let Some(c) = &self.cache {
            c.clear_settings();
        }
    }

    fn clear_limits(&self) {
        if let Some(c) = &self.cache {
            c.clear_limits();
        }
    }

    /// After a write that can change an existing project or agent.
    fn clear_identity(&self) {
        if let Some(c) = &self.cache {
            c.clear_identity();
        }
    }

    /// After a call that may have created a project.
    fn clear_project_list(&self) {
        if let Some(c) = &self.cache {
            c.clear_project_list();
        }
    }

    /// `read` (timed under `method`) through the identity cache under `key`: `to_row` says
    /// what of its result is kept (`None`: nothing, as for a row not found), `from_row`
    /// turns a kept entry back into the result.
    async fn identity_read<T>(
        &self,
        method: &'static str,
        key: IdentityKey,
        read: impl Future<Output = StoreResult<T>>,
        to_row: impl Fn(&T) -> Option<IdentityRow>,
        from_row: impl Fn(IdentityRow) -> Option<T>,
    ) -> StoreResult<T> {
        Ok(self
            .identity_read_or_miss(method, key, read, to_row, from_row)
            .await?
            .0)
    }

    /// `identity_read`, and whether `read` ran (a miss).
    async fn identity_read_or_miss<T>(
        &self,
        method: &'static str,
        key: IdentityKey,
        read: impl Future<Output = StoreResult<T>>,
        to_row: impl Fn(&T) -> Option<IdentityRow>,
        from_row: impl Fn(IdentityRow) -> Option<T>,
    ) -> StoreResult<(T, bool)> {
        let Some(cache) = &self.cache else {
            return Ok((self.timed(method, read).await?, true));
        };
        let ticket = match cache.identity(&key) {
            Ok(row) => match from_row(row) {
                Some(hit) => return Ok((hit, false)),
                // Never: each key holds one kind of row. Read through, keep nothing.
                None => return Ok((self.timed(method, read).await?, true)),
            },
            Err(ticket) => ticket,
        };
        let out = self.timed(method, read).await?;
        if let Some(row) = to_row(&out) {
            cache.put_identity(key, row, ticket);
        }
        Ok((out, true))
    }

    /// Runs `call` and records its duration under `method`, whether it failed or not, and
    /// in the request's [`StoreTally`] when one is in scope.
    async fn timed<T>(&self, method: &'static str, call: impl Future<Output = T>) -> T {
        let started = Instant::now();
        let out = call.await;
        let took = started.elapsed();
        self.metrics.store_query(method, took);
        let _ = REQUEST_TALLY.try_with(|t| t.record(method, took));
        out
    }
}

/// What of a project lookup the identity cache keeps: the project, never its absence.
fn opt_project_row(p: &Option<Project>) -> Option<IdentityRow> {
    p.clone().map(IdentityRow::Project)
}

fn row_opt_project(row: IdentityRow) -> Option<Option<Project>> {
    match row {
        IdentityRow::Project(p) => Some(Some(p)),
        _ => None,
    }
}

tokio::task_local! {
    /// The store calls of the request being served (`StoreTally::scope`).
    static REQUEST_TALLY: Arc<StoreTally>;
}

/// The store calls one request made, for its `Server-Timing` header and the slow request
/// log (`http::timing`): how many reached the database and their summed time (calls run side
/// by side add up, so it can exceed the request's wall time), by method, and the pool
/// checkouts they made with their summed wait. Only calls made on the request's own task
/// count; work it spawns does not.
#[derive(Debug, Default)]
pub struct StoreTally {
    calls: std::sync::atomic::AtomicU64,
    nanos: std::sync::atomic::AtomicU64,
    acquires: std::sync::atomic::AtomicU64,
    acquire_nanos: std::sync::atomic::AtomicU64,
    by_method: std::sync::Mutex<std::collections::HashMap<&'static str, (u64, u64)>>,
}

/// One store method's share of a request (`StoreTally::top`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodTally {
    pub method: &'static str,
    pub calls: u64,
    pub elapsed: std::time::Duration,
}

fn nanos_of(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

impl StoreTally {
    fn record(&self, method: &'static str, took: std::time::Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        self.calls.fetch_add(1, Relaxed);
        let nanos = nanos_of(took);
        self.nanos.fetch_add(nanos, Relaxed);
        if let Ok(mut m) = self.by_method.lock() {
            let slot = m.entry(method).or_default();
            slot.0 += 1;
            slot.1 = slot.1.saturating_add(nanos);
        }
    }

    /// A pool checkout made for one of the request's calls, and how long it waited.
    fn acquired(&self, waited: std::time::Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        self.acquires.fetch_add(1, Relaxed);
        self.acquire_nanos.fetch_add(nanos_of(waited), Relaxed);
    }

    /// Runs `fut` with `tally` counting its store calls.
    pub async fn scope<F: Future>(tally: Arc<Self>, fut: F) -> F::Output {
        REQUEST_TALLY.scope(tally, fut).await
    }

    /// The store calls counted so far.
    pub fn calls(&self) -> u64 {
        self.calls.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Their summed time.
    pub fn elapsed(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.nanos.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The pool checkouts counted so far. On Postgres each is one transaction: its `BEGIN`
    /// batch and its `ROLLBACK` or `COMMIT` are a round trip each on top of its statements.
    pub fn acquires(&self) -> u64 {
        self.acquires.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Their summed wait for a free connection.
    pub fn acquire_wait(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(
            self.acquire_nanos
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// The `n` methods that took the most summed time, most first (ties: more calls first,
    /// then by name).
    pub fn top(&self, n: usize) -> Vec<MethodTally> {
        let Ok(m) = self.by_method.lock() else {
            return Vec::new();
        };
        let mut out: Vec<MethodTally> = m
            .iter()
            .map(|(method, (calls, nanos))| MethodTally {
                method,
                calls: *calls,
                elapsed: std::time::Duration::from_nanos(*nanos),
            })
            .collect();
        out.sort_by(|a, b| {
            b.elapsed
                .cmp(&a.elapsed)
                .then(b.calls.cmp(&a.calls))
                .then(a.method.cmp(b.method))
        });
        out.truncate(n);
        out
    }
}

#[async_trait]
impl Store for MeteredStore {
    async fn ping(&self) -> StoreResult<()> {
        self.timed("ping", self.inner.ping()).await
    }

    fn scope_id(&self) -> ScopeId {
        self.inner.scope_id()
    }

    async fn insert_token(
        &self,
        id: TokenId,
        label: &str,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed(
            "insert_token",
            self.inner.insert_token(id, label, hash, now),
        )
        .await
    }

    async fn check_token(&self, hash: &str, now: OffsetDateTime) -> StoreResult<Option<TokenId>> {
        self.timed("check_token", self.inner.check_token(hash, now))
            .await
    }

    async fn stamp_token_used(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        self.timed("stamp_token_used", self.inner.stamp_token_used(id, now))
            .await
    }

    async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        let out = self
            .timed("revoke_token", self.inner.revoke_token(id, now))
            .await;
        self.clear_identity();
        out
    }

    async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>> {
        self.timed("list_tokens", self.inner.list_tokens()).await
    }

    async fn token_scopes(&self, token: TokenId) -> StoreResult<Vec<ScopeInfo>> {
        self.timed("token_scopes", self.inner.token_scopes(token))
            .await
    }

    async fn check_token_scopes(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<crate::store::VerifiedToken>> {
        self.timed(
            "check_token_scopes",
            self.inner.check_token_scopes(hash, now),
        )
        .await
    }

    async fn list_operator_tokens(&self) -> StoreResult<Vec<crate::store::OperatorToken>> {
        self.timed("list_operator_tokens", self.inner.list_operator_tokens())
            .await
    }

    async fn listed_token_scopes(
        &self,
    ) -> StoreResult<std::collections::HashMap<TokenId, Vec<ScopeInfo>>> {
        self.timed("listed_token_scopes", self.inner.listed_token_scopes())
            .await
    }

    async fn grant_token_scope(
        &self,
        token: TokenId,
        scope: ScopeId,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "grant_token_scope",
            self.inner.grant_token_scope(token, scope, now),
        )
        .await
    }

    async fn revoke_token_scope(&self, token: TokenId, scope: ScopeId) -> StoreResult<bool> {
        self.timed(
            "revoke_token_scope",
            self.inner.revoke_token_scope(token, scope),
        )
        .await
    }

    async fn insert_enrollment(&self, e: &NewEnrollment<'_>) -> StoreResult<()> {
        self.timed("insert_enrollment", self.inner.insert_enrollment(e))
            .await
    }

    async fn consume_code(
        &self,
        secret_hash: &str,
        host: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<Option<Enrollment>> {
        self.timed(
            "consume_code",
            self.inner.consume_code(secret_hash, host, now, token),
        )
        .await
    }

    async fn device_by_user_code(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        self.timed(
            "device_by_user_code",
            self.inner.device_by_user_code(user_code_hash, now),
        )
        .await
    }

    async fn decide_device(
        &self,
        id: EnrollmentId,
        approve: bool,
        role: Option<crate::domain::OperatorRole>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        self.timed(
            "decide_device",
            self.inner.decide_device(id, approve, role, now),
        )
        .await
    }

    async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        interval: time::Duration,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        self.timed(
            "poll_device",
            self.inner.poll_device(secret_hash, now, interval, token),
        )
        .await
    }

    async fn cancel_enrollment(&self, id: EnrollmentId, now: OffsetDateTime) -> StoreResult<bool> {
        self.timed("cancel_enrollment", self.inner.cancel_enrollment(id, now))
            .await
    }

    async fn list_pending_enrollments(&self, now: OffsetDateTime) -> StoreResult<Vec<Enrollment>> {
        self.timed(
            "list_pending_enrollments",
            self.inner.list_pending_enrollments(now),
        )
        .await
    }

    async fn insert_outbox(
        &self,
        kind: &str,
        project: Option<ProjectId>,
        payload: &serde_json::Value,
        now: OffsetDateTime,
    ) -> StoreResult<i64> {
        self.timed(
            "insert_outbox",
            self.inner.insert_outbox(kind, project, payload, now),
        )
        .await
    }

    async fn outbox_high_watermark(&self) -> StoreResult<i64> {
        self.timed("outbox_high_watermark", self.inner.outbox_high_watermark())
            .await
    }

    async fn outbox_start_cursor(&self, lookback: i64) -> StoreResult<OutboxCursor> {
        self.timed(
            "outbox_start_cursor",
            self.inner.outbox_start_cursor(lookback),
        )
        .await
    }

    async fn relay_outbox_since(&self, after: i64, limit: u32) -> StoreResult<Vec<OutboxRow>> {
        self.timed(
            "relay_outbox_since",
            self.inner.relay_outbox_since(after, limit),
        )
        .await
    }

    async fn outbox_listener(&self) -> StoreResult<Option<sqlx::postgres::PgListener>> {
        self.inner.outbox_listener().await
    }

    async fn prune_outbox(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        self.timed("prune_outbox", self.inner.prune_outbox(before, batch))
            .await
    }

    async fn outbox_since(
        &self,
        session: SessionId,
        kinds: &[&str],
        since: OffsetDateTime,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<OutboxEvent>> {
        self.timed(
            "outbox_since",
            self.inner
                .outbox_since(session, kinds, since, after_seq, limit),
        )
        .await
    }

    async fn upsert_project(
        &self,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        // Once the project exists this is `get_project_by_key`: the same entry serves both.
        let out = self
            .identity_read_or_miss(
                "upsert_project",
                IdentityKey::ProjectByKey(key.into()),
                self.inner.upsert_project(key, display_name, now),
                |p: &Project| Some(IdentityRow::Project(p.clone())),
                |row| row_opt_project(row).flatten(),
            )
            .await;
        // A miss may have created the project (a failed one too, before it failed).
        if !matches!(out, Ok((_, false))) {
            self.clear_project_list();
        }
        out.map(|(p, _)| p)
    }

    async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>> {
        self.identity_read(
            "get_project_by_key",
            IdentityKey::ProjectByKey(key.into()),
            self.inner.get_project_by_key(key),
            opt_project_row,
            row_opt_project,
        )
        .await
    }

    async fn set_task_source_config(&self, config: &TaskSourceConfig) -> StoreResult<()> {
        self.timed(
            "set_task_source_config",
            self.inner.set_task_source_config(config),
        )
        .await
    }

    async fn get_task_source_config(
        &self,
        project: ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<TaskSourceConfig>> {
        self.timed(
            "get_task_source_config",
            self.inner.get_task_source_config(project, source, host),
        )
        .await
    }

    async fn list_task_source_configs(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Vec<TaskSourceConfig>> {
        self.timed(
            "list_task_source_configs",
            self.inner.list_task_source_configs(source, host),
        )
        .await
    }

    async fn list_all_task_source_configs(&self) -> StoreResult<Vec<TaskSourceConfig>> {
        self.timed(
            "list_all_task_source_configs",
            self.inner.list_all_task_source_configs(),
        )
        .await
    }

    async fn insert_external_ref(&self, external_ref: &ExternalRef) -> StoreResult<bool> {
        self.timed(
            "insert_external_ref",
            self.inner.insert_external_ref(external_ref),
        )
        .await
    }

    async fn get_external_ref(
        &self,
        source: &str,
        host: &str,
        external_id: &str,
    ) -> StoreResult<Option<ExternalRef>> {
        self.timed(
            "get_external_ref",
            self.inner.get_external_ref(source, host, external_id),
        )
        .await
    }

    async fn latest_external_ref(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<ExternalRef>> {
        self.timed(
            "latest_external_ref",
            self.inner.latest_external_ref(source, host),
        )
        .await
    }

    async fn count_external_refs_since(
        &self,
        source: &str,
        project: ProjectId,
        since: OffsetDateTime,
    ) -> StoreResult<u32> {
        self.timed(
            "count_external_refs_since",
            self.inner.count_external_refs_since(source, project, since),
        )
        .await
    }

    async fn list_external_refs_for_task(&self, task: TaskId) -> StoreResult<Vec<ExternalRef>> {
        self.timed(
            "list_external_refs_for_task",
            self.inner.list_external_refs_for_task(task),
        )
        .await
    }

    async fn list_external_refs_for_tasks(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<ExternalRef>> {
        self.timed(
            "list_external_refs_for_tasks",
            self.inner.list_external_refs_for_tasks(tasks),
        )
        .await
    }

    async fn enqueue_task_source_effect(&self, effect: &NewTaskSourceEffect) -> StoreResult<bool> {
        self.timed(
            "enqueue_task_source_effect",
            self.inner.enqueue_task_source_effect(effect),
        )
        .await
    }
    async fn claim_task_source_effects(
        &self,
        claim: TaskSourceEffectClaim,
    ) -> StoreResult<Vec<TaskSourceEffect>> {
        self.timed(
            "claim_task_source_effects",
            self.inner.claim_task_source_effects(claim),
        )
        .await
    }
    async fn complete_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "complete_task_source_effect",
            self.inner
                .complete_task_source_effect(id, attempt, lease_token, now),
        )
        .await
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
        self.timed(
            "retry_task_source_effect",
            self.inner.retry_task_source_effect(
                id,
                attempt,
                lease_token,
                available_at,
                last_error,
                now,
            ),
        )
        .await
    }

    async fn task_source_effect_health(
        &self,
        project: ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<TaskSourceEffectHealth> {
        self.timed(
            "task_source_effect_health",
            self.inner.task_source_effect_health(project, source, host),
        )
        .await
    }

    async fn enqueue_effect(&self, effect: &NewQueuedEffect) -> StoreResult<bool> {
        self.timed("enqueue_effect", self.inner.enqueue_effect(effect))
            .await
    }
    async fn claim_effects(&self, claim: EffectClaim) -> StoreResult<Vec<QueuedEffect>> {
        self.timed("claim_effects", self.inner.claim_effects(claim))
            .await
    }
    async fn settle_effect(&self, settlement: &EffectSettlement) -> StoreResult<bool> {
        self.timed("settle_effect", self.inner.settle_effect(settlement))
            .await
    }
    async fn hold_effect(&self, settlement: &EffectSettlement) -> StoreResult<bool> {
        self.timed("hold_effect", self.inner.hold_effect(settlement))
            .await
    }
    async fn renew_effect(&self, renewal: EffectRenewal) -> StoreResult<bool> {
        self.timed("renew_effect", self.inner.renew_effect(renewal))
            .await
    }
    async fn retry_dead_effect(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<bool> {
        self.timed("retry_dead_effect", self.inner.retry_dead_effect(id, now))
            .await
    }
    async fn retry_dead_effect_audited(
        &self,
        id: uuid::Uuid,
        now: OffsetDateTime,
        audit: &ExtensionAuditWrite,
    ) -> StoreResult<bool> {
        self.timed(
            "retry_dead_effect_audited",
            self.inner.retry_dead_effect_audited(id, now, audit),
        )
        .await
    }
    async fn list_stuck_effects(&self, query: StuckEffectsQuery) -> StoreResult<Vec<QueuedEffect>> {
        self.timed("list_stuck_effects", self.inner.list_stuck_effects(query))
            .await
    }

    async fn claim_effects_of_kind(
        &self,
        kind: &str,
        claim: crate::store::EffectClaim,
    ) -> StoreResult<Vec<QueuedEffect>> {
        self.timed(
            "claim_effects_of_kind",
            self.inner.claim_effects_of_kind(kind, claim),
        )
        .await
    }

    async fn effects_by_key(&self, kind: &str, keys: &[String]) -> StoreResult<Vec<QueuedEffect>> {
        self.timed("effects_by_key", self.inner.effects_by_key(kind, keys))
            .await
    }

    async fn cancel_effect_by_key(
        &self,
        kind: &str,
        key: &str,
        reason: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "cancel_effect_by_key",
            self.inner.cancel_effect_by_key(kind, key, reason, now),
        )
        .await
    }

    async fn transition_task_with_effect(
        &self,
        req: &TransitionRequest,
        effect: &crate::store::NewQueuedEffect,
    ) -> StoreResult<Option<Transitioned>> {
        self.timed(
            "transition_task_with_effect",
            self.inner.transition_task_with_effect(req, effect),
        )
        .await
    }

    async fn open_owner_mail(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        self.timed("open_owner_mail", self.inner.open_owner_mail(task))
            .await
    }

    async fn approve_plan_auto(
        &self,
        a: &crate::store::PlanAutoApproval,
    ) -> StoreResult<crate::store::PlanAutoApproved> {
        self.timed("approve_plan_auto", self.inner.approve_plan_auto(a))
            .await
    }

    async fn get_project(&self, id: ProjectId) -> StoreResult<Option<Project>> {
        self.identity_read(
            "get_project",
            IdentityKey::Project(id),
            self.inner.get_project(id),
            opt_project_row,
            row_opt_project,
        )
        .await
    }

    async fn list_projects(&self) -> StoreResult<Vec<Project>> {
        let Some(cache) = &self.cache else {
            return self
                .timed("list_projects", self.inner.list_projects())
                .await;
        };
        let ticket = match cache.projects() {
            Ok(rows) => return Ok(rows),
            Err(ticket) => ticket,
        };
        let rows = self
            .timed("list_projects", self.inner.list_projects())
            .await?;
        cache.put_projects(rows.clone(), ticket);
        Ok(rows)
    }

    async fn project_activity(&self) -> StoreResult<Vec<ProjectActivity>> {
        self.timed("project_activity", self.inner.project_activity())
            .await
    }

    async fn rename_project(&self, id: ProjectId, display_name: &str) -> StoreResult<()> {
        let out = self
            .timed(
                "rename_project",
                self.inner.rename_project(id, display_name),
            )
            .await;
        self.clear_identity();
        out
    }

    async fn sync_forge_repos(&self, sync: ForgeRepoSync<'_>) -> StoreResult<ForgeRepoSyncOutcome> {
        // Creates projects and changes the computed source and visibility of existing ones.
        let out = self
            .timed("sync_forge_repos", self.inner.sync_forge_repos(sync))
            .await;
        self.clear_identity();
        out
    }

    async fn set_project_hidden(
        &self,
        id: ProjectId,
        hidden: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let out = self
            .timed(
                "set_project_hidden",
                self.inner.set_project_hidden(id, hidden, now),
            )
            .await;
        self.clear_identity();
        out
    }

    async fn list_project_forge_links(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<ProjectForgeLink>> {
        self.timed(
            "list_project_forge_links",
            self.inner.list_project_forge_links(project),
        )
        .await
    }

    async fn local_project(
        &self,
        host: &str,
        folder: &str,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        let entry = IdentityKey::LocalUpsert {
            host: host.into(),
            folder: folder.into(),
            key: key.into(),
        };
        let out = self
            .identity_read_or_miss(
                "local_project",
                entry,
                self.inner
                    .local_project(host, folder, key, display_name, now),
                |p: &Project| Some(IdentityRow::Project(p.clone())),
                |row| row_opt_project(row).flatten(),
            )
            .await;
        // A miss may have created the project.
        if !matches!(out, Ok((_, false))) {
            self.clear_project_list();
        }
        out.map(|(p, _)| p)
    }

    async fn find_local_project(&self, host: &str, folder: &str) -> StoreResult<Option<Project>> {
        self.identity_read(
            "find_local_project",
            IdentityKey::LocalProject {
                host: host.into(),
                folder: folder.into(),
            },
            self.inner.find_local_project(host, folder),
            opt_project_row,
            row_opt_project,
        )
        .await
    }

    async fn local_route_is_mine(
        &self,
        host: &str,
        folder: &str,
        token: TokenId,
    ) -> StoreResult<bool> {
        self.timed(
            "local_route_is_mine",
            self.inner.local_route_is_mine(host, folder, token),
        )
        .await
    }

    async fn note_adoption(&self, id: ProjectId, key: &str) -> StoreResult<()> {
        let out = self
            .timed("note_adoption", self.inner.note_adoption(id, key))
            .await;
        self.clear_identity();
        out
    }

    async fn adopt_project(
        &self,
        id: ProjectId,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Adoption> {
        // A merge carries the folded project's settings to the survivor.
        let out = self
            .timed(
                "adopt_project",
                self.inner.adopt_project(id, display_name, now),
            )
            .await;
        self.clear_settings();
        self.clear_identity();
        out
    }

    async fn move_project(
        &self,
        id: ProjectId,
        target: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        // A merge carries the folded project's settings to the survivor.
        let out = self
            .timed("move_project", self.inner.move_project(id, target, now))
            .await;
        self.clear_settings();
        self.clear_identity();
        out
    }

    async fn upsert_agent(
        &self,
        project: Option<ProjectId>,
        host: &str,
        harness: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Agent> {
        self.identity_read(
            "upsert_agent",
            IdentityKey::AgentByName {
                project,
                host: host.into(),
                harness: harness.into(),
            },
            self.inner.upsert_agent(project, host, harness, now),
            |a: &Agent| Some(IdentityRow::Agent(a.clone())),
            |row| match row {
                IdentityRow::Agent(a) => Some(a),
                _ => None,
            },
        )
        .await
    }

    async fn get_agent(&self, id: AgentId) -> StoreResult<Option<Agent>> {
        self.identity_read(
            "get_agent",
            IdentityKey::Agent(id),
            self.inner.get_agent(id),
            |a: &Option<Agent>| a.clone().map(IdentityRow::Agent),
            |row| match row {
                IdentityRow::Agent(a) => Some(Some(a)),
                _ => None,
            },
        )
        .await
    }

    async fn agent_capabilities(&self, id: AgentId) -> StoreResult<Option<CapabilityProfile>> {
        self.timed("agent_capabilities", self.inner.agent_capabilities(id))
            .await
    }

    async fn set_agent_capabilities(
        &self,
        id: AgentId,
        profile: &CapabilityProfile,
    ) -> StoreResult<bool> {
        self.timed(
            "set_agent_capabilities",
            self.inner.set_agent_capabilities(id, profile),
        )
        .await
    }

    async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>> {
        let ticket = self.cache.as_ref().map(|c| c.identity_ticket());
        let rows = self
            .timed("list_agents", self.inner.list_agents(limit))
            .await?;
        // Each live agent as `get_agent` would cache it (a listed agent is not merged, so
        // `get_agent` of its id is the agent itself): a page that lists them, then labels
        // by id, reads none again.
        // Only a list well under the identity cache's capacity: a scope with thousands of
        // agents would fill it, and a full cache clears every entry (projects included).
        if let (Some(cache), Some(ticket)) = (&self.cache, ticket)
            && rows.len() <= IDENTITY_FILL_MAX
        {
            for a in &rows {
                cache.put_identity(
                    IdentityKey::Agent(a.id),
                    IdentityRow::Agent(a.clone()),
                    ticket,
                );
            }
        }
        Ok(rows)
    }

    async fn agent_options(&self, search: &OptionSearch) -> StoreResult<Vec<AgentMatch>> {
        self.timed("agent_options", self.inner.agent_options(search))
            .await
    }

    async fn put_agent_models(
        &self,
        agent: AgentId,
        models: &[ReportedModel],
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed(
            "put_agent_models",
            self.inner.put_agent_models(agent, models, now),
        )
        .await
    }

    async fn reported_models(&self) -> StoreResult<Vec<HarnessModels>> {
        self.timed("reported_models", self.inner.reported_models())
            .await
    }

    async fn create_session(
        &self,
        id: SessionId,
        agent: AgentId,
        token: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<Session> {
        self.timed(
            "create_session",
            self.inner.create_session(id, agent, token, now),
        )
        .await
    }

    async fn touch_heartbeat(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        self.timed("touch_heartbeat", self.inner.touch_heartbeat(id, now))
            .await
    }

    async fn touch_tool_call(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        self.timed("touch_tool_call", self.inner.touch_tool_call(id, now))
            .await
    }

    async fn get_sessions(&self, ids: &[SessionId]) -> StoreResult<Vec<Session>> {
        self.timed("get_sessions", self.inner.get_sessions(ids))
            .await
    }

    async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        self.timed("get_session", self.inner.get_session(id)).await
    }

    async fn set_session_bundle_rev(&self, id: SessionId, rev: &str) -> StoreResult<()> {
        self.timed(
            "set_session_bundle_rev",
            self.inner.set_session_bundle_rev(id, rev),
        )
        .await
    }

    async fn record_session_skill(&self, skill: &SessionSkill) -> StoreResult<()> {
        self.timed(
            "record_session_skill",
            self.inner.record_session_skill(skill),
        )
        .await
    }

    async fn session_skills(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionSkill>> {
        self.timed("session_skills", self.inner.session_skills(sessions))
            .await
    }

    async fn list_sessions(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        self.timed("list_sessions", self.inner.list_sessions(project))
            .await
    }

    async fn list_live_sessions(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        self.timed("list_live_sessions", self.inner.list_live_sessions(since))
            .await
    }

    async fn prune_idle_sessions(
        &self,
        hide_before: OffsetDateTime,
        purge_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::SessionPrune> {
        self.timed(
            "prune_idle_sessions",
            self.inner
                .prune_idle_sessions(hide_before, purge_before, now),
        )
        .await
    }

    async fn host_uses(&self, since: OffsetDateTime) -> StoreResult<Vec<crate::store::HostUse>> {
        self.timed("host_uses", self.inner.host_uses(since)).await
    }

    async fn rename_host(
        &self,
        token: TokenId,
        to: &str,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::HostRename> {
        let out = self
            .timed("rename_host", self.inner.rename_host(token, to, now))
            .await;
        self.clear_identity();
        out
    }

    async fn release_host(
        &self,
        token: TokenId,
        host: &str,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::HostRelease> {
        let out = self
            .timed("release_host", self.inner.release_host(token, host, now))
            .await;
        self.clear_identity();
        out
    }

    async fn host_alias(&self, token: TokenId, host: &str) -> StoreResult<Option<String>> {
        // Never cached: an alias follows the token's machine family, which a re-login or a
        // rename in any process changes, and a stale one would resolve a caller as the
        // wrong machine.
        self.timed("host_alias", self.inner.host_alias(token, host))
            .await
    }

    async fn replace_token(&self, old: TokenId, new_hash: &str) -> StoreResult<()> {
        // A machine rename or release that follows it may move agents; clear to be safe.
        let out = self
            .timed("replace_token", self.inner.replace_token(old, new_hash))
            .await;
        self.clear_identity();
        out
    }

    async fn insert_operator_task_dispatch(
        &self,
        request: &super::OperatorTaskDispatch,
    ) -> StoreResult<bool> {
        self.timed(
            "insert_operator_task_dispatch",
            self.inner.insert_operator_task_dispatch(request),
        )
        .await
    }

    async fn operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Option<super::OperatorTaskDispatch>> {
        self.timed(
            "operator_task_dispatch",
            self.inner.operator_task_dispatch(token, request_id),
        )
        .await
    }

    async fn complete_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<()> {
        self.timed(
            "complete_operator_task_dispatch",
            self.inner
                .complete_operator_task_dispatch(token, request_id),
        )
        .await
    }

    async fn settle_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        payload: Option<&str>,
    ) -> StoreResult<()> {
        self.timed(
            "settle_operator_task_dispatch",
            self.inner
                .settle_operator_task_dispatch(token, request_id, payload),
        )
        .await
    }

    async fn take_over_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        seen_at: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "take_over_operator_task_dispatch",
            self.inner
                .take_over_operator_task_dispatch(token, request_id, seen_at, now),
        )
        .await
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
        self.timed(
            "insert_task",
            self.inner.insert_task(
                task,
                extra_projects,
                cover,
                token,
                event,
                first_message,
                blocked_by,
            ),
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
        source_ref: &ExternalRefDraft,
    ) -> StoreResult<TaskInsert> {
        self.timed(
            "insert_task_with_source",
            self.inner.insert_task_with_source(
                task,
                extra_projects,
                cover,
                token,
                event,
                first_message,
                blocked_by,
                source_ref,
            ),
        )
        .await
    }

    async fn insert_parent_above(
        &self,
        req: &InsertParentRequest<'_>,
    ) -> StoreResult<Option<ParentInserted>> {
        self.timed("insert_parent_above", self.inner.insert_parent_above(req))
            .await
    }

    async fn add_task_projects(
        &self,
        req: &AddProjectsRequest<'_>,
    ) -> StoreResult<Option<ProjectsAdded>> {
        self.timed("add_task_projects", self.inner.add_task_projects(req))
            .await
    }

    async fn relate_tasks(&self, req: &RelateRequest<'_>) -> StoreResult<Related> {
        self.timed("relate_tasks", self.inner.relate_tasks(req))
            .await
    }

    async fn move_task(&self, req: &MoveRequest) -> StoreResult<Moved> {
        self.timed("move_task", self.inner.move_task(req)).await
    }
    async fn set_task_ranks(
        &self,
        writes: &[RankWrite],
        expect: &[RankWrite],
        priority: Option<crate::domain::Priority>,
    ) -> StoreResult<bool> {
        self.timed(
            "set_task_ranks",
            self.inner.set_task_ranks(writes, expect, priority),
        )
        .await
    }
    async fn set_task_priority(&self, req: &PriorityRequest) -> StoreResult<PriorityOutcome> {
        self.timed("set_task_priority", self.inner.set_task_priority(req))
            .await
    }

    async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>> {
        self.timed("task_links", self.inner.task_links(task)).await
    }

    async fn get_tasks(&self, ids: &[TaskId]) -> StoreResult<Vec<Task>> {
        self.timed("get_tasks", self.inner.get_tasks(ids)).await
    }

    async fn task_stages_of(
        &self,
        ids: &[TaskId],
    ) -> StoreResult<Vec<crate::domain::TaskStageRow>> {
        self.timed("task_stages_of", self.inner.task_stages_of(ids))
            .await
    }

    async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        self.timed("get_task", self.inner.get_task(id)).await
    }

    async fn duplicate_candidates(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<DuplicateCandidate>> {
        self.timed(
            "duplicate_candidates",
            self.inner.duplicate_candidates(project, now),
        )
        .await
    }

    async fn wake_settings(&self, project: ProjectId) -> StoreResult<ProjectWakeSettings> {
        self.timed("wake_settings", self.inner.wake_settings(project))
            .await
    }

    async fn put_wake_settings(
        &self,
        s: &ProjectWakeSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed("put_wake_settings", self.inner.put_wake_settings(s, now))
            .await
    }

    async fn server_settings(&self) -> StoreResult<ServerSettings> {
        let Some(cache) = &self.cache else {
            return self
                .timed("server_settings", self.inner.server_settings())
                .await;
        };
        let ticket = match cache.server_settings() {
            Ok(s) => return Ok(s),
            Err(ticket) => ticket,
        };
        let s = self
            .timed("server_settings", self.inner.server_settings())
            .await?;
        cache.put_server_settings(s, ticket);
        Ok(s)
    }

    async fn put_server_settings(
        &self,
        s: &ServerSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let out = self
            .timed(
                "put_server_settings",
                self.inner.put_server_settings(s, now),
            )
            .await;
        self.clear_settings();
        out
    }

    async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()> {
        self.timed("insert_wake_attempt", self.inner.insert_wake_attempt(a))
            .await
    }

    async fn insert_wake_attempts(&self, rows: &[WakeAttempt]) -> StoreResult<()> {
        self.timed(
            "insert_wake_attempts",
            self.inner.insert_wake_attempts(rows),
        )
        .await
    }

    async fn wake_caps(&self, q: &WakeCapQuery) -> StoreResult<Vec<(SessionId, WakeCaps)>> {
        self.timed("wake_caps", self.inner.wake_caps(q)).await
    }

    async fn last_wakes_sent(&self, sessions: &[SessionId]) -> StoreResult<Vec<WakeAttempt>> {
        self.timed("last_wakes_sent", self.inner.last_wakes_sent(sessions))
            .await
    }

    async fn last_wake_sent(&self, session: SessionId) -> StoreResult<Option<WakeAttempt>> {
        self.timed("last_wake_sent", self.inner.last_wake_sent(session))
            .await
    }

    async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        self.timed("count_wake_attempts", self.inner.count_wake_attempts(q))
            .await
    }

    async fn last_wake_attempts(
        &self,
        q: &AttemptQuery,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, OffsetDateTime)>> {
        self.timed(
            "last_wake_attempts",
            self.inner.last_wake_attempts(q, sessions),
        )
        .await
    }

    async fn prune_wake_attempts(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        self.timed(
            "prune_wake_attempts",
            self.inner.prune_wake_attempts(before, batch),
        )
        .await
    }

    async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim> {
        self.timed("claim_receiver", self.inner.claim_receiver(c))
            .await
    }

    async fn renew_receiver(
        &self,
        session: SessionId,
        receiver: &str,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "renew_receiver",
            self.inner.renew_receiver(session, receiver, until),
        )
        .await
    }

    async fn release_receiver(&self, session: SessionId, receiver: &str) -> StoreResult<bool> {
        self.timed(
            "release_receiver",
            self.inner.release_receiver(session, receiver),
        )
        .await
    }

    async fn receiver_lease(&self, session: SessionId) -> StoreResult<Option<ReceiverLease>> {
        self.timed("receiver_lease", self.inner.receiver_lease(session))
            .await
    }

    async fn expire_receivers(&self, now: OffsetDateTime) -> StoreResult<Vec<SessionId>> {
        self.timed("expire_receivers", self.inner.expire_receivers(now))
            .await
    }

    async fn find_request(
        &self,
        from: AgentId,
        project: ProjectId,
        dedupe_key: &str,
        since: OffsetDateTime,
    ) -> StoreResult<Option<Task>> {
        self.timed(
            "find_request",
            self.inner.find_request(from, project, dedupe_key, since),
        )
        .await
    }

    async fn count_requests_by(&self, from: AgentId, since: OffsetDateTime) -> StoreResult<u32> {
        self.timed(
            "count_requests_by",
            self.inner.count_requests_by(from, since),
        )
        .await
    }

    async fn oldest_request_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        self.timed(
            "oldest_request_by",
            self.inner.oldest_request_by(from, since),
        )
        .await
    }

    async fn count_pending_requests(&self, project: ProjectId) -> StoreResult<u32> {
        self.timed(
            "count_pending_requests",
            self.inner.count_pending_requests(project),
        )
        .await
    }

    async fn insert_request(
        &self,
        task: &Task,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        admit: &RequestAdmission,
    ) -> StoreResult<RequestInsert> {
        self.timed(
            "insert_request",
            self.inner
                .insert_request(task, token, event, first_message, admit),
        )
        .await
    }

    async fn report_turn(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::TurnReportOutcome> {
        self.timed(
            "report_turn",
            self.inner.report_turn(session, state, channel, now),
        )
        .await
    }

    async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::TurnReportOutcome> {
        self.timed(
            "report_turn_at",
            self.inner
                .report_turn_at(session, state, channel, reported_at, now),
        )
        .await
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
        self.timed(
            "insert_autonomy_turn_reminder",
            self.inner.insert_autonomy_turn_reminder(
                session,
                busy_since,
                now,
                cooldown_minutes,
                candidates,
                message,
            ),
        )
        .await
    }

    async fn build_claims(
        &self,
        sessions: &[SessionId],
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, TaskId)>> {
        self.timed(
            "build_claims",
            self.inner.build_claims(sessions, project, now),
        )
        .await
    }

    async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        self.timed("reserve_session", self.inner.reserve_session(r))
            .await
    }

    async fn reserve_session_steer(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "reserve_session_steer",
            self.inner
                .reserve_session_steer(session, now, live_since, until),
        )
        .await
    }

    async fn clear_session_steer(&self, session: SessionId) -> StoreResult<bool> {
        self.timed(
            "clear_session_steer",
            self.inner.clear_session_steer(session),
        )
        .await
    }

    async fn cluster_lock(
        &self,
        kind: crate::store::ClusterLock,
        keys: &[String],
    ) -> StoreResult<crate::store::ClusterGuard> {
        self.timed("cluster_lock", self.inner.cluster_lock(kind, keys))
            .await
    }

    async fn clear_task_reservations(&self, task: TaskId) -> StoreResult<Vec<SessionId>> {
        self.timed(
            "clear_task_reservations",
            self.inner.clear_task_reservations(task),
        )
        .await
    }

    async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        self.timed(
            "clear_session_reservation",
            self.inner.clear_session_reservation(session, task),
        )
        .await
    }

    async fn renew_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "renew_session_reservation",
            self.inner
                .renew_session_reservation(session, task, now, until),
        )
        .await
    }

    async fn wake_due_at(&self, now: OffsetDateTime) -> StoreResult<Option<OffsetDateTime>> {
        self.timed("wake_due_at", self.inner.wake_due_at(now)).await
    }

    async fn wake_tick_due(&self, now: OffsetDateTime) -> StoreResult<bool> {
        self.timed("wake_tick_due", self.inner.wake_tick_due(now))
            .await
    }

    async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>> {
        self.timed("expire_reservations", self.inner.expire_reservations(now))
            .await
    }

    async fn wake_candidates(
        &self,
        live_since: OffsetDateTime,
        idle_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        self.timed(
            "wake_candidates",
            self.inner.wake_candidates(live_since, idle_before, now),
        )
        .await
    }

    async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
        self.timed("list_queued", self.inner.list_queued(now)).await
    }

    async fn defer_wake(&self, w: &PendingWake) -> StoreResult<bool> {
        self.timed("defer_wake", self.inner.defer_wake(w)).await
    }

    async fn defer_wake_keeping(
        &self,
        w: &PendingWake,
        keep: &[crate::domain::WakeTrigger],
    ) -> StoreResult<bool> {
        self.timed("defer_wake_keeping", self.inner.defer_wake_keeping(w, keep))
            .await
    }

    async fn adopt_orphaned(&self, a: &super::OrphanAdoption) -> StoreResult<Vec<TaskId>> {
        self.timed("adopt_orphaned", self.inner.adopt_orphaned(a))
            .await
    }

    async fn release_stuck_turn(
        &self,
        session: SessionId,
        quiet_since: OffsetDateTime,
        own_quiet_since: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "release_stuck_turn",
            self.inner
                .release_stuck_turn(session, quiet_since, own_quiet_since, now),
        )
        .await
    }

    async fn defer_wakes(&self, rows: &[PendingWake]) -> StoreResult<Vec<bool>> {
        self.timed("defer_wakes", self.inner.defer_wakes(rows))
            .await
    }

    async fn pending_wakes(&self, session: Option<SessionId>) -> StoreResult<Vec<PendingWake>> {
        self.timed("pending_wakes", self.inner.pending_wakes(session))
            .await
    }

    async fn claim_pending_wake_effects(
        &self,
        session: SessionId,
        claim: EffectClaim,
    ) -> StoreResult<Vec<PendingWakeEffect>> {
        self.timed(
            "claim_pending_wake_effects",
            self.inner.claim_pending_wake_effects(session, claim),
        )
        .await
    }

    async fn settle_pending_wake_effect(
        &self,
        settlement: &PendingWakeEffectSettlement,
    ) -> StoreResult<bool> {
        self.timed(
            "settle_pending_wake_effect",
            self.inner.settle_pending_wake_effect(settlement),
        )
        .await
    }

    async fn drop_pending_wake(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        self.timed(
            "drop_pending_wake",
            self.inner.drop_pending_wake(session, task),
        )
        .await
    }

    async fn drop_task_pending_wakes(
        &self,
        task: TaskId,
        trigger: WakeTrigger,
    ) -> StoreResult<u64> {
        self.timed(
            "drop_task_pending_wakes",
            self.inner.drop_task_pending_wakes(task, trigger),
        )
        .await
    }

    async fn task_projects(&self, id: TaskId) -> StoreResult<Vec<ProjectId>> {
        self.timed("task_projects", self.inner.task_projects(id))
            .await
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        self.timed("list_tasks", self.inner.list_tasks(filter))
            .await
    }

    async fn task_options(&self, search: &OptionSearch) -> StoreResult<Vec<TaskMatch>> {
        self.timed("task_options", self.inner.task_options(search))
            .await
    }

    async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64> {
        self.timed("count_tasks", self.inner.count_tasks(filter))
            .await
    }

    async fn ack_done_tasks(
        &self,
        ids: &[TaskId],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<TaskId>> {
        self.timed("ack_done_tasks", self.inner.ack_done_tasks(ids, now))
            .await
    }

    async fn set_needs_you_hide(
        &self,
        hide: &NeedsYouHide,
        event: Option<&TaskEvent>,
    ) -> StoreResult<()> {
        self.timed(
            "set_needs_you_hide",
            self.inner.set_needs_you_hide(hide, event),
        )
        .await
    }

    async fn clear_needs_you_hide(
        &self,
        card_key: &str,
        event: Option<&TaskEvent>,
    ) -> StoreResult<bool> {
        self.timed(
            "clear_needs_you_hide",
            self.inner.clear_needs_you_hide(card_key, event),
        )
        .await
    }

    async fn needs_you_hides(&self) -> StoreResult<Vec<NeedsYouHide>> {
        self.timed("needs_you_hides", self.inner.needs_you_hides())
            .await
    }

    async fn prune_needs_you_hides(&self, stale: &[NeedsYouHide]) -> StoreResult<u64> {
        self.timed(
            "prune_needs_you_hides",
            self.inner.prune_needs_you_hides(stale),
        )
        .await
    }

    async fn task_titles(&self, ids: &[TaskId]) -> StoreResult<Vec<(TaskId, String)>> {
        self.timed("task_titles", self.inner.task_titles(ids)).await
    }

    async fn append_task_event(&self, event: &TaskEvent) -> StoreResult<()> {
        self.timed("append_task_event", self.inner.append_task_event(event))
            .await
    }

    async fn task_events(&self, id: TaskId) -> StoreResult<Vec<TaskEvent>> {
        self.timed("task_events", self.inner.task_events(id)).await
    }

    async fn task_events_page(
        &self,
        id: TaskId,
        kind: Option<TaskEventKind>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEvent>> {
        self.timed(
            "task_events_page",
            self.inner.task_events_page(id, kind, before, limit),
        )
        .await
    }

    async fn human_event_devices(&self, id: TaskId) -> StoreResult<Vec<(uuid::Uuid, String)>> {
        self.timed("human_event_devices", self.inner.human_event_devices(id))
            .await
    }

    async fn task_events_activity_page(
        &self,
        project: Option<ProjectId>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEventActivity>> {
        self.timed(
            "task_events_activity_page",
            self.inner.task_events_activity_page(project, before, limit),
        )
        .await
    }

    async fn latest_task_events(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        self.timed(
            "latest_task_events",
            self.inner.latest_task_events(ids, kind),
        )
        .await
    }

    async fn latest_check(&self, task: TaskId, head: &str) -> StoreResult<Option<TaskEvent>> {
        self.timed("latest_check", self.inner.latest_check(task, head))
            .await
    }

    async fn task_events_of_kind(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        self.timed(
            "task_events_of_kind",
            self.inner.task_events_of_kind(ids, kind),
        )
        .await
    }

    async fn children_of(&self, parents: &[TaskId]) -> StoreResult<Vec<Task>> {
        self.timed("children_of", self.inner.children_of(parents))
            .await
    }

    async fn sweep_closed_parents(
        &self,
        now: OffsetDateTime,
        unblock: Option<crate::store::UnblockRule>,
    ) -> StoreResult<Vec<Transitioned>> {
        self.timed(
            "sweep_closed_parents",
            self.inner.sweep_closed_parents(now, unblock),
        )
        .await
    }

    async fn task_activity(&self, ids: &[TaskId]) -> StoreResult<Vec<TaskActivity>> {
        self.timed("task_activity", self.inner.task_activity(ids))
            .await
    }

    async fn claim_task(&self, task: TaskId, req: &ClaimRequest) -> StoreResult<ClaimAttempt> {
        self.timed("claim_task", self.inner.claim_task(task, req))
            .await
    }

    async fn claim_next_task(
        &self,
        project: ProjectId,
        req: &ClaimRequest,
    ) -> StoreResult<Option<Task>> {
        self.timed("claim_next_task", self.inner.claim_next_task(project, req))
            .await
    }

    async fn unsatisfied_blockers_of(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, crate::store::Blocker)>> {
        self.timed(
            "unsatisfied_blockers_of",
            self.inner.unsatisfied_blockers_of(tasks),
        )
        .await
    }

    async fn unsatisfied_blockers(&self, task: TaskId) -> StoreResult<Vec<crate::store::Blocker>> {
        self.timed(
            "unsatisfied_blockers",
            self.inner.unsatisfied_blockers(task),
        )
        .await
    }

    async fn claimable_tasks(
        &self,
        project: ProjectId,
        claimant: &Claimant,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Claimable> {
        self.timed(
            "claimable_tasks",
            self.inner.claimable_tasks(project, claimant, now, limit),
        )
        .await
    }

    async fn start_backlog(&self, req: &StartRequest) -> StoreResult<Vec<Task>> {
        self.timed("start_backlog", self.inner.start_backlog(req))
            .await
    }

    async fn start_backlog_and_assign(
        &self,
        req: &StartRequest,
        assignment: &super::BacklogDispatchAssignment,
    ) -> StoreResult<Vec<Task>> {
        self.timed(
            "start_backlog_and_assign",
            self.inner.start_backlog_and_assign(req, assignment),
        )
        .await
    }
    async fn transition_task(&self, req: &TransitionRequest) -> StoreResult<Option<Transitioned>> {
        self.timed("transition_task", self.inner.transition_task(req))
            .await
    }

    async fn release_stale_holder(
        &self,
        guard: &StaleRelease,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        self.timed(
            "release_stale_holder",
            self.inner.release_stale_holder(guard, req),
        )
        .await
    }

    async fn mark_done_subtree(
        &self,
        req: &SubtreeDoneRequest,
    ) -> StoreResult<Option<SubtreeDone>> {
        self.timed("mark_done_subtree", self.inner.mark_done_subtree(req))
            .await
    }

    async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        self.timed("edit_task", self.inner.edit_task(req)).await
    }

    async fn revise_task_estimate(
        &self,
        req: &ReviseTaskEstimateRequest,
    ) -> StoreResult<Option<Task>> {
        self.timed("revise_task_estimate", self.inner.revise_task_estimate(req))
            .await
    }

    async fn set_task_requirements(
        &self,
        req: &RequirementsRequest,
    ) -> StoreResult<RequirementsOutcome> {
        self.timed(
            "set_task_requirements",
            self.inner.set_task_requirements(req),
        )
        .await
    }

    async fn session_held_task(&self, task: TaskId, session: SessionId) -> StoreResult<bool> {
        self.timed(
            "session_held_task",
            self.inner.session_held_task(task, session),
        )
        .await
    }

    async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<u64> {
        self.timed(
            "extend_session_leases",
            self.inner.extend_session_leases(session, now, default_ttl),
        )
        .await
    }

    async fn shortest_live_lease(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<Option<Duration>> {
        self.timed(
            "shortest_live_lease",
            self.inner.shortest_live_lease(session, now, default_ttl),
        )
        .await
    }

    async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        self.timed("insert_message", self.inner.insert_message(message, token))
            .await
    }

    async fn insert_request_reply(
        &self,
        message: &Message,
        version: i64,
    ) -> StoreResult<Option<Message>> {
        self.timed(
            "insert_request_reply",
            self.inner.insert_request_reply(message, version),
        )
        .await
    }

    async fn insert_message_once(&self, message: &Message) -> StoreResult<Option<Message>> {
        self.timed(
            "insert_message_once",
            self.inner.insert_message_once(message),
        )
        .await
    }

    async fn insert_free_pusher_note(
        &self,
        req: &PusherNoteRequest,
    ) -> StoreResult<Option<Message>> {
        self.timed(
            "insert_free_pusher_note",
            self.inner.insert_free_pusher_note(req),
        )
        .await
    }

    async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        self.timed(
            "insert_human_reply",
            self.inner.insert_human_reply(message, now),
        )
        .await
    }

    async fn settle_question(
        &self,
        message: &Message,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Message>> {
        self.timed(
            "settle_question",
            self.inner.settle_question(message, token, now),
        )
        .await
    }

    async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>> {
        self.timed("get_message", self.inner.get_message(id)).await
    }

    async fn inbox(
        &self,
        to: Recipient,
        filter: &InboxFilter,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<InboxItem>> {
        self.timed("inbox", self.inner.inbox(to, filter, now)).await
    }

    async fn ack_messages(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        self.timed("ack_messages", self.inner.ack_messages(to, ids, now))
            .await
    }

    async fn mark_read(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        self.timed("mark_read", self.inner.mark_read(to, ids, now))
            .await
    }

    async fn unread_count(
        &self,
        to: Recipient,
        importance: Option<Importance>,
    ) -> StoreResult<u64> {
        self.timed("unread_count", self.inner.unread_count(to, importance))
            .await
    }

    async fn undelivered_direct_mail(
        &self,
        to: Recipient,
        after: Option<MessageId>,
    ) -> StoreResult<Vec<Message>> {
        self.timed(
            "undelivered_direct_mail",
            self.inner.undelivered_direct_mail(to, after),
        )
        .await
    }

    async fn search_messages(
        &self,
        query: &str,
        project: Option<ProjectId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        self.timed(
            "search_messages",
            self.inner.search_messages(query, project, limit),
        )
        .await
    }

    async fn task_thread(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        self.timed("task_thread", self.inner.task_thread(task))
            .await
    }

    async fn task_thread_page(
        &self,
        task: TaskId,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        self.timed(
            "task_thread_page",
            self.inner.task_thread_page(task, before, limit),
        )
        .await
    }

    async fn latest_thread_messages(
        &self,
        ids: &[TaskId],
        kind: MessageKind,
    ) -> StoreResult<Vec<Message>> {
        self.timed(
            "latest_thread_messages",
            self.inner.latest_thread_messages(ids, kind),
        )
        .await
    }

    async fn list_messages(
        &self,
        project: Option<ProjectId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        self.timed(
            "list_messages",
            self.inner.list_messages(project, before, limit),
        )
        .await
    }

    async fn message_receipts(&self, ids: &[MessageId]) -> StoreResult<Vec<MessageReceipt>> {
        self.timed("message_receipts", self.inner.message_receipts(ids))
            .await
    }

    async fn conversation(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<ConversationItem>> {
        self.timed(
            "conversation",
            self.inner.conversation(agent, before, limit),
        )
        .await
    }

    async fn direct_chats(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<DirectChatMessage>> {
        self.timed(
            "direct_chats",
            self.inner.direct_chats(agent, before, limit),
        )
        .await
    }

    async fn human_unread_counts(&self) -> StoreResult<crate::store::HumanUnread> {
        self.timed("human_unread_counts", self.inner.human_unread_counts())
            .await
    }

    async fn human_attention(
        &self,
        limit: u32,
        min: &AttentionThresholds,
    ) -> StoreResult<Vec<Message>> {
        self.timed("human_attention", self.inner.human_attention(limit, min))
            .await
    }

    async fn human_attention_split(
        &self,
        limit: u32,
        min: &AttentionThresholds,
        now: OffsetDateTime,
    ) -> StoreResult<(Vec<Message>, Vec<Message>)> {
        self.timed(
            "human_attention_split",
            self.inner.human_attention_split(limit, min, now),
        )
        .await
    }

    async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>> {
        self.timed(
            "urgent_attention_tasks",
            self.inner.urgent_attention_tasks(),
        )
        .await
    }

    async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten> {
        self.timed("insert_usage", self.inner.insert_usage(batch, pricer))
            .await
    }

    async fn get_usage(&self, harness: &str, key: &str) -> StoreResult<Option<StoredUsage>> {
        self.timed("get_usage", self.inner.get_usage(harness, key))
            .await
    }

    async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        self.timed("usage_summary", self.inner.usage_summary(filter, group))
            .await
    }

    async fn usage_summary_raw(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        self.timed(
            "usage_summary_raw",
            self.inner.usage_summary_raw(filter, group),
        )
        .await
    }

    async fn rebuild_rollup(
        &self,
        domain: crate::store::rollup::RollupDomain,
        since: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::rollup::RollupRebuilt> {
        self.timed(
            "rebuild_rollup",
            self.inner.rebuild_rollup(domain, since, now),
        )
        .await
    }

    async fn rollup_state(
        &self,
        domain: crate::store::rollup::RollupDomain,
    ) -> StoreResult<Option<crate::store::rollup::RollupState>> {
        self.timed("rollup_state", self.inner.rollup_state(domain))
            .await
    }

    async fn usage_to_reprice(
        &self,
        since: Option<OffsetDateTime>,
        unpriced_only: bool,
        after: Option<UsageId>,
        limit: u32,
    ) -> StoreResult<Vec<RepriceRow>> {
        self.timed(
            "usage_to_reprice",
            self.inner
                .usage_to_reprice(since, unpriced_only, after, limit),
        )
        .await
    }

    async fn set_usage_costs(&self, costs: &[(UsageId, Option<Priced>)]) -> StoreResult<()> {
        self.timed("set_usage_costs", self.inner.set_usage_costs(costs))
            .await
    }

    // ---- autonomy ----

    async fn wake_attempts(&self, q: &AttemptQuery, limit: u32) -> StoreResult<Vec<WakeAttempt>> {
        self.timed("wake_attempts", self.inner.wake_attempts(q, limit))
            .await
    }

    async fn retained_wake_attempts(
        &self,
        task: Option<TaskId>,
        session: Option<SessionId>,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        self.timed(
            "retained_wake_attempts",
            self.inner.retained_wake_attempts(task, session, limit),
        )
        .await
    }

    async fn project_wake_attempts(
        &self,
        project: ProjectId,
        triggers: &[WakeTrigger],
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        self.timed(
            "project_wake_attempts",
            self.inner.project_wake_attempts(project, triggers, limit),
        )
        .await
    }

    async fn autonomy_marks(
        &self,
        task: TaskId,
        owner: AgentId,
    ) -> StoreResult<crate::store::AutonomyMarks> {
        self.timed("autonomy_marks", self.inner.autonomy_marks(task, owner))
            .await
    }

    async fn autonomy_open_tasks(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<Task>> {
        self.timed(
            "autonomy_open_tasks",
            self.inner.autonomy_open_tasks(project, now, limit),
        )
        .await
    }

    async fn autonomy_marks_many(
        &self,
        pairs: &[(TaskId, AgentId)],
    ) -> StoreResult<Vec<(TaskId, AutonomyMarks)>> {
        self.timed("autonomy_marks_many", self.inner.autonomy_marks_many(pairs))
            .await
    }

    async fn autonomy_wake_counts(
        &self,
        tasks: &[(TaskId, OffsetDateTime)],
        triggers: Option<&[WakeTrigger]>,
    ) -> StoreResult<Vec<TaskWakes>> {
        self.timed(
            "autonomy_wake_counts",
            self.inner.autonomy_wake_counts(tasks, triggers),
        )
        .await
    }

    async fn autonomy_reopened_at(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, OffsetDateTime)>> {
        self.timed(
            "autonomy_reopened_at",
            self.inner.autonomy_reopened_at(tasks),
        )
        .await
    }

    async fn autonomy_open_tasks_many(
        &self,
        projects: &[ProjectId],
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<(ProjectId, Task)>> {
        self.timed(
            "autonomy_open_tasks_many",
            self.inner.autonomy_open_tasks_many(projects, now, limit),
        )
        .await
    }

    async fn autonomy_unblocks(&self, tasks: &[TaskId]) -> StoreResult<Vec<(TaskId, u32)>> {
        self.timed("autonomy_unblocks", self.inner.autonomy_unblocks(tasks))
            .await
    }

    async fn block_for_autonomy(
        &self,
        guard: &AutonomyBlock,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        self.timed(
            "block_for_autonomy",
            self.inner.block_for_autonomy(guard, req),
        )
        .await
    }

    async fn put_autonomy_snapshot(&self, row: &AutonomySnapshotRow) -> StoreResult<bool> {
        self.timed(
            "put_autonomy_snapshot",
            self.inner.put_autonomy_snapshot(row),
        )
        .await
    }

    async fn autonomy_snapshot(&self) -> StoreResult<Option<AutonomySnapshotRow>> {
        self.timed("autonomy_snapshot", self.inner.autonomy_snapshot())
            .await
    }

    async fn write_leader_heartbeat(
        &self,
        holder: &str,
        beat_at: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed(
            "write_leader_heartbeat",
            self.inner.write_leader_heartbeat(holder, beat_at),
        )
        .await
    }

    async fn leader_heartbeat(&self) -> StoreResult<Option<crate::store::LeaderHeartbeat>> {
        self.timed("leader_heartbeat", self.inner.leader_heartbeat())
            .await
    }

    async fn create_ui_session(&self, session: &crate::store::UiSessionRow) -> StoreResult<()> {
        self.timed("create_ui_session", self.inner.create_ui_session(session))
            .await
    }

    async fn ui_session(
        &self,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<crate::store::UiSessionRow>> {
        self.timed("ui_session", self.inner.ui_session(id, now))
            .await
    }

    async fn touch_ui_session(
        &self,
        id: &str,
        now: OffsetDateTime,
        stale_before: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "touch_ui_session",
            self.inner.touch_ui_session(id, now, stale_before),
        )
        .await
    }

    async fn ui_session_realms(&self, now: OffsetDateTime) -> StoreResult<Vec<(String, String)>> {
        self.timed("ui_session_realms", self.inner.ui_session_realms(now))
            .await
    }

    async fn delete_ui_session(&self, id: &str) -> StoreResult<bool> {
        self.timed("delete_ui_session", self.inner.delete_ui_session(id))
            .await
    }

    async fn prune_ui_sessions(&self, now: OffsetDateTime) -> StoreResult<u64> {
        self.timed("prune_ui_sessions", self.inner.prune_ui_sessions(now))
            .await
    }

    async fn take_rate_token(
        &self,
        take: &crate::store::RateTake<'_>,
    ) -> StoreResult<crate::store::RateTaken> {
        self.timed("take_rate_token", self.inner.take_rate_token(take))
            .await
    }

    async fn create_admin_grant(
        &self,
        row: &crate::store::AdminGrantRow,
        device_hash: &str,
        user_code_hash: &str,
    ) -> StoreResult<()> {
        self.timed(
            "create_admin_grant",
            self.inner
                .create_admin_grant(row, device_hash, user_code_hash),
        )
        .await
    }

    async fn pending_admin_grant(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<crate::store::AdminGrantRow>> {
        self.timed(
            "pending_admin_grant",
            self.inner.pending_admin_grant(user_code_hash, now),
        )
        .await
    }

    async fn decide_admin_grant(
        &self,
        id: uuid::Uuid,
        approve: bool,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "decide_admin_grant",
            self.inner.decide_admin_grant(id, approve, now),
        )
        .await
    }

    async fn poll_admin_grant(
        &self,
        device_hash: &str,
        grant_hash: &str,
        grant_expires_at: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<crate::store::AdminGrantPolled> {
        self.timed(
            "poll_admin_grant",
            self.inner
                .poll_admin_grant(device_hash, grant_hash, grant_expires_at, now),
        )
        .await
    }

    async fn admin_grant_purpose(
        &self,
        grant_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        self.timed(
            "admin_grant_purpose",
            self.inner.admin_grant_purpose(grant_hash, now),
        )
        .await
    }

    async fn set_github_token_expiry(
        &self,
        expiry: Option<(OffsetDateTime, &str)>,
    ) -> StoreResult<bool> {
        self.timed(
            "set_github_token_expiry",
            self.inner.set_github_token_expiry(expiry),
        )
        .await
    }

    async fn session_billing(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, crate::domain::Billing)>> {
        self.timed("session_billing", self.inner.session_billing(sessions))
            .await
    }

    // ---- limits ----

    async fn record_account_limits(&self, r: &LimitReport) -> StoreResult<u32> {
        let out = self
            .timed("record_account_limits", self.inner.record_account_limits(r))
            .await;
        self.clear_limits();
        out
    }

    /// One host's rows come from the cache; every host's (`None`, the metrics scrape) are
    /// always read.
    async fn account_limits(&self, host: Option<&str>) -> StoreResult<Vec<AccountLimit>> {
        let (Some(cache), Some(host)) = (&self.cache, host) else {
            return self
                .timed("account_limits", self.inner.account_limits(host))
                .await;
        };
        let ticket = match cache.limits(host) {
            Ok(rows) => return Ok(rows),
            Err(ticket) => ticket,
        };
        let rows = self
            .timed("account_limits", self.inner.account_limits(Some(host)))
            .await?;
        cache.put_limits(host, rows.clone(), ticket);
        Ok(rows)
    }

    async fn session_accounts(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, AccountKey)>> {
        self.timed("session_accounts", self.inner.session_accounts(sessions))
            .await
    }

    async fn sweep_account_limits(&self, before: OffsetDateTime) -> StoreResult<u64> {
        let out = self
            .timed(
                "sweep_account_limits",
                self.inner.sweep_account_limits(before),
            )
            .await;
        self.clear_limits();
        out
    }

    async fn record_limit_stop(&self, r: &LimitStopReport) -> StoreResult<LimitWait> {
        self.timed("record_limit_stop", self.inner.record_limit_stop(r))
            .await
    }

    async fn limit_waits_for_session(&self, session: SessionId) -> StoreResult<Vec<LimitWait>> {
        self.timed(
            "limit_waits_for_session",
            self.inner.limit_waits_for_session(session),
        )
        .await
    }

    async fn cancel_limit_continue(
        &self,
        session: SessionId,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "cancel_limit_continue",
            self.inner.cancel_limit_continue(session, id, now),
        )
        .await
    }

    // ---- metrics ----

    async fn record_delivery_merge(&self, w: &DeliveryMergeWrite<'_>) -> StoreResult<()> {
        self.timed("record_delivery_merge", self.inner.record_delivery_merge(w))
            .await
    }

    async fn delivery_merge_hunks(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Vec<DeliveryMergeHunkRange>> {
        self.timed(
            "delivery_merge_hunks",
            self.inner.delivery_merge_hunks(repo, number),
        )
        .await
    }

    async fn delivery_merge(&self, repo: &str, number: i64) -> StoreResult<Option<DeliveryMerge>> {
        self.timed("delivery_merge", self.inner.delivery_merge(repo, number))
            .await
    }

    async fn velocity_merges(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<VelocityMerge>> {
        self.timed("velocity_merges", self.inner.velocity_merges(filter))
            .await
    }

    async fn feature_flow(&self, filter: &DeliveryMergeFilter) -> StoreResult<Vec<FeatureFlow>> {
        self.timed("feature_flow", self.inner.feature_flow(filter))
            .await
    }

    async fn wip_spans(&self, filter: &DeliveryMergeFilter) -> StoreResult<Vec<TaskSpan>> {
        self.timed("wip_spans", self.inner.wip_spans(filter)).await
    }

    async fn release_cadence(&self, filter: &DeliveryMergeFilter) -> StoreResult<ReleaseCadence> {
        self.timed("release_cadence", self.inner.release_cadence(filter))
            .await
    }

    async fn merge_queue_events(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeQueueEvent>> {
        self.timed("merge_queue_events", self.inner.merge_queue_events(filter))
            .await
    }

    async fn record_merge_queue_event(&self, w: &MergeQueueEventWrite<'_>) -> StoreResult<bool> {
        self.timed(
            "record_merge_queue_event",
            self.inner.record_merge_queue_event(w),
        )
        .await
    }

    async fn delivery_merge_outcomes(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeOutcome>> {
        self.timed(
            "delivery_merge_outcomes",
            self.inner.delivery_merge_outcomes(filter),
        )
        .await
    }

    async fn delivery_merge_outcomes_by_project(
        &self,
        since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<Vec<(ProjectId, MergeOutcome)>> {
        self.timed(
            "delivery_merge_outcomes_by_project",
            self.inner.delivery_merge_outcomes_by_project(since, until),
        )
        .await
    }

    async fn delivery_followup_days(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<super::FollowupDay>> {
        self.timed(
            "delivery_followup_days",
            self.inner.delivery_followup_days(filter),
        )
        .await
    }

    async fn process_metrics(&self, filter: &ProcessMetricsFilter) -> StoreResult<ProcessMetrics> {
        self.timed("process_metrics", self.inner.process_metrics(filter))
            .await
    }

    async fn record_ready_wait(&self, w: &ReadyWaitWrite<'_>) -> StoreResult<bool> {
        self.timed("record_ready_wait", self.inner.record_ready_wait(w))
            .await
    }

    async fn task_spans(&self, task: TaskId) -> StoreResult<Vec<TaskSpan>> {
        self.timed("task_spans", self.inner.task_spans(task)).await
    }
    async fn backfill_task_spans(
        &self,
        limit: u32,
        now: OffsetDateTime,
    ) -> StoreResult<SpanBackfill> {
        self.timed(
            "backfill_task_spans",
            self.inner.backfill_task_spans(limit, now),
        )
        .await
    }

    async fn task_spans_page(&self, q: &SpanPage<'_>) -> StoreResult<Vec<TaskSpan>> {
        self.timed("task_spans_page", self.inner.task_spans_page(q))
            .await
    }

    async fn task_delivery_waits(&self, task: TaskId) -> StoreResult<Vec<DeliveryWait>> {
        self.timed("task_delivery_waits", self.inner.task_delivery_waits(task))
            .await
    }

    async fn delivery_wait_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<WaitSample>> {
        self.timed(
            "delivery_wait_samples",
            self.inner.delivery_wait_samples(filter),
        )
        .await
    }

    async fn push_to_deploy_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<FlowSample>> {
        self.timed(
            "push_to_deploy_samples",
            self.inner.push_to_deploy_samples(filter),
        )
        .await
    }

    async fn process_metrics_raw(
        &self,
        filter: &ProcessMetricsFilter,
    ) -> StoreResult<ProcessMetrics> {
        self.timed(
            "process_metrics_raw",
            self.inner.process_metrics_raw(filter),
        )
        .await
    }

    async fn metrics_counts(
        &self,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
    ) -> StoreResult<MetricsCounts> {
        self.timed("metrics_counts", self.inner.metrics_counts(now, live_since))
            .await
    }

    async fn db_stats(&self, table_rows: bool) -> StoreResult<DbStats> {
        self.timed("db_stats", self.inner.db_stats(table_rows))
            .await
    }

    fn observe_pool_acquire(&self, observer: AcquireObserver) {
        self.inner.observe_pool_acquire(observer);
    }

    fn forget_identity(&self) {
        self.clear_identity();
        self.inner.forget_identity();
    }

    async fn archive_schema(&self) -> StoreResult<archive::ArchiveSchema> {
        self.timed("archive_schema", self.inner.archive_schema())
            .await
    }

    async fn sqlite_backup_into(&self, dest: &std::path::Path) -> StoreResult<()> {
        self.timed("sqlite_backup_into", self.inner.sqlite_backup_into(dest))
            .await
    }

    async fn archive_counts(&self) -> StoreResult<std::collections::BTreeMap<String, u64>> {
        self.timed("archive_counts", self.inner.archive_counts())
            .await
    }

    async fn archive_export(&self, sink: &mut dyn archive::ArchiveSink) -> StoreResult<()> {
        self.timed("archive_export", self.inner.archive_export(sink))
            .await
    }

    async fn archive_import(
        &self,
        plan: &archive::ImportPlan,
        source: &mut dyn archive::ArchiveSource,
    ) -> StoreResult<archive::ImportOutcome> {
        let out = self
            .timed("archive_import", self.inner.archive_import(plan, source))
            .await;
        self.clear_settings();
        self.clear_limits();
        self.clear_identity();
        out
    }

    async fn due_limit_continues(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<LimitWait>> {
        self.timed(
            "due_limit_continues",
            self.inner.due_limit_continues(now, limit),
        )
        .await
    }

    async fn claim_limit_continue(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool> {
        self.timed(
            "claim_limit_continue",
            self.inner.claim_limit_continue(id, now),
        )
        .await
    }

    async fn mark_limit_continue_sent(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool> {
        self.timed(
            "mark_limit_continue_sent",
            self.inner.mark_limit_continue_sent(id, now),
        )
        .await
    }

    async fn get_project_delivery(
        &self,
        project: ProjectId,
    ) -> StoreResult<Option<ProjectDelivery>> {
        self.timed(
            "get_project_delivery",
            self.inner.get_project_delivery(project),
        )
        .await
    }

    async fn list_project_delivery(&self) -> StoreResult<Vec<ProjectDelivery>> {
        self.timed("list_project_delivery", self.inner.list_project_delivery())
            .await
    }

    async fn set_project_delivery(
        &self,
        d: &ProjectDelivery,
        token: Option<TokenId>,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        self.timed(
            "set_project_delivery",
            self.inner.set_project_delivery(d, token, unblock),
        )
        .await
    }

    async fn reconcile_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        self.timed(
            "reconcile_project_delivery",
            self.inner.reconcile_project_delivery(project, now, unblock),
        )
        .await
    }

    async fn sync_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        force: bool,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<StagesApplied>> {
        self.timed(
            "sync_project_delivery",
            self.inner
                .sync_project_delivery(project, now, force, unblock),
        )
        .await
    }

    async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
        self.timed("link_pr", self.inner.link_pr(req)).await
    }

    async fn link_pr_and_transition(
        &self,
        link: &LinkPrRequest,
        req: &TransitionRequest,
    ) -> StoreResult<LinkedTransition> {
        self.timed(
            "link_pr_and_transition",
            self.inner.link_pr_and_transition(link, req),
        )
        .await
    }

    async fn unlink_pr(
        &self,
        task: TaskId,
        url: &str,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        self.timed(
            "unlink_pr",
            self.inner.unlink_pr(task, url, actor, token, now),
        )
        .await
    }

    async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        self.timed("record_workspace", self.inner.record_workspace(w))
            .await
    }

    async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        self.timed("task_workspace", self.inner.task_workspace(task))
            .await
    }

    async fn tasks_at_workspace(
        &self,
        project: ProjectId,
        host: &str,
        path: Option<&str>,
        branch: Option<&str>,
    ) -> StoreResult<Vec<TaskId>> {
        self.timed(
            "tasks_at_workspace",
            self.inner.tasks_at_workspace(project, host, path, branch),
        )
        .await
    }

    async fn record_push(&self, w: &PushWrite<'_>) -> StoreResult<Vec<TaskId>> {
        self.timed("record_push", self.inner.record_push(w)).await
    }

    async fn task_push(&self, task: TaskId) -> StoreResult<Option<TaskPush>> {
        self.timed("task_push", self.inner.task_push(task)).await
    }

    async fn record_branch_hunks(&self, w: &super::BranchHunksWrite<'_>) -> StoreResult<bool> {
        self.timed("record_branch_hunks", self.inner.record_branch_hunks(w))
            .await
    }

    async fn task_branch_hunks(&self, task: TaskId) -> StoreResult<Vec<super::BranchHunks>> {
        self.timed("task_branch_hunks", self.inner.task_branch_hunks(task))
            .await
    }

    async fn post_finding(&self, f: &NewProjectFinding<'_>) -> StoreResult<PostedFinding> {
        self.timed("post_finding", self.inner.post_finding(f)).await
    }

    async fn list_findings(&self, filter: &FindingFilter<'_>) -> StoreResult<Vec<Finding>> {
        self.timed("list_findings", self.inner.list_findings(filter))
            .await
    }

    async fn create_standing_job(&self, d: &StandingJobDraft<'_>) -> StoreResult<StandingJobWrite> {
        self.timed("create_standing_job", self.inner.create_standing_job(d))
            .await
    }

    async fn update_standing_job(&self, d: &StandingJobDraft<'_>) -> StoreResult<StandingJobWrite> {
        self.timed("update_standing_job", self.inner.update_standing_job(d))
            .await
    }

    async fn list_standing_jobs(&self, project: ProjectId) -> StoreResult<Vec<StandingJob>> {
        self.timed("list_standing_jobs", self.inner.list_standing_jobs(project))
            .await
    }

    async fn get_standing_job(
        &self,
        id: crate::domain::StandingJobId,
    ) -> StoreResult<Option<StandingJob>> {
        self.timed("get_standing_job", self.inner.get_standing_job(id))
            .await
    }

    async fn set_standing_job_enabled(
        &self,
        id: crate::domain::StandingJobId,
        enabled: bool,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "set_standing_job_enabled",
            self.inner.set_standing_job_enabled(id, enabled, now),
        )
        .await
    }

    async fn list_task_standing_jobs(
        &self,
        tasks: &[crate::domain::TaskId],
    ) -> StoreResult<Vec<TaskStandingJob>> {
        self.timed(
            "list_task_standing_jobs",
            self.inner.list_task_standing_jobs(tasks),
        )
        .await
    }

    async fn list_pinned_standing_jobs(&self) -> StoreResult<Vec<StandingJob>> {
        self.timed(
            "list_pinned_standing_jobs",
            self.inner.list_pinned_standing_jobs(),
        )
        .await
    }

    async fn list_standing_job_sources(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<StandingJobSource>> {
        self.timed(
            "list_standing_job_sources",
            self.inner.list_standing_job_sources(project),
        )
        .await
    }

    async fn set_standing_job_sources(
        &self,
        job: crate::domain::StandingJobId,
        sources: &[(String, String)],
    ) -> StoreResult<bool> {
        self.timed(
            "set_standing_job_sources",
            self.inner.set_standing_job_sources(job, sources),
        )
        .await
    }

    async fn fleet_queue_run(
        &self,
        run: &crate::store::NewRun,
    ) -> StoreResult<Result<crate::store::FleetRun, crate::store::QueueRefusal>> {
        self.timed("fleet_queue_run", self.inner.fleet_queue_run(run))
            .await
    }

    async fn fleet_queue_operator_run(
        &self,
        run: &crate::store::NewRun,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Result<crate::store::FleetRun, crate::store::QueueRefusal>> {
        self.timed(
            "fleet_queue_operator_run",
            self.inner.fleet_queue_operator_run(run, token, request_id),
        )
        .await
    }

    async fn fleet_claim(
        &self,
        node: crate::domain::FleetNodeId,
        offer: &crate::store::ClaimOffer,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        self.timed("fleet_claim", self.inner.fleet_claim(node, offer))
            .await
    }

    async fn fleet_heartbeat(
        &self,
        node: crate::domain::FleetNodeId,
        report: &crate::store::HeartbeatReport,
    ) -> StoreResult<Option<crate::store::HeartbeatOutcome>> {
        self.timed("fleet_heartbeat", self.inner.fleet_heartbeat(node, report))
            .await
    }

    async fn fleet_phase(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        detail: Option<&str>,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "fleet_phase",
            self.inner.fleet_phase(run, epoch, detail, now),
        )
        .await
    }

    async fn fleet_append_log(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        chunks: &[crate::store::LogChunk],
        cap: i64,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::LogAppend>> {
        self.timed(
            "fleet_append_log",
            self.inner.fleet_append_log(run, epoch, chunks, cap, now),
        )
        .await
    }

    async fn fleet_finish(
        &self,
        run: crate::domain::FleetRunId,
        epoch: i64,
        finish: &crate::store::RunFinish,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        self.timed("fleet_finish", self.inner.fleet_finish(run, epoch, finish))
            .await
    }

    async fn fleet_cancel(
        &self,
        run: crate::domain::FleetRunId,
        by: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        self.timed("fleet_cancel", self.inner.fleet_cancel(run, by, now))
            .await
    }

    async fn fleet_expire(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::ExpiredRun>> {
        self.timed("fleet_expire", self.inner.fleet_expire(now))
            .await
    }

    async fn fleet_set_outcome(
        &self,
        run: crate::domain::FleetRunId,
        outcome: crate::store::RunOutcome,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "fleet_set_outcome",
            self.inner.fleet_set_outcome(run, outcome, now),
        )
        .await
    }

    async fn fleet_nodes(&self) -> StoreResult<Vec<crate::store::FleetNode>> {
        self.timed("fleet_nodes", self.inner.fleet_nodes()).await
    }

    async fn fleet_node_by_token(
        &self,
        token: crate::domain::TokenId,
    ) -> StoreResult<Option<crate::store::FleetNode>> {
        self.timed("fleet_node_by_token", self.inner.fleet_node_by_token(token))
            .await
    }

    async fn fleet_set_node_status(
        &self,
        node: crate::domain::FleetNodeId,
        status: crate::store::NodeStatus,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "fleet_set_node_status",
            self.inner.fleet_set_node_status(node, status, now),
        )
        .await
    }

    async fn fleet_run(
        &self,
        run: crate::domain::FleetRunId,
    ) -> StoreResult<Option<crate::store::FleetRun>> {
        self.timed("fleet_run", self.inner.fleet_run(run)).await
    }

    async fn fleet_runs(
        &self,
        filter: &crate::store::RunFilter,
    ) -> StoreResult<Vec<crate::store::FleetRun>> {
        self.timed("fleet_runs", self.inner.fleet_runs(filter))
            .await
    }

    async fn fleet_run_events(
        &self,
        run: crate::domain::FleetRunId,
    ) -> StoreResult<Vec<crate::store::RunEvent>> {
        self.timed("fleet_run_events", self.inner.fleet_run_events(run))
            .await
    }

    async fn fleet_run_logs(
        &self,
        run: crate::domain::FleetRunId,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::RunLogLine>> {
        self.timed(
            "fleet_run_logs",
            self.inner.fleet_run_logs(run, after_seq, limit),
        )
        .await
    }

    async fn fleet_run_log_tail(
        &self,
        run: crate::domain::FleetRunId,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::RunLogLine>> {
        self.timed(
            "fleet_run_log_tail",
            self.inner.fleet_run_log_tail(run, limit),
        )
        .await
    }

    async fn fleet_credentials(&self) -> StoreResult<Vec<crate::store::FleetCredentialMetadata>> {
        self.timed("fleet_credentials", self.inner.fleet_credentials())
            .await
    }
    async fn fleet_credential_bindings(
        &self,
        credential: &str,
    ) -> StoreResult<Vec<crate::store::FleetCredentialBinding>> {
        self.timed(
            "fleet_credential_bindings",
            self.inner.fleet_credential_bindings(credential),
        )
        .await
    }
    async fn fleet_credential_audit(
        &self,
    ) -> StoreResult<Vec<crate::store::FleetCredentialAuditRecord>> {
        self.timed(
            "fleet_credential_audit",
            self.inner.fleet_credential_audit(),
        )
        .await
    }
    async fn fleet_put_credential(
        &self,
        credential: &crate::store::FleetCredentialWrite,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "fleet_put_credential",
            self.inner.fleet_put_credential(credential, actor, at),
        )
        .await
    }
    async fn fleet_bind_credential(
        &self,
        binding: &crate::store::FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "fleet_bind_credential",
            self.inner.fleet_bind_credential(binding, actor, at),
        )
        .await
    }
    async fn fleet_unbind_credential(
        &self,
        binding: &crate::store::FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "fleet_unbind_credential",
            self.inner.fleet_unbind_credential(binding, actor, at),
        )
        .await
    }
    async fn fleet_fetch_run_credential(
        &self,
        fetch: crate::store::FleetCredentialFetch,
    ) -> StoreResult<Option<crate::store::SealedFleetCredential>> {
        self.timed(
            "fleet_fetch_run_credential",
            self.inner.fleet_fetch_run_credential(fetch),
        )
        .await
    }

    async fn fleet_run_by_short(
        &self,
        short: &str,
    ) -> StoreResult<Option<crate::domain::FleetRunId>> {
        self.timed("fleet_run_by_short", self.inner.fleet_run_by_short(short))
            .await
    }

    async fn fleet_put_github_token(
        &self,
        token: &crate::store::RunGithubToken,
        epoch: i64,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "fleet_put_github_token",
            self.inner.fleet_put_github_token(token, epoch, now),
        )
        .await
    }

    async fn fleet_github_token(
        &self,
        run: crate::domain::FleetRunId,
        fresh_until: time::OffsetDateTime,
    ) -> StoreResult<Option<crate::store::RunGithubToken>> {
        self.timed(
            "fleet_github_token",
            self.inner.fleet_github_token(run, fresh_until),
        )
        .await
    }

    async fn fleet_github_tokens_to_revoke(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::RunGithubToken>> {
        self.timed(
            "fleet_github_tokens_to_revoke",
            self.inner.fleet_github_tokens_to_revoke(now),
        )
        .await
    }

    async fn fleet_mark_github_token_revoked(
        &self,
        id: uuid::Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed(
            "fleet_mark_github_token_revoked",
            self.inner.fleet_mark_github_token_revoked(id, now),
        )
        .await
    }

    async fn fleet_prune_logs(&self, before: time::OffsetDateTime, limit: u32) -> StoreResult<u64> {
        self.timed(
            "fleet_prune_logs",
            self.inner.fleet_prune_logs(before, limit),
        )
        .await
    }

    async fn get_finding(
        &self,
        id: FindingId,
    ) -> StoreResult<Option<(Finding, Vec<FindingEvent>)>> {
        self.timed("get_finding", self.inner.get_finding(id)).await
    }

    async fn set_finding_status(&self, c: &FindingStatusChange<'_>) -> StoreResult<bool> {
        self.timed("set_finding_status", self.inner.set_finding_status(c))
            .await
    }

    async fn set_finding_embedding(&self, w: &FindingEmbeddingWrite<'_>) -> StoreResult<bool> {
        self.timed("set_finding_embedding", self.inner.set_finding_embedding(w))
            .await
    }

    async fn list_findings_needing_embedding(
        &self,
        model: &str,
        limit: u32,
    ) -> StoreResult<Vec<Finding>> {
        self.timed(
            "list_findings_needing_embedding",
            self.inner.list_findings_needing_embedding(model, limit),
        )
        .await
    }

    async fn live_branch_hunks(
        &self,
        project: Option<crate::domain::ProjectId>,
    ) -> StoreResult<Vec<(crate::domain::ProjectId, super::BranchHunks)>> {
        self.timed("live_branch_hunks", self.inner.live_branch_hunks(project))
            .await
    }

    async fn declare_paths(&self, d: &PathsDeclaration<'_>) -> StoreResult<Option<PathsDeclared>> {
        self.timed("declare_paths", self.inner.declare_paths(d))
            .await
    }

    async fn live_reservations(
        &self,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<LiveReservation>> {
        self.timed(
            "live_reservations",
            self.inner.live_reservations(project, now),
        )
        .await
    }

    async fn record_pr_paths(
        &self,
        w: &crate::store::PrPathsWrite,
    ) -> StoreResult<Option<crate::store::PrPathsRecorded>> {
        self.timed("record_pr_paths", self.inner.record_pr_paths(w))
            .await
    }

    async fn record_delegation(&self, d: &DelegationDispatch<'_>) -> StoreResult<Delegation> {
        self.timed("record_delegation", self.inner.record_delegation(d))
            .await
    }

    async fn delegation_activity(
        &self,
        a: &DelegationActivity<'_>,
    ) -> StoreResult<Option<Delegation>> {
        self.timed("delegation_activity", self.inner.delegation_activity(a))
            .await
    }

    async fn mark_delegations_lost(
        &self,
        session: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        self.timed(
            "mark_delegations_lost",
            self.inner.mark_delegations_lost(session, now),
        )
        .await
    }

    async fn list_delegations(
        &self,
        q: &DelegationQuery,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<Delegation>> {
        self.timed("list_delegations", self.inner.list_delegations(q, now))
            .await
    }

    async fn get_delegation(
        &self,
        id: DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Delegation>> {
        self.timed("get_delegation", self.inner.get_delegation(id, now))
            .await
    }

    async fn record_session_tool(
        &self,
        session: SessionId,
        tool: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed(
            "record_session_tool",
            self.inner.record_session_tool(session, tool, now),
        )
        .await
    }

    async fn session_tools(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionTool>> {
        self.timed("session_tools", self.inner.session_tools(sessions))
            .await
    }

    async fn open_delegations(&self, now: OffsetDateTime) -> StoreResult<Vec<Delegation>> {
        self.timed("open_delegations", self.inner.open_delegations(now))
            .await
    }

    async fn release_delegation(
        &self,
        id: DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Delegation>> {
        self.timed("release_delegation", self.inner.release_delegation(id, now))
            .await
    }

    async fn list_settings(&self, scope: SettingScope) -> StoreResult<Vec<StoredSetting>> {
        let Some(cache) = &self.cache else {
            return self
                .timed("list_settings", self.inner.list_settings(scope))
                .await;
        };
        let ticket = match cache.settings(scope) {
            Ok(rows) => return Ok(rows),
            Err(ticket) => ticket,
        };
        let rows = self
            .timed("list_settings", self.inner.list_settings(scope))
            .await?;
        cache.put_settings(scope, rows.clone(), ticket);
        Ok(rows)
    }

    async fn all_settings(&self) -> StoreResult<Vec<(SettingScope, StoredSetting)>> {
        let Some(cache) = &self.cache else {
            return self.timed("all_settings", self.inner.all_settings()).await;
        };
        let ticket = match cache.all_settings() {
            Ok(rows) => return Ok(rows),
            Err(ticket) => ticket,
        };
        let rows = self
            .timed("all_settings", self.inner.all_settings())
            .await?;
        cache.put_all_settings(rows.clone(), ticket);
        Ok(rows)
    }

    async fn put_setting(
        &self,
        scope: SettingScope,
        key: &str,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let out = self
            .timed(
                "put_setting",
                self.inner.put_setting(scope, key, value, by, now),
            )
            .await;
        self.clear_settings();
        out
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
        let out = self
            .timed(
                "put_setting_if",
                self.inner
                    .put_setting_if(scope, key, expected, value, by, now),
            )
            .await;
        self.clear_settings();
        out
    }

    async fn apply_settings_pack(
        &self,
        project: ProjectId,
        changes: &[PackSetting<'_>],
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let out = self
            .timed(
                "apply_settings_pack",
                self.inner.apply_settings_pack(project, changes, by, now),
            )
            .await;
        self.clear_settings();
        out
    }

    async fn setting_events(
        &self,
        scope: SettingScope,
        limit: u32,
    ) -> StoreResult<Vec<SettingEvent>> {
        self.timed("setting_events", self.inner.setting_events(scope, limit))
            .await
    }

    async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        self.timed("get_etag", self.inner.get_etag(key)).await
    }

    async fn put_etag(&self, key: &str, etag: &str, now: OffsetDateTime) -> StoreResult<()> {
        self.timed("put_etag", self.inner.put_etag(key, etag, now))
            .await
    }

    async fn pending_pr_merge(&self, task: TaskId) -> StoreResult<Option<PendingPrMerge>> {
        self.timed("pending_pr_merge", self.inner.pending_pr_merge(task))
            .await
    }

    async fn pending_pr_merge_tasks(&self) -> StoreResult<Vec<TaskId>> {
        self.timed(
            "pending_pr_merge_tasks",
            self.inner.pending_pr_merge_tasks(),
        )
        .await
    }

    async fn start_pr_merge(&self, task: TaskId, pending: &PendingPrMerge) -> StoreResult<bool> {
        self.timed("start_pr_merge", self.inner.start_pr_merge(task, pending))
            .await
    }

    async fn finish_pr_merge(
        &self,
        event: &TaskEvent,
        note: Option<&Message>,
        pending_uuid: Option<&str>,
    ) -> StoreResult<bool> {
        self.timed(
            "finish_pr_merge",
            self.inner.finish_pr_merge(event, note, pending_uuid),
        )
        .await
    }

    async fn delivery_in_flight(&self) -> StoreResult<Vec<InFlight>> {
        self.timed("delivery_in_flight", self.inner.delivery_in_flight())
            .await
    }

    async fn resume_late_links(
        &self,
        host: &str,
        now: OffsetDateTime,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<Task>> {
        self.timed(
            "resume_late_links",
            self.inner.resume_late_links(host, now, since),
        )
        .await
    }

    async fn delivery_settled(&self, since: OffsetDateTime) -> StoreResult<Vec<InFlight>> {
        self.timed("delivery_settled", self.inner.delivery_settled(since))
            .await
    }

    async fn followed_pr_repos(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(crate::domain::ProjectId, String)>> {
        self.timed("followed_pr_repos", self.inner.followed_pr_repos(since))
            .await
    }

    async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>> {
        self.timed("fallback_candidates", self.inner.fallback_candidates(repo))
            .await
    }

    async fn linked_pr_numbers(&self, repo: &str, numbers: &[i64]) -> StoreResult<Vec<i64>> {
        self.timed(
            "linked_pr_numbers",
            self.inner.linked_pr_numbers(repo, numbers),
        )
        .await
    }

    async fn update_pr_snapshot(
        &self,
        s: &PrSnapshot,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        self.timed("update_pr_snapshot", self.inner.update_pr_snapshot(s, now))
            .await
    }

    async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>> {
        self.timed("set_ci", self.inner.set_ci(w)).await
    }

    async fn record_review(&self, w: &ReviewWrite) -> StoreResult<bool> {
        self.timed("record_review", self.inner.record_review(w))
            .await
    }

    async fn mark_review(&self, w: &ReviewMarkWrite) -> StoreResult<bool> {
        self.timed("mark_review", self.inner.mark_review(w)).await
    }

    async fn review_findings(&self, task: TaskId) -> StoreResult<Vec<ReviewFinding>> {
        self.timed("review_findings", self.inner.review_findings(task))
            .await
    }

    async fn reviewed_open_prs(&self) -> StoreResult<Vec<TaskPr>> {
        self.timed("reviewed_open_prs", self.inner.reviewed_open_prs())
            .await
    }

    async fn set_pr_stack_parent(&self, url: &str, task: TaskId, number: i64) -> StoreResult<bool> {
        self.timed(
            "set_pr_stack_parent",
            self.inner.set_pr_stack_parent(url, task, number),
        )
        .await
    }

    async fn set_pr_queue(&self, w: &PrQueueWrite) -> StoreResult<Option<bool>> {
        self.timed("set_pr_queue", self.inner.set_pr_queue(w)).await
    }

    async fn enqueue_review_job(&self, j: &NewReviewJob<'_>) -> StoreResult<ReviewJob> {
        self.timed("enqueue_review_job", self.inner.enqueue_review_job(j))
            .await
    }

    async fn review_job(&self, id: uuid::Uuid) -> StoreResult<Option<ReviewJob>> {
        self.timed("review_job", self.inner.review_job(id)).await
    }

    async fn claim_review_job(
        &self,
        claimer: ReviewClaimer<'_>,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<ReviewJob>> {
        self.timed(
            "claim_review_job",
            self.inner.claim_review_job(claimer, now, lease_for),
        )
        .await
    }

    async fn renew_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<bool> {
        self.timed(
            "renew_review_job",
            self.inner.renew_review_job(id, lease_token, now, lease_for),
        )
        .await
    }

    async fn release_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "release_review_job",
            self.inner.release_review_job(id, lease_token, now),
        )
        .await
    }

    async fn finish_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: ReviewJobEnd,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "finish_review_job",
            self.inner.finish_review_job(id, lease_token, end, now),
        )
        .await
    }

    async fn cancel_review_jobs_for_older_heads(
        &self,
        repo: &str,
        number: i64,
        current_head: &str,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        self.timed(
            "cancel_review_jobs_for_older_heads",
            self.inner
                .cancel_review_jobs_for_older_heads(repo, number, current_head, now),
        )
        .await
    }

    async fn insert_review_receipt(
        &self,
        r: &NewReviewReceipt<'_>,
    ) -> StoreResult<Option<ReviewReceipt>> {
        self.timed("insert_review_receipt", self.inner.insert_review_receipt(r))
            .await
    }

    async fn list_review_receipts(
        &self,
        repo: &str,
        number: i64,
        head_sha: Option<&str>,
    ) -> StoreResult<Vec<ReviewReceipt>> {
        self.timed(
            "list_review_receipts",
            self.inner.list_review_receipts(repo, number, head_sha),
        )
        .await
    }

    async fn prs_by_heads(&self, heads: &[(String, String)]) -> StoreResult<Vec<TaskPr>> {
        self.timed("prs_by_heads", self.inner.prs_by_heads(heads))
            .await
    }

    async fn engine_marks_of(&self, keys: &[PrKey]) -> StoreResult<Vec<EngineMark>> {
        self.timed("engine_marks_of", self.inner.engine_marks_of(keys))
            .await
    }

    async fn prs_by_branch(
        &self,
        repo: &str,
        branch: &str,
        side: super::BranchSide,
    ) -> StoreResult<Vec<TaskPr>> {
        self.timed(
            "prs_by_branch",
            self.inner.prs_by_branch(repo, branch, side),
        )
        .await
    }

    async fn clear_pr_stack_parent(&self, url: &str) -> StoreResult<bool> {
        self.timed(
            "clear_pr_stack_parent",
            self.inner.clear_pr_stack_parent(url),
        )
        .await
    }

    async fn claim_restack(&self, url: &str, parent_sha: &str) -> StoreResult<bool> {
        self.timed("claim_restack", self.inner.claim_restack(url, parent_sha))
            .await
    }

    async fn upsert_untracked_pr(
        &self,
        seen: &crate::store::UntrackedSeen,
    ) -> StoreResult<Option<crate::store::UntrackedPr>> {
        self.timed("upsert_untracked_pr", self.inner.upsert_untracked_pr(seen))
            .await
    }

    async fn untracked_prs(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<crate::store::UntrackedPr>> {
        self.timed("untracked_prs", self.inner.untracked_prs(project))
            .await
    }

    async fn dismiss_untracked_pr(
        &self,
        repo: &str,
        number: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "dismiss_untracked_pr",
            self.inner.dismiss_untracked_pr(repo, number, now),
        )
        .await
    }

    async fn adopt_untracked_pr(
        &self,
        req: &crate::store::AdoptRequest,
    ) -> StoreResult<Option<Task>> {
        self.timed("adopt_untracked_pr", self.inner.adopt_untracked_pr(req))
            .await
    }

    async fn set_github_health(
        &self,
        scope: &str,
        state: HealthState,
        until: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "set_github_health",
            self.inner.set_github_health(scope, state, until, now),
        )
        .await
    }

    async fn github_health(&self) -> StoreResult<Vec<GithubHealth>> {
        self.timed("github_health", self.inner.github_health())
            .await
    }

    async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>> {
        self.timed("task_pr", self.inner.task_pr(task)).await
    }

    async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>> {
        self.timed("task_prs", self.inner.task_prs(tasks)).await
    }

    async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        self.timed("task_stages", self.inner.task_stages(task))
            .await
    }

    async fn record_notice_wake(
        &self,
        key: &NoticeKey,
        woke: NoticeWoke,
        reason: &str,
    ) -> StoreResult<bool> {
        self.timed(
            "record_notice_wake",
            self.inner.record_notice_wake(key, woke, reason),
        )
        .await
    }

    async fn task_notices(&self, task: TaskId) -> StoreResult<Vec<DependencyNotice>> {
        self.timed("task_notices", self.inner.task_notices(task))
            .await
    }

    async fn recent_notices(&self, limit: u32) -> StoreResult<Vec<DependencyNotice>> {
        self.timed("recent_notices", self.inner.recent_notices(limit))
            .await
    }

    async fn subtask_releases(
        &self,
        parents: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, TaskStageRow)>> {
        self.timed("subtask_releases", self.inner.subtask_releases(parents))
            .await
    }

    async fn complete_task(&self, req: &CompleteRequest) -> StoreResult<Option<Completed>> {
        self.timed("complete_task", self.inner.complete_task(req))
            .await
    }

    async fn released_stranded(&self) -> StoreResult<Vec<(Task, bool)>> {
        self.timed("released_stranded", self.inner.released_stranded())
            .await
    }

    async fn advance_stage(&self, m: &StageMove) -> StoreResult<Option<StageMoved>> {
        self.timed("advance_stage", self.inner.advance_stage(m))
            .await
    }

    async fn mark_delivered(
        &self,
        task: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<Transitioned>> {
        self.timed(
            "mark_delivered",
            self.inner.mark_delivered(task, actor, token, now, unblock),
        )
        .await
    }

    async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert> {
        self.timed("insert_signal", self.inner.insert_signal(s))
            .await
    }

    async fn record_version(&self, v: &DeliveryVersion) -> StoreResult<bool> {
        self.timed("record_version", self.inner.record_version(v))
            .await
    }

    async fn get_version(
        &self,
        project: ProjectId,
        version: &str,
    ) -> StoreResult<Option<DeliveryVersion>> {
        self.timed("get_version", self.inner.get_version(project, version))
            .await
    }

    async fn latest_versions(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliveryVersion>> {
        self.timed(
            "latest_versions",
            self.inner.latest_versions(project, limit),
        )
        .await
    }

    async fn tasks_by_merge_sha(
        &self,
        project: ProjectId,
        sha_prefix: &str,
    ) -> StoreResult<Vec<TaskId>> {
        self.timed(
            "tasks_by_merge_sha",
            self.inner.tasks_by_merge_sha(project, sha_prefix),
        )
        .await
    }

    async fn task_by_short_id(
        &self,
        project: ProjectId,
        short: &str,
    ) -> StoreResult<Option<TaskId>> {
        self.timed(
            "task_by_short_id",
            self.inner.task_by_short_id(project, short),
        )
        .await
    }

    async fn recent_signals(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliverySignal>> {
        self.timed("recent_signals", self.inner.recent_signals(project, limit))
            .await
    }

    async fn claim_signal(
        &self,
        s: &DeliverySignal,
        token: uuid::Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<SignalClaim> {
        self.timed(
            "claim_signal",
            self.inner.claim_signal(s, token, lease_until, now),
        )
        .await
    }

    async fn tasks_moved_by(&self, signal: uuid::Uuid) -> StoreResult<Vec<TaskId>> {
        self.timed("tasks_moved_by", self.inner.tasks_moved_by(signal))
            .await
    }

    async fn append_signal_note(
        &self,
        event: &TaskEvent,
        signal: uuid::Uuid,
        token: uuid::Uuid,
    ) -> StoreResult<bool> {
        self.timed(
            "append_signal_note",
            self.inner.append_signal_note(event, signal, token),
        )
        .await
    }

    async fn abandon_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed("abandon_signal", self.inner.abandon_signal(id, token, now))
            .await
    }

    async fn settle_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        outcome: SignalOutcome,
        matched: u32,
    ) -> StoreResult<bool> {
        self.timed(
            "settle_signal",
            self.inner.settle_signal(id, token, outcome, matched),
        )
        .await
    }

    async fn signal_seen(&self, project: ProjectId, delivery_id: &str) -> StoreResult<bool> {
        self.timed("signal_seen", self.inner.signal_seen(project, delivery_id))
            .await
    }

    async fn put_hook(&self, h: &DeliveryHook) -> StoreResult<()> {
        self.timed("put_hook", self.inner.put_hook(h)).await
    }

    async fn delete_hook(&self, project: ProjectId) -> StoreResult<bool> {
        self.timed("delete_hook", self.inner.delete_hook(project))
            .await
    }

    async fn hook_by_id(&self, hook_id: &str) -> StoreResult<Option<DeliveryHook>> {
        self.timed("hook_by_id", self.inner.hook_by_id(hook_id))
            .await
    }

    async fn hook_for_project(&self, project: ProjectId) -> StoreResult<Option<DeliveryHook>> {
        self.timed("hook_for_project", self.inner.hook_for_project(project))
            .await
    }

    // ---- session handoff ----

    async fn create_handoff(&self, h: &NewHandoff) -> StoreResult<Option<Handoff>> {
        self.timed("create_handoff", self.inner.create_handoff(h))
            .await
    }

    async fn handoffs_of_sessions(&self, sessions: &[SessionId]) -> StoreResult<Vec<Handoff>> {
        self.timed(
            "handoffs_of_sessions",
            self.inner.handoffs_of_sessions(sessions),
        )
        .await
    }

    async fn live_handoff(&self, session: SessionId) -> StoreResult<Option<Handoff>> {
        self.timed("live_handoff", self.inner.live_handoff(session))
            .await
    }

    async fn get_handoff(&self, id: HandoffId) -> StoreResult<Option<Handoff>> {
        self.timed("get_handoff", self.inner.get_handoff(id)).await
    }

    async fn transition_handoff(
        &self,
        id: HandoffId,
        from: &[HandoffState],
        c: &HandoffChange<'_>,
    ) -> StoreResult<Option<Handoff>> {
        self.timed(
            "transition_handoff",
            self.inner.transition_handoff(id, from, c),
        )
        .await
    }

    async fn list_handoffs(&self, q: &HandoffQuery) -> StoreResult<Vec<Handoff>> {
        self.timed("list_handoffs", self.inner.list_handoffs(q))
            .await
    }

    async fn due_handoffs(
        &self,
        composing_before: OffsetDateTime,
        resetting_before: OffsetDateTime,
    ) -> StoreResult<Vec<Handoff>> {
        self.timed(
            "due_handoffs",
            self.inner.due_handoffs(composing_before, resetting_before),
        )
        .await
    }

    async fn handoff_tick_due(&self, consumed_since: OffsetDateTime) -> StoreResult<bool> {
        self.timed(
            "handoff_tick_due",
            self.inner.handoff_tick_due(consumed_since),
        )
        .await
    }

    async fn record_runtime(&self, r: &RuntimeReport<'_>) -> StoreResult<()> {
        self.timed("record_runtime", self.inner.record_runtime(r))
            .await
    }

    async fn session_runtime(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionRuntime>> {
        self.timed("session_runtime", self.inner.session_runtime(sessions))
            .await
    }

    async fn rekey_match(&self, m: &RekeyMatch<'_>) -> StoreResult<Option<Handoff>> {
        self.timed("rekey_match", self.inner.rekey_match(m)).await
    }

    async fn rekey_session(
        &self,
        from: SessionId,
        to: SessionId,
        handoff: HandoffId,
        trigger: HandoffTrigger,
        now: OffsetDateTime,
    ) -> StoreResult<Option<RekeyOutcome>> {
        self.timed(
            "rekey_session",
            self.inner.rekey_session(from, to, handoff, trigger, now),
        )
        .await
    }

    async fn retarget_handoff(
        &self,
        id: HandoffId,
        from: SessionId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Handoff>> {
        self.timed(
            "retarget_handoff",
            self.inner.retarget_handoff(id, from, to, now),
        )
        .await
    }

    async fn consume_handoff(
        &self,
        id: HandoffId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Handoff>> {
        self.timed("consume_handoff", self.inner.consume_handoff(id, to, now))
            .await
    }

    async fn enqueue_engine_work(&self, w: &NewEngineWork<'_>) -> StoreResult<EngineWork> {
        self.timed("enqueue_engine_work", self.inner.enqueue_engine_work(w))
            .await
    }

    async fn claim_engine_work(
        &self,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<EngineWork>> {
        self.timed(
            "claim_engine_work",
            self.inner.claim_engine_work(now, lease_for),
        )
        .await
    }

    async fn finish_engine_work(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: WorkEnd<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "finish_engine_work",
            self.inner.finish_engine_work(id, lease_token, end, now),
        )
        .await
    }

    async fn engine_work(&self, key: &PrKey) -> StoreResult<Option<EngineWork>> {
        self.timed("engine_work", self.inner.engine_work(key)).await
    }

    async fn next_engine_work_due(&self) -> StoreResult<Option<OffsetDateTime>> {
        self.timed("next_engine_work_due", self.inner.next_engine_work_due())
            .await
    }

    async fn upsert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
        self.timed("upsert_pr_snapshot", self.inner.upsert_pr_snapshot(s))
            .await
    }

    async fn insert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
        self.timed("insert_pr_snapshot", self.inner.insert_pr_snapshot(s))
            .await
    }

    async fn replace_pr_snapshot(
        &self,
        s: &SnapshotWrite<'_>,
        expected_revision: i64,
    ) -> StoreResult<bool> {
        self.timed(
            "replace_pr_snapshot",
            self.inner.replace_pr_snapshot(s, expected_revision),
        )
        .await
    }

    async fn write_pr_snapshot_merge(
        &self,
        s: &SnapshotWrite<'_>,
        expected_revision: Option<i64>,
        merge: Option<&DeliveryMergeWrite<'_>>,
    ) -> StoreResult<bool> {
        self.timed(
            "write_pr_snapshot_merge",
            self.inner
                .write_pr_snapshot_merge(s, expected_revision, merge),
        )
        .await
    }

    async fn record_patch_drift(&self, rows: &[super::PatchDriftWrite<'_>]) -> StoreResult<()> {
        self.timed("record_patch_drift", self.inner.record_patch_drift(rows))
            .await
    }

    async fn patch_drift(&self, since: time::Date) -> StoreResult<Vec<super::PatchDriftRow>> {
        self.timed("patch_drift", self.inner.patch_drift(since))
            .await
    }

    async fn prune_patch_drift(&self, before: time::Date) -> StoreResult<u64> {
        self.timed("prune_patch_drift", self.inner.prune_patch_drift(before))
            .await
    }

    async fn pr_snapshot(&self, key: &PrKey) -> StoreResult<Option<StoredSnapshot>> {
        self.timed("pr_snapshot", self.inner.pr_snapshot(key)).await
    }

    async fn pr_snapshots(&self, keys: &[PrKey]) -> StoreResult<Vec<StoredSnapshot>> {
        self.timed("pr_snapshots", self.inner.pr_snapshots(keys))
            .await
    }

    async fn repo_pr_snapshots(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<StoredSnapshot>> {
        self.timed(
            "repo_pr_snapshots",
            self.inner.repo_pr_snapshots(forge, host, repo_path),
        )
        .await
    }

    async fn mark_pr_gone(&self, key: &PrKey, at: OffsetDateTime) -> StoreResult<()> {
        self.timed("mark_pr_gone", self.inner.mark_pr_gone(key, at))
            .await
    }

    async fn clear_found_prs(&self, forge: &str, host: &str, repo_path: &str) -> StoreResult<u64> {
        self.timed(
            "clear_found_prs",
            self.inner.clear_found_prs(forge, host, repo_path),
        )
        .await
    }

    async fn repo_prs_gone(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<(i64, OffsetDateTime)>> {
        self.timed(
            "repo_prs_gone",
            self.inner.repo_prs_gone(forge, host, repo_path),
        )
        .await
    }

    async fn open_snapshots_by_branch(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
        branch: &str,
        side: BranchSide,
    ) -> StoreResult<Vec<StoredSnapshot>> {
        self.timed(
            "open_snapshots_by_branch",
            self.inner
                .open_snapshots_by_branch(forge, host, repo_path, branch, side),
        )
        .await
    }

    async fn prune_engine_log(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<EnginePruned> {
        self.timed(
            "prune_engine_log",
            self.inner.prune_engine_log(before, batch),
        )
        .await
    }

    async fn record_engine_action(&self, w: &EngineActionWrite<'_>) -> StoreResult<EngineAction> {
        self.timed("record_engine_action", self.inner.record_engine_action(w))
            .await
    }

    async fn engine_action_done(&self, idempotency_key: &str) -> StoreResult<bool> {
        self.timed(
            "engine_action_done",
            self.inner.engine_action_done(idempotency_key),
        )
        .await
    }

    async fn list_engine_actions(&self, f: &EngineActionFilter) -> StoreResult<Vec<EngineAction>> {
        self.timed("list_engine_actions", self.inner.list_engine_actions(f))
            .await
    }

    async fn engine_dequeue_removal_counts_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<EngineDequeueReasonCount>> {
        self.timed(
            "engine_dequeue_removal_counts_since",
            self.inner.engine_dequeue_removal_counts_since(since),
        )
        .await
    }

    async fn repeated_dequeues_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<RepeatedDequeue>> {
        self.timed(
            "repeated_dequeues_since",
            self.inner.repeated_dequeues_since(since),
        )
        .await
    }

    async fn latest_engine_actions_for_task(
        &self,
        task: uuid::Uuid,
    ) -> StoreResult<Vec<EngineAction>> {
        self.timed(
            "latest_engine_actions_for_task",
            self.inner.latest_engine_actions_for_task(task),
        )
        .await
    }

    async fn put_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool> {
        self.timed("put_engine_mark", self.inner.put_engine_mark(m))
            .await
    }

    async fn put_engine_mark_and_enqueue(
        &self,
        marks: &[EngineMarkWrite<'_>],
        w: &NewEngineWork<'_>,
    ) -> StoreResult<()> {
        self.timed(
            "put_engine_mark_and_enqueue",
            self.inner.put_engine_mark_and_enqueue(marks, w),
        )
        .await
    }

    async fn put_engine_mark_capped(
        &self,
        m: &EngineMarkWrite<'_>,
        rules: &[&str],
        cap: i64,
    ) -> StoreResult<bool> {
        self.timed(
            "put_engine_mark_capped",
            self.inner.put_engine_mark_capped(m, rules, cap),
        )
        .await
    }

    async fn update_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool> {
        self.timed("update_engine_mark", self.inner.update_engine_mark(m))
            .await
    }

    async fn merge_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<()> {
        self.timed("merge_engine_mark", self.inner.merge_engine_mark(m))
            .await
    }

    async fn engine_marks(&self, key: &PrKey) -> StoreResult<Vec<EngineMark>> {
        self.timed("engine_marks", self.inner.engine_marks(key))
            .await
    }

    async fn latest_engine_actions_of_rule(
        &self,
        rule: &str,
        keys: &[PrKey],
    ) -> StoreResult<Vec<EngineAction>> {
        self.timed(
            "latest_engine_actions_of_rule",
            self.inner.latest_engine_actions_of_rule(rule, keys),
        )
        .await
    }

    async fn engine_marks_of_rule(
        &self,
        rule: &str,
        keys: &[PrKey],
    ) -> StoreResult<Vec<EngineMark>> {
        self.timed(
            "engine_marks_of_rule",
            self.inner.engine_marks_of_rule(rule, keys),
        )
        .await
    }

    async fn live_task_marks(
        &self,
        rule: &str,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<EngineMark>> {
        self.timed(
            "live_task_marks",
            self.inner.live_task_marks(rule, forge, host, repo_path),
        )
        .await
    }

    async fn ended_followup_prs(&self) -> StoreResult<Vec<(TaskId, PrKey)>> {
        self.timed("ended_followup_prs", self.inner.ended_followup_prs())
            .await
    }

    async fn claim_engine_send(&self, c: &EngineSendClaim<'_>) -> StoreResult<SendClaim> {
        self.timed("claim_engine_send", self.inner.claim_engine_send(c))
            .await
    }

    async fn finish_engine_send(&self, f: &EngineSendFinish<'_>) -> StoreResult<bool> {
        self.timed("finish_engine_send", self.inner.finish_engine_send(f))
            .await
    }

    async fn seed_engine_send(&self, s: &EngineSendSeed<'_>) -> StoreResult<bool> {
        self.timed("seed_engine_send", self.inner.seed_engine_send(s))
            .await
    }

    async fn engine_send(&self, send_key: &str) -> StoreResult<Option<EngineSend>> {
        self.timed("engine_send", self.inner.engine_send(send_key))
            .await
    }

    async fn upsert_shadow_diff(&self, d: &ShadowDiffWrite<'_>) -> StoreResult<ShadowDiff> {
        self.timed("upsert_shadow_diff", self.inner.upsert_shadow_diff(d))
            .await
    }

    async fn list_shadow_diffs(&self, f: &ShadowDiffFilter) -> StoreResult<Vec<ShadowDiff>> {
        self.timed("list_shadow_diffs", self.inner.list_shadow_diffs(f))
            .await
    }

    async fn record_engine_observation(
        &self,
        o: &super::NewEngineObservation<'_>,
    ) -> StoreResult<()> {
        self.timed(
            "record_engine_observation",
            self.inner.record_engine_observation(o),
        )
        .await
    }

    async fn finish_engine_work_logged(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: super::WorkEnd<'_>,
        now: OffsetDateTime,
        log: &super::NewEngineObservation<'_>,
    ) -> StoreResult<bool> {
        self.timed(
            "finish_engine_work_logged",
            self.inner
                .finish_engine_work_logged(id, lease_token, end, now, log),
        )
        .await
    }

    async fn latest_engine_observations(&self) -> StoreResult<Vec<super::EngineObservation>> {
        self.timed(
            "latest_engine_observations",
            self.inner.latest_engine_observations(),
        )
        .await
    }

    async fn record_engine_pass(&self, pass: &super::EnginePass) -> StoreResult<()> {
        self.timed("record_engine_pass", self.inner.record_engine_pass(pass))
            .await
    }

    async fn last_engine_pass(&self) -> StoreResult<Option<super::EnginePass>> {
        self.timed("last_engine_pass", self.inner.last_engine_pass())
            .await
    }

    async fn engine_observation_tally(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<super::ObservationTally>> {
        self.timed(
            "engine_observation_tally",
            self.inner.engine_observation_tally(since),
        )
        .await
    }

    async fn list_engine_work(&self, limit: u32) -> StoreResult<Vec<super::EngineWork>> {
        self.timed("list_engine_work", self.inner.list_engine_work(limit))
            .await
    }

    async fn engine_snapshot_counts(&self) -> StoreResult<Vec<super::RepoSnapshotCount>> {
        self.timed(
            "engine_snapshot_counts",
            self.inner.engine_snapshot_counts(),
        )
        .await
    }

    async fn put_forge_credential(
        &self,
        c: &NewForgeCredential<'_>,
    ) -> StoreResult<ForgeCredentialInfo> {
        self.timed("put_forge_credential", self.inner.put_forge_credential(c))
            .await
    }

    async fn forge_credential_sealed(
        &self,
        forge: &str,
        host: &str,
        kind: ForgeCredentialKind,
        purpose: CredentialPurpose,
    ) -> StoreResult<Option<SealedForgeCredential>> {
        self.timed(
            "forge_credential_sealed",
            self.inner
                .forge_credential_sealed(forge, host, kind, purpose),
        )
        .await
    }

    async fn list_forge_credentials(&self) -> StoreResult<Vec<ForgeCredentialInfo>> {
        self.timed(
            "list_forge_credentials",
            self.inner.list_forge_credentials(),
        )
        .await
    }

    async fn set_forge_credential_status(
        &self,
        id: uuid::Uuid,
        status: ForgeCredentialStatus,
        reason: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "set_forge_credential_status",
            self.inner
                .set_forge_credential_status(id, status, reason, now),
        )
        .await
    }

    async fn touch_forge_credential(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<()> {
        self.timed(
            "touch_forge_credential",
            self.inner.touch_forge_credential(id, now),
        )
        .await
    }

    async fn upsert_forge_account(&self, a: &ForgeAccountWrite<'_>) -> StoreResult<ForgeAccount> {
        self.timed("upsert_forge_account", self.inner.upsert_forge_account(a))
            .await
    }

    async fn list_forge_accounts(&self, forge: &str, host: &str) -> StoreResult<Vec<ForgeAccount>> {
        self.timed(
            "list_forge_accounts",
            self.inner.list_forge_accounts(forge, host),
        )
        .await
    }

    async fn set_forge_account_status(
        &self,
        forge: &str,
        host: &str,
        external_id: &str,
        status: AccountStatus,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "set_forge_account_status",
            self.inner
                .set_forge_account_status(forge, host, external_id, status, now),
        )
        .await
    }

    async fn claim_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "claim_webhook_delivery",
            self.inner
                .claim_webhook_delivery(forge, host, delivery_id, now),
        )
        .await
    }

    async fn finish_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed(
            "finish_webhook_delivery",
            self.inner
                .finish_webhook_delivery(forge, host, delivery_id, now),
        )
        .await
    }

    async fn enqueue_webhook_delivery(&self, w: &WebhookEnqueue<'_>) -> StoreResult<bool> {
        self.timed(
            "enqueue_webhook_delivery",
            self.inner.enqueue_webhook_delivery(w),
        )
        .await
    }

    async fn claim_webhook_deliveries(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<QueuedWebhook>> {
        self.timed(
            "claim_webhook_deliveries",
            self.inner.claim_webhook_deliveries(now, limit),
        )
        .await
    }

    async fn renew_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "renew_webhook_delivery",
            self.inner
                .renew_webhook_delivery(forge, host, delivery_id, attempts, now),
        )
        .await
    }

    async fn settle_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        settle: &WebhookSettle,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "settle_webhook_delivery",
            self.inner
                .settle_webhook_delivery(forge, host, delivery_id, attempts, settle, now),
        )
        .await
    }

    async fn record_webhook(&self, r: &WebhookRecord<'_>) -> StoreResult<()> {
        self.timed("record_webhook", self.inner.record_webhook(r))
            .await
    }

    async fn add_webhook_health(&self, rows: &[WebhookHealthRow]) -> StoreResult<()> {
        self.timed("add_webhook_health", self.inner.add_webhook_health(rows))
            .await
    }

    async fn webhook_health(
        &self,
        forge: &str,
        since: time::Date,
    ) -> StoreResult<Vec<WebhookHealthRow>> {
        self.timed("webhook_health", self.inner.webhook_health(forge, since))
            .await
    }

    async fn prune_webhook_log(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        self.timed(
            "prune_webhook_log",
            self.inner.prune_webhook_log(before, batch),
        )
        .await
    }

    async fn put_config_snapshot(&self, x: &ConfigSnapshotWrite) -> StoreResult<ConfigSnapshot> {
        let out = self
            .timed("put_config_snapshot", self.inner.put_config_snapshot(x))
            .await;
        // A new snapshot may be a new settings layer.
        self.clear_settings();
        out
    }
    async fn put_config_blob(&self, x: &ConfigBlobWrite) -> StoreResult<()> {
        self.timed("put_config_blob", self.inner.put_config_blob(x))
            .await
    }
    async fn apply_config_snapshot(
        &self,
        snapshot: &ConfigSnapshotWrite,
        replaces: Option<uuid::Uuid>,
        supersede: Option<&str>,
        changes: &[PendingChangeWrite],
        fence: Option<&str>,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        let out = self
            .timed(
                "apply_config_snapshot",
                self.inner
                    .apply_config_snapshot(snapshot, replaces, supersede, changes, fence),
            )
            .await;
        self.clear_settings();
        out
    }
    async fn live_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        let Some(cache) = &self.cache else {
            return self
                .timed("live_config_snapshots", self.inner.live_config_snapshots())
                .await;
        };
        let ticket = match cache.config_layers() {
            Ok(rows) => return Ok(rows),
            Err(ticket) => ticket,
        };
        let rows = self
            .timed("live_config_snapshots", self.inner.live_config_snapshots())
            .await?;
        cache.put_config_layers(rows.clone(), ticket);
        Ok(rows)
    }
    async fn open_pending_changes(&self) -> StoreResult<Vec<PendingChange>> {
        self.timed("open_pending_changes", self.inner.open_pending_changes())
            .await
    }
    async fn approve_pending_change(
        &self,
        id: uuid::Uuid,
        actor: &str,
        snapshot: &ConfigSnapshotWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<bool> {
        let out = self
            .timed(
                "approve_pending_change",
                self.inner
                    .approve_pending_change(id, actor, snapshot, replaces),
            )
            .await;
        self.clear_settings();
        out
    }
    async fn refused_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        self.timed(
            "refused_config_snapshots",
            self.inner.refused_config_snapshots(),
        )
        .await
    }
    async fn put_snapshot_file(&self, x: &SnapshotFileWrite) -> StoreResult<()> {
        self.timed("put_snapshot_file", self.inner.put_snapshot_file(x))
            .await
    }
    async fn create_pending_change(&self, x: &PendingChangeWrite) -> StoreResult<PendingChange> {
        self.timed("create_pending_change", self.inner.create_pending_change(x))
            .await
    }
    async fn replace_pending_change(
        &self,
        x: &PendingChangeWrite,
        replace: &PendingChangeReplace,
    ) -> StoreResult<Option<PendingChange>> {
        self.timed(
            "replace_pending_change",
            self.inner.replace_pending_change(x, replace),
        )
        .await
    }
    async fn find_pending_change(
        &self,
        kind: &str,
        subject: &str,
    ) -> StoreResult<Option<PendingChange>> {
        self.timed(
            "find_pending_change",
            self.inner.find_pending_change(kind, subject),
        )
        .await
    }
    async fn decide_pending_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
    ) -> StoreResult<PendingChange> {
        self.timed(
            "decide_pending_change",
            self.inner.decide_pending_change(id, state, actor, now),
        )
        .await
    }
    async fn approve_extension_config_change(
        &self,
        review: &ExtensionConfigReviewWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<()> {
        let out = self
            .timed(
                "approve_extension_config_change",
                self.inner.approve_extension_config_change(review, replaces),
            )
            .await;
        // The approval writes a new live config snapshot.
        self.clear_settings();
        out
    }
    async fn approve_registry_config_change(
        &self,
        review: &RegistryConfigReviewWrite,
    ) -> StoreResult<()> {
        let out = self
            .timed(
                "approve_registry_config_change",
                self.inner.approve_registry_config_change(review),
            )
            .await;
        // The approval writes a new live config snapshot.
        self.clear_settings();
        out
    }
    async fn put_extension_registry(
        &self,
        x: &ExtensionRegistryWrite,
    ) -> StoreResult<ExtensionRegistry> {
        self.timed(
            "put_extension_registry",
            self.inner.put_extension_registry(x),
        )
        .await
    }
    async fn list_extension_registries(&self) -> StoreResult<Vec<ExtensionRegistry>> {
        self.timed(
            "list_extension_registries",
            self.inner.list_extension_registries(),
        )
        .await
    }
    async fn registry_entry_read(
        &self,
        source_id: uuid::Uuid,
        name: &str,
        version: &str,
        checksum: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        self.timed(
            "registry_entry_read",
            self.inner
                .registry_entry_read(source_id, name, version, checksum),
        )
        .await
    }
    async fn latest_config_snapshot(
        &self,
        source_id: uuid::Uuid,
        commit_sha: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        self.timed(
            "latest_config_snapshot",
            self.inner.latest_config_snapshot(source_id, commit_sha),
        )
        .await
    }
    async fn publish_registry_read(
        &self,
        read: &RegistryReadWrite,
    ) -> StoreResult<RegistryReadOutcome> {
        self.timed(
            "publish_registry_read",
            self.inner.publish_registry_read(read),
        )
        .await
    }
    async fn update_extension_registry(
        &self,
        id: uuid::Uuid,
        commit_sha: Option<&str>,
        state: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<ExtensionRegistry>> {
        self.timed(
            "update_extension_registry",
            self.inner
                .update_extension_registry(id, commit_sha, state, now),
        )
        .await
    }
    async fn put_config_binding(&self, x: &ConfigBindingWrite) -> StoreResult<ConfigBinding> {
        self.timed("put_config_binding", self.inner.put_config_binding(x))
            .await
    }
    async fn get_config_binding(&self) -> StoreResult<Option<ConfigBinding>> {
        self.timed("get_config_binding", self.inner.get_config_binding())
            .await
    }
    async fn queue_config_sync(
        &self,
        repo: &str,
        branch: &str,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "queue_config_sync",
            self.inner.queue_config_sync(repo, branch, commit, now),
        )
        .await
    }
    async fn claim_config_sync(
        &self,
        token: &str,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Option<ConfigBinding>> {
        self.timed(
            "claim_config_sync",
            self.inner.claim_config_sync(token, until, now),
        )
        .await
    }
    async fn finish_config_sync(
        &self,
        token: &str,
        seen: Option<&str>,
        synced: Option<&str>,
        error: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "finish_config_sync",
            self.inner
                .finish_config_sync(token, seen, synced, error, now),
        )
        .await
    }
    async fn queue_project_config_sync(
        &self,
        project: ProjectId,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed(
            "queue_project_config_sync",
            self.inner.queue_project_config_sync(project, commit, now),
        )
        .await
    }
    async fn claim_project_config_syncs(
        &self,
        projects: &[ProjectId],
        limit: u32,
        stale_before: OffsetDateTime,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<QueuedEffect>> {
        self.timed(
            "claim_project_config_syncs",
            self.inner
                .claim_project_config_syncs(projects, limit, stale_before, until, now),
        )
        .await
    }
    async fn finish_project_config_sync(
        &self,
        finish: &ProjectConfigSyncFinish,
    ) -> StoreResult<bool> {
        self.timed(
            "finish_project_config_sync",
            self.inner.finish_project_config_sync(finish),
        )
        .await
    }
    async fn project_config_sync_error(&self, project: ProjectId) -> StoreResult<Option<String>> {
        self.timed(
            "project_config_sync_error",
            self.inner.project_config_sync_error(project),
        )
        .await
    }
    async fn record_source_poll(&self, poll: &SourcePollWrite) -> StoreResult<bool> {
        self.timed("record_source_poll", self.inner.record_source_poll(poll))
            .await
    }
    async fn decide_source_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
        apply: Option<&SourceMove>,
    ) -> StoreResult<bool> {
        self.timed(
            "decide_source_change",
            self.inner
                .decide_source_change(id, state, actor, now, apply),
        )
        .await
    }
    async fn put_source(&self, x: &AgentSourceWrite) -> StoreResult<AgentSource> {
        self.timed("put_source", self.inner.put_source(x)).await
    }
    async fn put_source_guarded(
        &self,
        x: &AgentSourceWrite,
        expect_rev: &str,
        expect_policy: &str,
    ) -> StoreResult<AgentSource> {
        self.timed(
            "put_source_guarded",
            self.inner.put_source_guarded(x, expect_rev, expect_policy),
        )
        .await
    }
    async fn list_sources(&self) -> StoreResult<Vec<AgentSource>> {
        self.timed("list_sources", self.inner.list_sources()).await
    }
    async fn set_source_facts(
        &self,
        id: uuid::Uuid,
        license: Option<&str>,
        behind: Option<(i64, &str)>,
    ) -> StoreResult<()> {
        self.timed(
            "set_source_facts",
            self.inner.set_source_facts(id, license, behind),
        )
        .await
    }
    async fn remove_source(&self, id: uuid::Uuid) -> StoreResult<()> {
        self.timed("remove_source", self.inner.remove_source(id))
            .await
    }
    async fn set_source_auto_install(&self, id: uuid::Uuid, on: bool) -> StoreResult<bool> {
        self.timed(
            "set_source_auto_install",
            self.inner.set_source_auto_install(id, on),
        )
        .await
    }
    async fn set_source_applies_to(
        &self,
        id: uuid::Uuid,
        applies_to: &serde_json::Value,
    ) -> StoreResult<bool> {
        self.timed(
            "set_source_applies_to",
            self.inner.set_source_applies_to(id, applies_to),
        )
        .await
    }
    async fn set_source_disable(
        &self,
        project: uuid::Uuid,
        kind: &str,
        target: &str,
        disabled: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.timed(
            "set_source_disable",
            self.inner
                .set_source_disable(project, kind, target, disabled, now),
        )
        .await
    }
    async fn source_disables(&self, project: uuid::Uuid) -> StoreResult<Vec<SourceDisable>> {
        self.timed("source_disables", self.inner.source_disables(project))
            .await
    }
    async fn replace_plugin_installs(&self, report: &PluginInstallReport) -> StoreResult<()> {
        self.timed(
            "replace_plugin_installs",
            self.inner.replace_plugin_installs(report),
        )
        .await
    }
    async fn list_plugin_installs(&self) -> StoreResult<Vec<PluginInstall>> {
        self.timed("list_plugin_installs", self.inner.list_plugin_installs())
            .await
    }
    async fn put_plugin_answer(&self, answer: &PluginAnswer) -> StoreResult<()> {
        self.timed("put_plugin_answer", self.inner.put_plugin_answer(answer))
            .await
    }
    async fn plugin_answers(&self, host: &str, harness: &str) -> StoreResult<Vec<PluginAnswer>> {
        self.timed("plugin_answers", self.inner.plugin_answers(host, harness))
            .await
    }
    async fn list_plugin_answers(&self) -> StoreResult<Vec<PluginAnswer>> {
        self.timed("list_plugin_answers", self.inner.list_plugin_answers())
            .await
    }
    async fn delete_plugin_answer(&self, key: &PluginAnswerKey) -> StoreResult<bool> {
        self.timed("delete_plugin_answer", self.inner.delete_plugin_answer(key))
            .await
    }
    async fn put_extension_approval(&self, x: &ExtensionApprovalWrite) -> StoreResult<()> {
        self.timed(
            "put_extension_approval",
            self.inner.put_extension_approval(x),
        )
        .await
    }
    async fn extension_approvals(
        &self,
        project_id: uuid::Uuid,
    ) -> StoreResult<Vec<ExtensionApproval>> {
        self.timed(
            "extension_approvals",
            self.inner.extension_approvals(project_id),
        )
        .await
    }
    async fn all_extension_approvals(&self) -> StoreResult<Vec<ExtensionApproval>> {
        self.timed(
            "all_extension_approvals",
            self.inner.all_extension_approvals(),
        )
        .await
    }
    async fn event_sinks(&self) -> StoreResult<Vec<EventSink>> {
        self.timed("event_sinks", self.inner.event_sinks()).await
    }
    async fn claim_event_sink(&self, claim: &EventSinkClaim) -> StoreResult<Option<EventSink>> {
        self.timed("claim_event_sink", self.inner.claim_event_sink(claim))
            .await
    }
    async fn settle_event_sink(&self, settle: &EventSinkSettle) -> StoreResult<bool> {
        self.timed("settle_event_sink", self.inner.settle_event_sink(settle))
            .await
    }
    async fn set_registry_secret(
        &self,
        id: uuid::Uuid,
        sealed: &[u8],
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.timed(
            "set_registry_secret",
            self.inner.set_registry_secret(id, sealed, now),
        )
        .await
    }
    async fn registry_secret(&self, id: uuid::Uuid) -> StoreResult<Option<Vec<u8>>> {
        self.timed("registry_secret", self.inner.registry_secret(id))
            .await
    }
    async fn pin_extension_tools(
        &self,
        key: &ExtensionKey,
        tools_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        self.timed(
            "pin_extension_tools",
            self.inner.pin_extension_tools(key, tools_hash, now),
        )
        .await
    }
    async fn append_extension_audit(&self, x: &ExtensionAuditWrite) -> StoreResult<()> {
        self.timed(
            "append_extension_audit",
            self.inner.append_extension_audit(x),
        )
        .await
    }
    async fn extension_audit(&self, limit: u32) -> StoreResult<Vec<ExtensionAudit>> {
        self.timed("extension_audit", self.inner.extension_audit(limit))
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration as StdDuration;

    use super::*;

    /// A request's tally keeps each method's calls and time, and its pool checkouts; `top`
    /// ranks by time, then calls, then name.
    #[test]
    fn tally_ranks_methods_and_counts_checkouts() {
        let t = StoreTally::default();
        t.record("list_tasks", StdDuration::from_millis(3));
        t.record("task_events", StdDuration::from_millis(5));
        t.record("task_events", StdDuration::from_millis(5));
        t.record("get_task", StdDuration::from_millis(3));
        t.record("list_tasks", StdDuration::ZERO);
        t.acquired(StdDuration::from_millis(2));
        t.acquired(StdDuration::from_millis(1));
        assert_eq!(t.calls(), 5);
        assert_eq!(t.elapsed(), StdDuration::from_millis(16));
        assert_eq!(t.acquires(), 2);
        assert_eq!(t.acquire_wait(), StdDuration::from_millis(3));
        let top: Vec<(&str, u64, u128)> = t
            .top(3)
            .iter()
            .map(|m| (m.method, m.calls, m.elapsed.as_millis()))
            .collect();
        assert_eq!(
            top,
            vec![
                ("task_events", 2, 10),
                ("list_tasks", 2, 3),
                ("get_task", 1, 3)
            ]
        );
    }
}
