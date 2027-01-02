//! A `Store` that delegates every call to another and can hold one call at a named method,
//! so a test can run another caller's writes in the window between two of a service's
//! reads (a race that real concurrency hits too rarely to test).
//!
//! `pause_at("task_projects")` arms it: the next call to that method waits, before reaching
//! the inner store, until the test calls `Paused::resume`. It holds one call only.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axle::domain::*;
use axle::settings::{SettingEvent, SettingScope, StoredSetting};
use axle::store::*;
use time::{Duration, OffsetDateTime};
use tokio::sync::oneshot;

/// Delegates to `inner`, holding the armed call.
pub struct PausingStore {
    inner: Arc<dyn Store>,
    armed: Mutex<Option<Armed>>,
    /// A method whose next call fails (see `fail_once`); only selected methods check it.
    failing: Mutex<Option<&'static str>>,
    /// A scope `token_scopes` and `listed_token_scopes` add to every token's grants (see `add_token_scope`).
    extra_scope: Mutex<Option<ScopeInfo>>,
    /// How many calls reached each method (see `calls`).
    calls: Mutex<std::collections::HashMap<&'static str, u32>>,
}

struct Armed {
    method: &'static str,
    reached: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

/// A held call: `reached` once it is waiting, `resume` to let it through.
pub struct Paused {
    reached: oneshot::Receiver<()>,
    resume: oneshot::Sender<()>,
}

impl Paused {
    /// Waits until the armed call is being held.
    pub async fn reached(&mut self) {
        (&mut self.reached)
            .await
            .expect("the armed call was reached");
    }

    /// Lets the held call reach the inner store.
    pub fn resume(self) {
        let _ = self.resume.send(());
    }
}

impl PausingStore {
    pub fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            armed: Mutex::new(None),
            failing: Mutex::new(None),
            extra_scope: Mutex::new(None),
            calls: Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// Makes the next call to `method` fail with a store error, before it reaches the inner
    /// store. Only selected methods check it (`record_version`, `metrics_counts`, `insert_signal`,
    /// `advance_stage`, `transition_task`, …: those that call `maybe_fail`).
    pub fn fail_once(&self, method: &'static str) {
        *self.failing.lock().unwrap() = Some(method);
    }

    /// Makes `token_scopes` and `listed_token_scopes` report `scope` as granted to every token too, so a SQLite test
    /// (one scope only) can render a token with several grants.
    pub fn add_token_scope(&self, scope: ScopeInfo) {
        *self.extra_scope.lock().unwrap() = Some(scope);
    }

    fn maybe_fail(&self, method: &'static str) -> StoreResult<()> {
        let mut failing = self.failing.lock().unwrap();
        if *failing == Some(method) {
            *failing = None;
            return Err(StoreError::Corrupt(format!("injected failure in {method}")));
        }
        Ok(())
    }

    /// Holds the next call to `method` until the returned handle resumes it.
    pub fn pause_at(&self, method: &'static str) -> Paused {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        *self.armed.lock().unwrap() = Some(Armed {
            method,
            reached: reached_tx,
            resume: resume_rx,
        });
        Paused {
            reached: reached_rx,
            resume: resume_tx,
        }
    }

    /// How many calls have reached `method` so far.
    pub fn calls(&self, method: &str) -> u32 {
        self.calls.lock().unwrap().get(method).copied().unwrap_or(0)
    }

    async fn before(&self, method: &'static str) {
        *self.calls.lock().unwrap().entry(method).or_default() += 1;
        let hit = {
            let mut armed = self.armed.lock().unwrap();
            if armed.as_ref().is_some_and(|a| a.method == method) {
                armed.take()
            } else {
                None
            }
        };
        if let Some(a) = hit {
            let _ = a.reached.send(());
            let _ = a.resume.await;
        }
    }
}

#[async_trait]
impl Store for PausingStore {
    async fn ping(&self) -> StoreResult<()> {
        self.before("ping").await;
        self.inner.ping().await
    }

    fn scope_id(&self) -> axle::domain::ScopeId {
        self.inner.scope_id()
    }

    async fn insert_token(
        &self,
        id: TokenId,
        label: &str,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("insert_token").await;
        self.inner.insert_token(id, label, hash, now).await
    }

    async fn check_token(&self, hash: &str, now: OffsetDateTime) -> StoreResult<Option<TokenId>> {
        self.before("check_token").await;
        self.inner.check_token(hash, now).await
    }

    async fn stamp_token_used(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        self.before("stamp_token_used").await;
        self.inner.stamp_token_used(id, now).await
    }

    async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        self.before("revoke_token").await;
        self.inner.revoke_token(id, now).await
    }

    async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>> {
        self.before("list_tokens").await;
        self.inner.list_tokens().await
    }

    async fn check_token_scopes(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<axle::store::VerifiedToken>> {
        self.before("check_token_scopes").await;
        let Some(mut verified) = self.inner.check_token_scopes(hash, now).await? else {
            return Ok(None);
        };
        if let Some(extra) = self.extra_scope.lock().unwrap().clone() {
            verified.scopes.push(extra);
        }
        Ok(Some(verified))
    }

    async fn list_operator_tokens(&self) -> StoreResult<Vec<axle::store::OperatorToken>> {
        self.before("list_operator_tokens").await;
        self.inner.list_operator_tokens().await
    }

    async fn token_scopes(&self, token: TokenId) -> StoreResult<Vec<ScopeInfo>> {
        self.before("token_scopes").await;
        let mut scopes = self.inner.token_scopes(token).await?;
        if let Some(extra) = self.extra_scope.lock().unwrap().clone() {
            scopes.push(extra);
        }
        Ok(scopes)
    }

    async fn listed_token_scopes(
        &self,
    ) -> StoreResult<std::collections::HashMap<TokenId, Vec<ScopeInfo>>> {
        self.before("listed_token_scopes").await;
        let mut map = self.inner.listed_token_scopes().await?;
        if let Some(extra) = self.extra_scope.lock().unwrap().clone() {
            for scopes in map.values_mut() {
                scopes.push(extra.clone());
            }
        }
        Ok(map)
    }

    async fn grant_token_scope(
        &self,
        token: TokenId,
        scope: ScopeId,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("grant_token_scope").await;
        self.inner.grant_token_scope(token, scope, now).await
    }

    async fn revoke_token_scope(&self, token: TokenId, scope: ScopeId) -> StoreResult<bool> {
        self.before("revoke_token_scope").await;
        self.inner.revoke_token_scope(token, scope).await
    }

    async fn insert_enrollment(&self, e: &NewEnrollment<'_>) -> StoreResult<()> {
        self.before("insert_enrollment").await;
        self.inner.insert_enrollment(e).await
    }

    async fn consume_code(
        &self,
        secret_hash: &str,
        host: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<Option<Enrollment>> {
        self.before("consume_code").await;
        self.inner.consume_code(secret_hash, host, now, token).await
    }

    async fn device_by_user_code(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        self.before("device_by_user_code").await;
        self.inner.device_by_user_code(user_code_hash, now).await
    }

    async fn decide_device(
        &self,
        id: EnrollmentId,
        approve: bool,
        role: Option<axle::domain::OperatorRole>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        self.before("decide_device").await;
        self.inner.decide_device(id, approve, role, now).await
    }

    async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        interval: time::Duration,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        self.before("poll_device").await;
        self.inner
            .poll_device(secret_hash, now, interval, token)
            .await
    }

    async fn cancel_enrollment(&self, id: EnrollmentId, now: OffsetDateTime) -> StoreResult<bool> {
        self.before("cancel_enrollment").await;
        self.inner.cancel_enrollment(id, now).await
    }

    async fn list_pending_enrollments(&self, now: OffsetDateTime) -> StoreResult<Vec<Enrollment>> {
        self.before("list_pending_enrollments").await;
        self.inner.list_pending_enrollments(now).await
    }

    async fn insert_outbox(
        &self,
        kind: &str,
        project: Option<ProjectId>,
        payload: &serde_json::Value,
        now: OffsetDateTime,
    ) -> StoreResult<i64> {
        self.before("insert_outbox").await;
        {
            let mut failing = self.failing.lock().unwrap();
            if *failing == Some(kind) {
                *failing = None;
                return Err(StoreError::Corrupt(format!(
                    "injected failure in outbox event {kind}"
                )));
            }
        }
        self.maybe_fail("insert_outbox")?;
        self.inner.insert_outbox(kind, project, payload, now).await
    }

    async fn outbox_high_watermark(&self) -> StoreResult<i64> {
        self.inner.outbox_high_watermark().await
    }

    async fn outbox_start_cursor(&self, lookback: i64) -> StoreResult<OutboxCursor> {
        self.before("outbox_start_cursor").await;
        self.inner.outbox_start_cursor(lookback).await
    }

    async fn relay_outbox_since(&self, after: i64, limit: u32) -> StoreResult<Vec<OutboxRow>> {
        self.inner.relay_outbox_since(after, limit).await
    }

    async fn outbox_listener(&self) -> StoreResult<Option<sqlx::postgres::PgListener>> {
        self.inner.outbox_listener().await
    }

    async fn prune_outbox(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        self.before("prune_outbox").await;
        self.maybe_fail("prune_outbox")?;
        self.inner.prune_outbox(before, batch).await
    }

    async fn outbox_since(
        &self,
        session: SessionId,
        kinds: &[&str],
        since: OffsetDateTime,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<axle::store::OutboxEvent>> {
        self.before("outbox_since").await;
        self.inner
            .outbox_since(session, kinds, since, after_seq, limit)
            .await
    }

    async fn upsert_project(
        &self,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        self.before("upsert_project").await;
        self.inner.upsert_project(key, display_name, now).await
    }

    async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>> {
        self.before("get_project_by_key").await;
        self.inner.get_project_by_key(key).await
    }

    async fn set_task_source_config(&self, config: &TaskSourceConfig) -> StoreResult<()> {
        self.before("set_task_source_config").await;
        self.inner.set_task_source_config(config).await
    }

    async fn get_task_source_config(
        &self,
        project: ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<TaskSourceConfig>> {
        self.before("get_task_source_config").await;
        self.inner
            .get_task_source_config(project, source, host)
            .await
    }

    async fn list_task_source_configs(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Vec<TaskSourceConfig>> {
        self.before("list_task_source_configs").await;
        self.inner.list_task_source_configs(source, host).await
    }

    async fn list_all_task_source_configs(&self) -> StoreResult<Vec<TaskSourceConfig>> {
        self.before("list_all_task_source_configs").await;
        self.inner.list_all_task_source_configs().await
    }

    async fn insert_external_ref(&self, external_ref: &ExternalRef) -> StoreResult<bool> {
        self.before("insert_external_ref").await;
        self.inner.insert_external_ref(external_ref).await
    }

    async fn get_external_ref(
        &self,
        source: &str,
        host: &str,
        external_id: &str,
    ) -> StoreResult<Option<ExternalRef>> {
        self.before("get_external_ref").await;
        self.inner.get_external_ref(source, host, external_id).await
    }

    async fn latest_external_ref(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<ExternalRef>> {
        self.before("latest_external_ref").await;
        self.inner.latest_external_ref(source, host).await
    }

    async fn count_external_refs_since(
        &self,
        source: &str,
        project: ProjectId,
        since: OffsetDateTime,
    ) -> StoreResult<u32> {
        self.before("count_external_refs_since").await;
        self.inner
            .count_external_refs_since(source, project, since)
            .await
    }

    async fn list_external_refs_for_task(
        &self,
        task: axle::domain::TaskId,
    ) -> StoreResult<Vec<ExternalRef>> {
        self.before("list_external_refs_for_task").await;
        self.inner.list_external_refs_for_task(task).await
    }

    async fn list_external_refs_for_tasks(
        &self,
        tasks: &[axle::domain::TaskId],
    ) -> StoreResult<Vec<ExternalRef>> {
        self.before("list_external_refs_for_tasks").await;
        self.inner.list_external_refs_for_tasks(tasks).await
    }

    async fn enqueue_task_source_effect(&self, effect: &NewTaskSourceEffect) -> StoreResult<bool> {
        self.before("enqueue_task_source_effect").await;
        self.inner.enqueue_task_source_effect(effect).await
    }
    async fn claim_task_source_effects(
        &self,
        claim: TaskSourceEffectClaim,
    ) -> StoreResult<Vec<TaskSourceEffect>> {
        self.before("claim_task_source_effects").await;
        self.inner.claim_task_source_effects(claim).await
    }
    async fn complete_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("complete_task_source_effect").await;
        self.inner
            .complete_task_source_effect(id, attempt, lease_token, now)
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
        self.before("retry_task_source_effect").await;
        self.inner
            .retry_task_source_effect(id, attempt, lease_token, available_at, last_error, now)
            .await
    }

    async fn task_source_effect_health(
        &self,
        project: ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<TaskSourceEffectHealth> {
        self.before("task_source_effect_health").await;
        self.inner
            .task_source_effect_health(project, source, host)
            .await
    }

    async fn enqueue_effect(&self, effect: &NewQueuedEffect) -> StoreResult<bool> {
        self.before("enqueue_effect").await;
        self.inner.enqueue_effect(effect).await
    }
    async fn claim_effects(&self, claim: EffectClaim) -> StoreResult<Vec<QueuedEffect>> {
        self.before("claim_effects").await;
        self.inner.claim_effects(claim).await
    }
    async fn settle_effect(&self, settlement: &EffectSettlement) -> StoreResult<bool> {
        self.before("settle_effect").await;
        self.inner.settle_effect(settlement).await
    }
    async fn hold_effect(&self, settlement: &EffectSettlement) -> StoreResult<bool> {
        self.before("hold_effect").await;
        self.inner.hold_effect(settlement).await
    }
    async fn renew_effect(&self, renewal: EffectRenewal) -> StoreResult<bool> {
        self.before("renew_effect").await;
        self.inner.renew_effect(renewal).await
    }
    async fn retry_dead_effect(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<bool> {
        self.before("retry_dead_effect").await;
        self.inner.retry_dead_effect(id, now).await
    }
    async fn retry_dead_effect_audited(
        &self,
        id: uuid::Uuid,
        now: OffsetDateTime,
        audit: &ExtensionAuditWrite,
    ) -> StoreResult<bool> {
        self.before("retry_dead_effect_audited").await;
        self.inner.retry_dead_effect_audited(id, now, audit).await
    }
    async fn list_stuck_effects(&self, query: StuckEffectsQuery) -> StoreResult<Vec<QueuedEffect>> {
        self.before("list_stuck_effects").await;
        self.inner.list_stuck_effects(query).await
    }

    async fn claim_effects_of_kind(
        &self,
        kind: &str,
        claim: axle::store::EffectClaim,
    ) -> StoreResult<Vec<QueuedEffect>> {
        self.before("claim_effects_of_kind").await;
        self.inner.claim_effects_of_kind(kind, claim).await
    }

    async fn effects_by_key(&self, kind: &str, keys: &[String]) -> StoreResult<Vec<QueuedEffect>> {
        self.before("effects_by_key").await;
        self.inner.effects_by_key(kind, keys).await
    }

    async fn cancel_effect_by_key(
        &self,
        kind: &str,
        key: &str,
        reason: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("cancel_effect_by_key").await;
        self.inner
            .cancel_effect_by_key(kind, key, reason, now)
            .await
    }

    async fn transition_task_with_effect(
        &self,
        req: &TransitionRequest,
        effect: &axle::store::NewQueuedEffect,
    ) -> StoreResult<Option<Transitioned>> {
        self.before("transition_task_with_effect").await;
        self.inner.transition_task_with_effect(req, effect).await
    }

    async fn open_owner_mail(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        self.before("open_owner_mail").await;
        self.inner.open_owner_mail(task).await
    }

    async fn approve_plan_auto(
        &self,
        a: &axle::store::PlanAutoApproval,
    ) -> StoreResult<axle::store::PlanAutoApproved> {
        self.before("approve_plan_auto").await;
        self.inner.approve_plan_auto(a).await
    }

    async fn get_project(&self, id: ProjectId) -> StoreResult<Option<Project>> {
        self.before("get_project").await;
        self.inner.get_project(id).await
    }

    async fn list_projects(&self) -> StoreResult<Vec<Project>> {
        self.before("list_projects").await;
        self.inner.list_projects().await
    }

    async fn project_activity(&self) -> StoreResult<Vec<axle::store::ProjectActivity>> {
        self.before("project_activity").await;
        self.inner.project_activity().await
    }

    async fn rename_project(&self, id: ProjectId, display_name: &str) -> StoreResult<()> {
        self.before("rename_project").await;
        self.inner.rename_project(id, display_name).await
    }

    async fn sync_forge_repos(&self, sync: ForgeRepoSync<'_>) -> StoreResult<ForgeRepoSyncOutcome> {
        self.before("sync_forge_repos").await;
        self.inner.sync_forge_repos(sync).await
    }

    async fn set_project_hidden(
        &self,
        id: ProjectId,
        hidden: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("set_project_hidden").await;
        self.inner.set_project_hidden(id, hidden, now).await
    }

    async fn list_project_forge_links(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<axle::store::ProjectForgeLink>> {
        self.before("list_project_forge_links").await;
        self.inner.list_project_forge_links(project).await
    }

    async fn local_project(
        &self,
        host: &str,
        folder: &str,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        self.before("local_project").await;
        self.inner
            .local_project(host, folder, key, display_name, now)
            .await
    }

    async fn find_local_project(&self, host: &str, folder: &str) -> StoreResult<Option<Project>> {
        self.before("find_local_project").await;
        self.inner.find_local_project(host, folder).await
    }

    async fn local_route_is_mine(
        &self,
        host: &str,
        folder: &str,
        token: TokenId,
    ) -> StoreResult<bool> {
        self.before("local_route_is_mine").await;
        self.inner.local_route_is_mine(host, folder, token).await
    }

    async fn note_adoption(&self, id: ProjectId, key: &str) -> StoreResult<()> {
        self.before("note_adoption").await;
        self.inner.note_adoption(id, key).await
    }

    async fn adopt_project(
        &self,
        id: ProjectId,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Adoption> {
        self.before("adopt_project").await;
        self.inner.adopt_project(id, display_name, now).await
    }

    async fn move_project(
        &self,
        id: ProjectId,
        target: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        self.before("move_project").await;
        self.inner.move_project(id, target, now).await
    }

    async fn upsert_agent(
        &self,
        project: Option<ProjectId>,
        host: &str,
        harness: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Agent> {
        self.before("upsert_agent").await;
        self.inner.upsert_agent(project, host, harness, now).await
    }

    async fn get_agent(&self, id: AgentId) -> StoreResult<Option<Agent>> {
        self.before("get_agent").await;
        self.inner.get_agent(id).await
    }

    async fn agent_capabilities(&self, id: AgentId) -> StoreResult<Option<CapabilityProfile>> {
        self.before("agent_capabilities").await;
        self.inner.agent_capabilities(id).await
    }

    async fn set_agent_capabilities(
        &self,
        id: AgentId,
        profile: &CapabilityProfile,
    ) -> StoreResult<bool> {
        self.before("set_agent_capabilities").await;
        self.inner.set_agent_capabilities(id, profile).await
    }

    async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>> {
        self.before("list_agents").await;
        self.inner.list_agents(limit).await
    }

    async fn put_agent_models(
        &self,
        agent: AgentId,
        models: &[ReportedModel],
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("put_agent_models").await;
        self.inner.put_agent_models(agent, models, now).await
    }

    async fn reported_models(&self) -> StoreResult<Vec<HarnessModels>> {
        self.before("reported_models").await;
        self.inner.reported_models().await
    }

    async fn agent_options(&self, search: &OptionSearch) -> StoreResult<Vec<AgentMatch>> {
        self.before("agent_options").await;
        self.inner.agent_options(search).await
    }

    async fn create_session(
        &self,
        id: SessionId,
        agent: AgentId,
        token: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<Session> {
        self.before("create_session").await;
        self.inner.create_session(id, agent, token, now).await
    }

    async fn touch_heartbeat(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        self.before("touch_heartbeat").await;
        self.inner.touch_heartbeat(id, now).await
    }

    async fn touch_tool_call(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        self.before("touch_tool_call").await;
        self.inner.touch_tool_call(id, now).await
    }

    async fn get_sessions(&self, ids: &[SessionId]) -> StoreResult<Vec<Session>> {
        self.before("get_sessions").await;
        self.inner.get_sessions(ids).await
    }

    async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        self.before("get_session").await;
        self.inner.get_session(id).await
    }

    async fn set_session_bundle_rev(&self, id: SessionId, rev: &str) -> StoreResult<()> {
        self.before("set_session_bundle_rev").await;
        self.inner.set_session_bundle_rev(id, rev).await
    }

    async fn record_session_skill(&self, skill: &SessionSkill) -> StoreResult<()> {
        self.before("record_session_skill").await;
        self.inner.record_session_skill(skill).await
    }

    async fn session_skills(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionSkill>> {
        self.before("session_skills").await;
        self.inner.session_skills(sessions).await
    }

    async fn list_sessions(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        self.before("list_sessions").await;
        self.inner.list_sessions(project).await
    }

    async fn list_live_sessions(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        self.before("list_live_sessions").await;
        self.inner.list_live_sessions(since).await
    }

    async fn prune_idle_sessions(
        &self,
        hide_before: OffsetDateTime,
        purge_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<axle::store::SessionPrune> {
        self.before("prune_idle_sessions").await;
        self.inner
            .prune_idle_sessions(hide_before, purge_before, now)
            .await
    }

    async fn host_uses(&self, since: OffsetDateTime) -> StoreResult<Vec<axle::store::HostUse>> {
        self.before("host_uses").await;
        self.inner.host_uses(since).await
    }

    async fn rename_host(
        &self,
        token: TokenId,
        to: &str,
        now: OffsetDateTime,
    ) -> StoreResult<axle::store::HostRename> {
        self.before("rename_host").await;
        self.inner.rename_host(token, to, now).await
    }

    async fn release_host(
        &self,
        token: TokenId,
        host: &str,
        now: OffsetDateTime,
    ) -> StoreResult<axle::store::HostRelease> {
        self.before("release_host").await;
        self.inner.release_host(token, host, now).await
    }

    async fn host_alias(&self, token: TokenId, host: &str) -> StoreResult<Option<String>> {
        self.before("host_alias").await;
        self.inner.host_alias(token, host).await
    }

    async fn replace_token(&self, old: TokenId, new_hash: &str) -> StoreResult<()> {
        self.before("replace_token").await;
        self.inner.replace_token(old, new_hash).await
    }

    async fn insert_operator_task_dispatch(
        &self,
        request: &OperatorTaskDispatch,
    ) -> StoreResult<bool> {
        self.before("insert_operator_task_dispatch").await;
        self.inner.insert_operator_task_dispatch(request).await
    }

    async fn operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Option<OperatorTaskDispatch>> {
        self.before("operator_task_dispatch").await;
        self.inner.operator_task_dispatch(token, request_id).await
    }

    async fn complete_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<()> {
        self.before("complete_operator_task_dispatch").await;
        self.inner
            .complete_operator_task_dispatch(token, request_id)
            .await
    }

    async fn settle_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        payload: Option<&str>,
    ) -> StoreResult<()> {
        self.before("settle_operator_task_dispatch").await;
        self.inner
            .settle_operator_task_dispatch(token, request_id, payload)
            .await
    }

    async fn take_over_operator_task_dispatch(
        &self,
        token: TokenId,
        request_id: uuid::Uuid,
        seen_at: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("take_over_operator_task_dispatch").await;
        self.inner
            .take_over_operator_task_dispatch(token, request_id, seen_at, now)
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
        self.before("insert_task").await;
        self.inner
            .insert_task(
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
        source_ref: &ExternalRefDraft,
    ) -> StoreResult<TaskInsert> {
        self.before("insert_task_with_source").await;
        self.inner
            .insert_task_with_source(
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
        self.before("insert_parent_above").await;
        self.inner.insert_parent_above(req).await
    }

    async fn add_task_projects(
        &self,
        req: &AddProjectsRequest<'_>,
    ) -> StoreResult<Option<ProjectsAdded>> {
        self.before("add_task_projects").await;
        self.inner.add_task_projects(req).await
    }

    async fn relate_tasks(&self, req: &RelateRequest<'_>) -> StoreResult<Related> {
        self.before("relate_tasks").await;
        self.inner.relate_tasks(req).await
    }

    async fn move_task(&self, req: &MoveRequest) -> StoreResult<Moved> {
        self.before("move_task").await;
        self.inner.move_task(req).await
    }
    async fn set_task_ranks(
        &self,
        writes: &[RankWrite],
        expect: &[RankWrite],
        priority: Option<axle::domain::Priority>,
    ) -> StoreResult<bool> {
        self.before("set_task_ranks").await;
        self.maybe_fail("set_task_ranks")?;
        self.inner.set_task_ranks(writes, expect, priority).await
    }
    async fn set_task_priority(&self, req: &PriorityRequest) -> StoreResult<PriorityOutcome> {
        self.before("set_task_priority").await;
        self.maybe_fail("set_task_priority")?;
        self.inner.set_task_priority(req).await
    }

    async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>> {
        self.before("task_links").await;
        self.inner.task_links(task).await
    }

    async fn get_tasks(&self, ids: &[TaskId]) -> StoreResult<Vec<Task>> {
        self.before("get_tasks").await;
        self.inner.get_tasks(ids).await
    }

    async fn task_stages_of(&self, ids: &[TaskId]) -> StoreResult<Vec<axle::domain::TaskStageRow>> {
        self.before("task_stages_of").await;
        self.inner.task_stages_of(ids).await
    }

    async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        self.before("get_task").await;
        self.inner.get_task(id).await
    }

    async fn duplicate_candidates(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<DuplicateCandidate>> {
        self.before("duplicate_candidates").await;
        self.maybe_fail("duplicate_candidates")?;
        self.inner.duplicate_candidates(project, now).await
    }

    async fn wake_settings(&self, project: ProjectId) -> StoreResult<ProjectWakeSettings> {
        self.before("wake_settings").await;
        self.inner.wake_settings(project).await
    }

    async fn put_wake_settings(
        &self,
        s: &ProjectWakeSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("put_wake_settings").await;
        self.inner.put_wake_settings(s, now).await
    }

    async fn server_settings(&self) -> StoreResult<ServerSettings> {
        self.before("server_settings").await;
        self.inner.server_settings().await
    }

    async fn put_server_settings(
        &self,
        s: &ServerSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("put_server_settings").await;
        self.inner.put_server_settings(s, now).await
    }

    async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()> {
        self.before("insert_wake_attempt").await;
        self.inner.insert_wake_attempt(a).await
    }

    async fn insert_wake_attempts(&self, rows: &[WakeAttempt]) -> StoreResult<()> {
        self.before("insert_wake_attempts").await;
        self.inner.insert_wake_attempts(rows).await
    }

    async fn wake_caps(
        &self,
        q: &axle::store::WakeCapQuery,
    ) -> StoreResult<Vec<(SessionId, axle::store::WakeCaps)>> {
        self.before("wake_caps").await;
        self.inner.wake_caps(q).await
    }

    async fn last_wakes_sent(&self, sessions: &[SessionId]) -> StoreResult<Vec<WakeAttempt>> {
        self.before("last_wakes_sent").await;
        self.inner.last_wakes_sent(sessions).await
    }

    async fn last_wake_sent(&self, session: SessionId) -> StoreResult<Option<WakeAttempt>> {
        self.before("last_wake_sent").await;
        self.inner.last_wake_sent(session).await
    }

    async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        self.before("count_wake_attempts").await;
        self.inner.count_wake_attempts(q).await
    }

    async fn last_wake_attempts(
        &self,
        q: &AttemptQuery,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, OffsetDateTime)>> {
        self.before("last_wake_attempts").await;
        self.inner.last_wake_attempts(q, sessions).await
    }

    async fn prune_wake_attempts(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        self.before("prune_wake_attempts").await;
        self.inner.prune_wake_attempts(before, batch).await
    }

    async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim> {
        self.before("claim_receiver").await;
        self.inner.claim_receiver(c).await
    }

    async fn renew_receiver(
        &self,
        session: SessionId,
        receiver: &str,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("renew_receiver").await;
        self.inner.renew_receiver(session, receiver, until).await
    }

    async fn release_receiver(&self, session: SessionId, receiver: &str) -> StoreResult<bool> {
        self.before("release_receiver").await;
        self.inner.release_receiver(session, receiver).await
    }

    async fn receiver_lease(&self, session: SessionId) -> StoreResult<Option<ReceiverLease>> {
        self.before("receiver_lease").await;
        self.inner.receiver_lease(session).await
    }

    async fn expire_receivers(&self, now: OffsetDateTime) -> StoreResult<Vec<SessionId>> {
        self.before("expire_receivers").await;
        self.maybe_fail("expire_receivers")?;
        self.inner.expire_receivers(now).await
    }

    async fn find_request(
        &self,
        from: AgentId,
        project: ProjectId,
        dedupe_key: &str,
        since: OffsetDateTime,
    ) -> StoreResult<Option<Task>> {
        self.before("find_request").await;
        self.inner
            .find_request(from, project, dedupe_key, since)
            .await
    }

    async fn count_requests_by(&self, from: AgentId, since: OffsetDateTime) -> StoreResult<u32> {
        self.before("count_requests_by").await;
        self.inner.count_requests_by(from, since).await
    }

    async fn oldest_request_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        self.before("oldest_request_by").await;
        self.inner.oldest_request_by(from, since).await
    }

    async fn count_pending_requests(&self, project: ProjectId) -> StoreResult<u32> {
        self.before("count_pending_requests").await;
        self.inner.count_pending_requests(project).await
    }

    async fn insert_request(
        &self,
        task: &Task,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        admit: &RequestAdmission,
    ) -> StoreResult<RequestInsert> {
        self.before("insert_request").await;
        self.inner
            .insert_request(task, token, event, first_message, admit)
            .await
    }

    async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<axle::store::TurnReportOutcome> {
        self.before("report_turn_at").await;
        self.inner
            .report_turn_at(session, state, channel, reported_at, now)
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
        self.before("insert_autonomy_turn_reminder").await;
        self.inner
            .insert_autonomy_turn_reminder(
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
        self.before("build_claims").await;
        self.inner.build_claims(sessions, project, now).await
    }

    async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        self.before("reserve_session").await;
        self.inner.reserve_session(r).await
    }

    async fn reserve_session_steer(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("reserve_session_steer").await;
        self.inner
            .reserve_session_steer(session, now, live_since, until)
            .await
    }

    async fn clear_session_steer(&self, session: SessionId) -> StoreResult<bool> {
        self.before("clear_session_steer").await;
        self.inner.clear_session_steer(session).await
    }

    async fn cluster_lock(
        &self,
        kind: axle::store::ClusterLock,
        keys: &[String],
    ) -> StoreResult<axle::store::ClusterGuard> {
        self.before("cluster_lock").await;
        self.inner.cluster_lock(kind, keys).await
    }

    async fn clear_task_reservations(&self, task: TaskId) -> StoreResult<Vec<SessionId>> {
        self.before("clear_task_reservations").await;
        self.inner.clear_task_reservations(task).await
    }

    async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        self.before("clear_session_reservation").await;
        self.inner.clear_session_reservation(session, task).await
    }

    async fn renew_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("renew_session_reservation").await;
        self.inner
            .renew_session_reservation(session, task, now, until)
            .await
    }

    async fn wake_due_at(&self, now: OffsetDateTime) -> StoreResult<Option<OffsetDateTime>> {
        self.before("wake_due_at").await;
        self.inner.wake_due_at(now).await
    }

    async fn wake_tick_due(&self, now: OffsetDateTime) -> StoreResult<bool> {
        self.before("wake_tick_due").await;
        self.inner.wake_tick_due(now).await
    }

    async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>> {
        self.before("expire_reservations").await;
        self.inner.expire_reservations(now).await
    }

    async fn wake_candidates(
        &self,
        live_since: OffsetDateTime,
        idle_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        self.before("wake_candidates").await;
        self.inner
            .wake_candidates(live_since, idle_before, now)
            .await
    }

    async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
        self.before("list_queued").await;
        self.inner.list_queued(now).await
    }

    async fn defer_wake(&self, w: &PendingWake) -> StoreResult<bool> {
        self.before("defer_wake").await;
        self.inner.defer_wake(w).await
    }

    async fn defer_wake_keeping(
        &self,
        w: &PendingWake,
        keep: &[axle::domain::WakeTrigger],
    ) -> StoreResult<bool> {
        self.before("defer_wake_keeping").await;
        self.inner.defer_wake_keeping(w, keep).await
    }

    async fn adopt_orphaned(&self, a: &axle::store::OrphanAdoption) -> StoreResult<Vec<TaskId>> {
        self.before("adopt_orphaned").await;
        self.inner.adopt_orphaned(a).await
    }

    async fn release_stuck_turn(
        &self,
        session: SessionId,
        quiet_since: OffsetDateTime,
        own_quiet_since: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("release_stuck_turn").await;
        self.inner
            .release_stuck_turn(session, quiet_since, own_quiet_since, now)
            .await
    }

    async fn defer_wakes(&self, rows: &[PendingWake]) -> StoreResult<Vec<bool>> {
        self.before("defer_wakes").await;
        self.inner.defer_wakes(rows).await
    }

    async fn pending_wakes(&self, session: Option<SessionId>) -> StoreResult<Vec<PendingWake>> {
        self.before("pending_wakes").await;
        self.inner.pending_wakes(session).await
    }

    async fn claim_pending_wake_effects(
        &self,
        session: SessionId,
        claim: EffectClaim,
    ) -> StoreResult<Vec<PendingWakeEffect>> {
        self.before("claim_pending_wake_effects").await;
        self.inner.claim_pending_wake_effects(session, claim).await
    }

    async fn settle_pending_wake_effect(
        &self,
        settlement: &PendingWakeEffectSettlement,
    ) -> StoreResult<bool> {
        self.before("settle_pending_wake_effect").await;
        self.inner.settle_pending_wake_effect(settlement).await
    }

    async fn drop_pending_wake(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        self.before("drop_pending_wake").await;
        self.inner.drop_pending_wake(session, task).await
    }

    async fn drop_task_pending_wakes(
        &self,
        task: TaskId,
        trigger: WakeTrigger,
    ) -> StoreResult<u64> {
        self.before("drop_task_pending_wakes").await;
        self.inner.drop_task_pending_wakes(task, trigger).await
    }

    async fn task_projects(&self, id: TaskId) -> StoreResult<Vec<ProjectId>> {
        self.before("task_projects").await;
        self.inner.task_projects(id).await
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        self.before("list_tasks").await;
        self.inner.list_tasks(filter).await
    }

    async fn task_options(&self, search: &OptionSearch) -> StoreResult<Vec<TaskMatch>> {
        self.before("task_options").await;
        self.inner.task_options(search).await
    }

    async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64> {
        self.before("count_tasks").await;
        self.inner.count_tasks(filter).await
    }

    async fn ack_done_tasks(
        &self,
        ids: &[TaskId],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<TaskId>> {
        self.before("ack_done_tasks").await;
        self.inner.ack_done_tasks(ids, now).await
    }

    async fn set_needs_you_hide(
        &self,
        hide: &NeedsYouHide,
        event: Option<&TaskEvent>,
    ) -> StoreResult<()> {
        self.before("set_needs_you_hide").await;
        self.inner.set_needs_you_hide(hide, event).await
    }

    async fn clear_needs_you_hide(
        &self,
        card_key: &str,
        event: Option<&TaskEvent>,
    ) -> StoreResult<bool> {
        self.before("clear_needs_you_hide").await;
        self.inner.clear_needs_you_hide(card_key, event).await
    }

    async fn needs_you_hides(&self) -> StoreResult<Vec<NeedsYouHide>> {
        self.before("needs_you_hides").await;
        self.inner.needs_you_hides().await
    }

    async fn prune_needs_you_hides(&self, stale: &[NeedsYouHide]) -> StoreResult<u64> {
        self.before("prune_needs_you_hides").await;
        self.inner.prune_needs_you_hides(stale).await
    }

    async fn task_titles(&self, ids: &[TaskId]) -> StoreResult<Vec<(TaskId, String)>> {
        self.before("task_titles").await;
        self.inner.task_titles(ids).await
    }

    async fn append_task_event(&self, event: &TaskEvent) -> StoreResult<()> {
        self.before("append_task_event").await;
        self.maybe_fail("append_task_event")?;
        self.inner.append_task_event(event).await
    }

    async fn task_events(&self, id: TaskId) -> StoreResult<Vec<TaskEvent>> {
        self.before("task_events").await;
        self.inner.task_events(id).await
    }

    async fn task_events_page(
        &self,
        id: TaskId,
        kind: Option<TaskEventKind>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEvent>> {
        self.before("task_events_page").await;
        self.inner.task_events_page(id, kind, before, limit).await
    }

    async fn human_event_devices(&self, id: TaskId) -> StoreResult<Vec<(uuid::Uuid, String)>> {
        self.before("human_event_devices").await;
        self.inner.human_event_devices(id).await
    }

    async fn task_events_activity_page(
        &self,
        project: Option<ProjectId>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEventActivity>> {
        self.before("task_events_activity_page").await;
        self.inner
            .task_events_activity_page(project, before, limit)
            .await
    }

    async fn latest_task_events(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        self.before("latest_task_events").await;
        self.inner.latest_task_events(ids, kind).await
    }

    async fn latest_check(&self, task: TaskId, head: &str) -> StoreResult<Option<TaskEvent>> {
        self.before("latest_check").await;
        self.inner.latest_check(task, head).await
    }

    async fn task_events_of_kind(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        self.before("task_events_of_kind").await;
        self.inner.task_events_of_kind(ids, kind).await
    }

    async fn children_of(&self, parents: &[TaskId]) -> StoreResult<Vec<Task>> {
        self.before("children_of").await;
        self.inner.children_of(parents).await
    }

    async fn sweep_closed_parents(
        &self,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Vec<Transitioned>> {
        self.before("sweep_closed_parents").await;
        self.inner.sweep_closed_parents(now, unblock).await
    }

    async fn task_activity(&self, ids: &[TaskId]) -> StoreResult<Vec<TaskActivity>> {
        self.before("task_activity").await;
        self.inner.task_activity(ids).await
    }

    async fn claim_task(&self, task: TaskId, req: &ClaimRequest) -> StoreResult<ClaimAttempt> {
        self.before("claim_task").await;
        self.inner.claim_task(task, req).await
    }

    async fn claim_next_task(
        &self,
        project: ProjectId,
        req: &ClaimRequest,
    ) -> StoreResult<Option<Task>> {
        self.before("claim_next_task").await;
        self.inner.claim_next_task(project, req).await
    }

    async fn unsatisfied_blockers_of(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, axle::store::Blocker)>> {
        self.before("unsatisfied_blockers_of").await;
        self.inner.unsatisfied_blockers_of(tasks).await
    }

    async fn unsatisfied_blockers(&self, task: TaskId) -> StoreResult<Vec<axle::store::Blocker>> {
        self.before("unsatisfied_blockers").await;
        self.inner.unsatisfied_blockers(task).await
    }

    async fn claimable_tasks(
        &self,
        project: ProjectId,
        claimant: &Claimant,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Claimable> {
        self.before("claimable_tasks").await;
        self.inner
            .claimable_tasks(project, claimant, now, limit)
            .await
    }

    async fn start_backlog(&self, req: &StartRequest) -> StoreResult<Vec<Task>> {
        self.before("start_backlog").await;
        self.inner.start_backlog(req).await
    }
    async fn start_backlog_and_assign(
        &self,
        req: &StartRequest,
        assignment: &BacklogDispatchAssignment,
    ) -> StoreResult<Vec<Task>> {
        self.before("start_backlog_and_assign").await;
        self.inner.start_backlog_and_assign(req, assignment).await
    }
    async fn transition_task(&self, req: &TransitionRequest) -> StoreResult<Option<Transitioned>> {
        self.before("transition_task").await;
        self.maybe_fail("transition_task")?;
        self.inner.transition_task(req).await
    }

    async fn release_stale_holder(
        &self,
        guard: &StaleRelease,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        self.before("release_stale_holder").await;
        self.inner.release_stale_holder(guard, req).await
    }

    async fn mark_done_subtree(
        &self,
        req: &SubtreeDoneRequest,
    ) -> StoreResult<Option<SubtreeDone>> {
        self.before("mark_done_subtree").await;
        self.inner.mark_done_subtree(req).await
    }

    async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        self.before("edit_task").await;
        self.inner.edit_task(req).await
    }

    async fn revise_task_estimate(
        &self,
        req: &ReviseTaskEstimateRequest,
    ) -> StoreResult<Option<Task>> {
        self.before("revise_task_estimate").await;
        self.inner.revise_task_estimate(req).await
    }

    async fn set_task_requirements(
        &self,
        req: &RequirementsRequest,
    ) -> StoreResult<RequirementsOutcome> {
        self.before("set_task_requirements").await;
        self.inner.set_task_requirements(req).await
    }

    async fn session_held_task(&self, task: TaskId, session: SessionId) -> StoreResult<bool> {
        self.before("session_held_task").await;
        self.inner.session_held_task(task, session).await
    }

    async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<u64> {
        self.before("extend_session_leases").await;
        self.inner
            .extend_session_leases(session, now, default_ttl)
            .await
    }

    async fn shortest_live_lease(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<Option<Duration>> {
        self.before("shortest_live_lease").await;
        self.inner
            .shortest_live_lease(session, now, default_ttl)
            .await
    }

    async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        self.before("insert_message").await;
        self.maybe_fail("insert_message")?;
        self.inner.insert_message(message, token).await
    }

    async fn insert_free_pusher_note(
        &self,
        req: &PusherNoteRequest,
    ) -> StoreResult<Option<Message>> {
        self.before("insert_free_pusher_note").await;
        self.maybe_fail("insert_free_pusher_note")?;
        self.inner.insert_free_pusher_note(req).await
    }

    async fn insert_request_reply(
        &self,
        message: &Message,
        version: i64,
    ) -> StoreResult<Option<Message>> {
        self.before("insert_request_reply").await;
        self.inner.insert_request_reply(message, version).await
    }

    async fn insert_message_once(&self, message: &Message) -> StoreResult<Option<Message>> {
        self.before("insert_message_once").await;
        self.maybe_fail("insert_message_once")?;
        self.inner.insert_message_once(message).await
    }

    async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        self.before("insert_human_reply").await;
        self.inner.insert_human_reply(message, now).await
    }

    async fn settle_question(
        &self,
        message: &Message,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Message>> {
        self.before("settle_question").await;
        self.inner.settle_question(message, token, now).await
    }

    async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>> {
        self.before("get_message").await;
        self.inner.get_message(id).await
    }

    async fn inbox(
        &self,
        to: Recipient,
        filter: &InboxFilter,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<InboxItem>> {
        self.before("inbox").await;
        self.inner.inbox(to, filter, now).await
    }

    async fn ack_messages(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        self.before("ack_messages").await;
        self.inner.ack_messages(to, ids, now).await
    }

    async fn mark_read(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        self.before("mark_read").await;
        self.inner.mark_read(to, ids, now).await
    }

    async fn unread_count(
        &self,
        to: Recipient,
        importance: Option<Importance>,
    ) -> StoreResult<u64> {
        self.before("unread_count").await;
        self.inner.unread_count(to, importance).await
    }

    async fn undelivered_direct_mail(
        &self,
        to: Recipient,
        after: Option<MessageId>,
    ) -> StoreResult<Vec<Message>> {
        self.before("undelivered_direct_mail").await;
        self.inner.undelivered_direct_mail(to, after).await
    }

    async fn search_messages(
        &self,
        query: &str,
        project: Option<ProjectId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        self.before("search_messages").await;
        self.inner.search_messages(query, project, limit).await
    }

    async fn task_thread(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        self.before("task_thread").await;
        self.inner.task_thread(task).await
    }

    async fn task_thread_page(
        &self,
        task: TaskId,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        self.before("task_thread_page").await;
        self.inner.task_thread_page(task, before, limit).await
    }

    async fn latest_thread_messages(
        &self,
        ids: &[TaskId],
        kind: MessageKind,
    ) -> StoreResult<Vec<Message>> {
        self.before("latest_thread_messages").await;
        self.inner.latest_thread_messages(ids, kind).await
    }

    async fn list_messages(
        &self,
        project: Option<ProjectId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        self.before("list_messages").await;
        self.inner.list_messages(project, before, limit).await
    }

    async fn message_receipts(&self, ids: &[MessageId]) -> StoreResult<Vec<MessageReceipt>> {
        self.before("message_receipts").await;
        self.inner.message_receipts(ids).await
    }

    async fn conversation(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<ConversationItem>> {
        self.before("conversation").await;
        self.inner.conversation(agent, before, limit).await
    }

    async fn direct_chats(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<DirectChatMessage>> {
        self.before("direct_chats").await;
        self.inner.direct_chats(agent, before, limit).await
    }

    async fn human_unread_counts(&self) -> StoreResult<HumanUnread> {
        self.before("human_unread_counts").await;
        self.inner.human_unread_counts().await
    }

    async fn human_attention(
        &self,
        limit: u32,
        min: &AttentionThresholds,
    ) -> StoreResult<Vec<Message>> {
        self.before("human_attention").await;
        self.inner.human_attention(limit, min).await
    }

    async fn human_attention_split(
        &self,
        limit: u32,
        min: &AttentionThresholds,
        now: OffsetDateTime,
    ) -> StoreResult<(Vec<Message>, Vec<Message>)> {
        self.before("human_attention_split").await;
        self.inner.human_attention_split(limit, min, now).await
    }

    async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>> {
        self.before("urgent_attention_tasks").await;
        self.inner.urgent_attention_tasks().await
    }

    async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten> {
        self.before("insert_usage").await;
        self.inner.insert_usage(batch, pricer).await
    }

    async fn get_usage(&self, harness: &str, key: &str) -> StoreResult<Option<StoredUsage>> {
        self.before("get_usage").await;
        self.inner.get_usage(harness, key).await
    }

    async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        self.before("usage_summary").await;
        self.inner.usage_summary(filter, group).await
    }

    async fn usage_summary_raw(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        self.before("usage_summary_raw").await;
        self.inner.usage_summary_raw(filter, group).await
    }

    async fn rebuild_rollup(
        &self,
        domain: axle::store::rollup::RollupDomain,
        since: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<axle::store::rollup::RollupRebuilt> {
        self.before("rebuild_rollup").await;
        self.inner.rebuild_rollup(domain, since, now).await
    }

    async fn rollup_state(
        &self,
        domain: axle::store::rollup::RollupDomain,
    ) -> StoreResult<Option<axle::store::rollup::RollupState>> {
        self.before("rollup_state").await;
        self.inner.rollup_state(domain).await
    }

    async fn usage_to_reprice(
        &self,
        since: Option<OffsetDateTime>,
        unpriced_only: bool,
        after: Option<UsageId>,
        limit: u32,
    ) -> StoreResult<Vec<RepriceRow>> {
        self.before("usage_to_reprice").await;
        self.inner
            .usage_to_reprice(since, unpriced_only, after, limit)
            .await
    }

    async fn set_usage_costs(&self, costs: &[(UsageId, Option<Priced>)]) -> StoreResult<()> {
        self.before("set_usage_costs").await;
        self.inner.set_usage_costs(costs).await
    }

    // ---- autonomy ----

    async fn wake_attempts(&self, q: &AttemptQuery, limit: u32) -> StoreResult<Vec<WakeAttempt>> {
        self.before("wake_attempts").await;
        self.inner.wake_attempts(q, limit).await
    }

    async fn retained_wake_attempts(
        &self,
        task: Option<TaskId>,
        session: Option<SessionId>,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        self.before("retained_wake_attempts").await;
        self.inner
            .retained_wake_attempts(task, session, limit)
            .await
    }

    async fn project_wake_attempts(
        &self,
        project: ProjectId,
        triggers: &[WakeTrigger],
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        self.before("project_wake_attempts").await;
        self.inner
            .project_wake_attempts(project, triggers, limit)
            .await
    }

    async fn autonomy_marks(
        &self,
        task: TaskId,
        owner: AgentId,
    ) -> StoreResult<axle::store::AutonomyMarks> {
        self.before("autonomy_marks").await;
        self.inner.autonomy_marks(task, owner).await
    }

    async fn autonomy_open_tasks(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<Task>> {
        self.before("autonomy_open_tasks").await;
        self.inner.autonomy_open_tasks(project, now, limit).await
    }

    async fn autonomy_marks_many(
        &self,
        pairs: &[(TaskId, AgentId)],
    ) -> StoreResult<Vec<(TaskId, AutonomyMarks)>> {
        self.before("autonomy_marks_many").await;
        self.inner.autonomy_marks_many(pairs).await
    }

    async fn autonomy_wake_counts(
        &self,
        tasks: &[(TaskId, OffsetDateTime)],
        triggers: Option<&[WakeTrigger]>,
    ) -> StoreResult<Vec<TaskWakes>> {
        self.before("autonomy_wake_counts").await;
        self.inner.autonomy_wake_counts(tasks, triggers).await
    }

    async fn autonomy_reopened_at(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, OffsetDateTime)>> {
        self.before("autonomy_reopened_at").await;
        self.inner.autonomy_reopened_at(tasks).await
    }

    async fn autonomy_open_tasks_many(
        &self,
        projects: &[ProjectId],
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<(ProjectId, Task)>> {
        self.before("autonomy_open_tasks_many").await;
        self.inner
            .autonomy_open_tasks_many(projects, now, limit)
            .await
    }

    async fn autonomy_unblocks(&self, tasks: &[TaskId]) -> StoreResult<Vec<(TaskId, u32)>> {
        self.before("autonomy_unblocks").await;
        self.inner.autonomy_unblocks(tasks).await
    }

    async fn block_for_autonomy(
        &self,
        guard: &AutonomyBlock,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        self.before("block_for_autonomy").await;
        self.inner.block_for_autonomy(guard, req).await
    }

    async fn put_autonomy_snapshot(&self, row: &AutonomySnapshotRow) -> StoreResult<bool> {
        self.before("put_autonomy_snapshot").await;
        self.maybe_fail("put_autonomy_snapshot")?;
        self.inner.put_autonomy_snapshot(row).await
    }

    async fn autonomy_snapshot(&self) -> StoreResult<Option<AutonomySnapshotRow>> {
        self.before("autonomy_snapshot").await;
        self.inner.autonomy_snapshot().await
    }

    async fn write_leader_heartbeat(
        &self,
        holder: &str,
        beat_at: time::OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("write_leader_heartbeat").await;
        self.maybe_fail("write_leader_heartbeat")?;
        self.inner.write_leader_heartbeat(holder, beat_at).await
    }

    async fn leader_heartbeat(&self) -> StoreResult<Option<axle::store::LeaderHeartbeat>> {
        self.before("leader_heartbeat").await;
        self.inner.leader_heartbeat().await
    }

    async fn create_ui_session(&self, session: &axle::store::UiSessionRow) -> StoreResult<()> {
        self.before("create_ui_session").await;
        self.maybe_fail("create_ui_session")?;
        self.inner.create_ui_session(session).await
    }

    async fn ui_session(
        &self,
        id: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<axle::store::UiSessionRow>> {
        self.before("ui_session").await;
        self.inner.ui_session(id, now).await
    }

    async fn touch_ui_session(
        &self,
        id: &str,
        now: time::OffsetDateTime,
        stale_before: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("touch_ui_session").await;
        self.maybe_fail("touch_ui_session")?;
        self.inner.touch_ui_session(id, now, stale_before).await
    }

    async fn ui_session_realms(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<(String, String)>> {
        self.before("ui_session_realms").await;
        self.inner.ui_session_realms(now).await
    }

    async fn delete_ui_session(&self, id: &str) -> StoreResult<bool> {
        self.before("delete_ui_session").await;
        self.maybe_fail("delete_ui_session")?;
        self.inner.delete_ui_session(id).await
    }

    async fn prune_ui_sessions(&self, now: time::OffsetDateTime) -> StoreResult<u64> {
        self.before("prune_ui_sessions").await;
        self.maybe_fail("prune_ui_sessions")?;
        self.inner.prune_ui_sessions(now).await
    }

    async fn take_rate_token(
        &self,
        take: &axle::store::RateTake<'_>,
    ) -> StoreResult<axle::store::RateTaken> {
        self.before("take_rate_token").await;
        self.maybe_fail("take_rate_token")?;
        self.inner.take_rate_token(take).await
    }

    async fn create_admin_grant(
        &self,
        row: &axle::store::AdminGrantRow,
        device_hash: &str,
        user_code_hash: &str,
    ) -> StoreResult<()> {
        self.before("create_admin_grant").await;
        self.maybe_fail("create_admin_grant")?;
        self.inner
            .create_admin_grant(row, device_hash, user_code_hash)
            .await
    }

    async fn pending_admin_grant(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<axle::store::AdminGrantRow>> {
        self.before("pending_admin_grant").await;
        self.inner.pending_admin_grant(user_code_hash, now).await
    }

    async fn decide_admin_grant(
        &self,
        id: uuid::Uuid,
        approve: bool,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("decide_admin_grant").await;
        self.maybe_fail("decide_admin_grant")?;
        self.inner.decide_admin_grant(id, approve, now).await
    }

    async fn poll_admin_grant(
        &self,
        device_hash: &str,
        grant_hash: &str,
        grant_expires_at: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<axle::store::AdminGrantPolled> {
        self.before("poll_admin_grant").await;
        self.maybe_fail("poll_admin_grant")?;
        self.inner
            .poll_admin_grant(device_hash, grant_hash, grant_expires_at, now)
            .await
    }

    async fn admin_grant_purpose(
        &self,
        grant_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        self.before("admin_grant_purpose").await;
        self.inner.admin_grant_purpose(grant_hash, now).await
    }

    async fn set_github_token_expiry(
        &self,
        expiry: Option<(OffsetDateTime, &str)>,
    ) -> StoreResult<bool> {
        self.before("set_github_token_expiry").await;
        self.maybe_fail("set_github_token_expiry")?;
        self.inner.set_github_token_expiry(expiry).await
    }

    async fn session_billing(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, axle::domain::Billing)>> {
        self.before("session_billing").await;
        self.inner.session_billing(sessions).await
    }

    // ---- limits ----

    async fn record_account_limits(&self, r: &LimitReport) -> StoreResult<u32> {
        self.before("record_account_limits").await;
        self.inner.record_account_limits(r).await
    }

    async fn account_limits(&self, host: Option<&str>) -> StoreResult<Vec<AccountLimit>> {
        self.before("account_limits").await;
        self.inner.account_limits(host).await
    }

    async fn session_accounts(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, AccountKey)>> {
        self.before("session_accounts").await;
        self.inner.session_accounts(sessions).await
    }

    async fn sweep_account_limits(&self, before: OffsetDateTime) -> StoreResult<u64> {
        self.before("sweep_account_limits").await;
        self.inner.sweep_account_limits(before).await
    }

    async fn record_limit_stop(&self, r: &LimitStopReport) -> StoreResult<LimitWait> {
        self.before("record_limit_stop").await;
        self.inner.record_limit_stop(r).await
    }

    async fn limit_waits_for_session(&self, session: SessionId) -> StoreResult<Vec<LimitWait>> {
        self.before("limit_waits_for_session").await;
        self.inner.limit_waits_for_session(session).await
    }

    async fn cancel_limit_continue(
        &self,
        session: SessionId,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("cancel_limit_continue").await;
        self.inner.cancel_limit_continue(session, id, now).await
    }

    async fn due_limit_continues(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<LimitWait>> {
        self.before("due_limit_continues").await;
        self.inner.due_limit_continues(now, limit).await
    }

    async fn claim_limit_continue(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool> {
        self.before("claim_limit_continue").await;
        self.inner.claim_limit_continue(id, now).await
    }

    async fn mark_limit_continue_sent(&self, id: &str, now: OffsetDateTime) -> StoreResult<bool> {
        self.before("mark_limit_continue_sent").await;
        self.inner.mark_limit_continue_sent(id, now).await
    }

    // ---- metrics ----

    async fn record_delivery_merge(&self, w: &DeliveryMergeWrite<'_>) -> StoreResult<()> {
        self.before("record_delivery_merge").await;
        self.inner.record_delivery_merge(w).await
    }

    async fn delivery_merge_hunks(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Vec<DeliveryMergeHunkRange>> {
        self.before("delivery_merge_hunks").await;
        self.inner.delivery_merge_hunks(repo, number).await
    }

    async fn delivery_merge(&self, repo: &str, number: i64) -> StoreResult<Option<DeliveryMerge>> {
        self.before("delivery_merge").await;
        self.inner.delivery_merge(repo, number).await
    }

    async fn velocity_merges(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<VelocityMerge>> {
        self.before("velocity_merges").await;
        self.inner.velocity_merges(filter).await
    }

    async fn feature_flow(&self, filter: &DeliveryMergeFilter) -> StoreResult<Vec<FeatureFlow>> {
        self.before("feature_flow").await;
        self.inner.feature_flow(filter).await
    }

    async fn wip_spans(&self, filter: &DeliveryMergeFilter) -> StoreResult<Vec<TaskSpan>> {
        self.before("wip_spans").await;
        self.inner.wip_spans(filter).await
    }

    async fn release_cadence(&self, filter: &DeliveryMergeFilter) -> StoreResult<ReleaseCadence> {
        self.before("release_cadence").await;
        self.inner.release_cadence(filter).await
    }

    async fn merge_queue_events(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeQueueEvent>> {
        self.before("merge_queue_events").await;
        self.inner.merge_queue_events(filter).await
    }

    async fn record_merge_queue_event(&self, w: &MergeQueueEventWrite<'_>) -> StoreResult<bool> {
        self.before("record_merge_queue_event").await;
        self.inner.record_merge_queue_event(w).await
    }

    async fn delivery_merge_outcomes(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeOutcome>> {
        self.before("delivery_merge_outcomes").await;
        self.inner.delivery_merge_outcomes(filter).await
    }

    async fn delivery_merge_outcomes_by_project(
        &self,
        since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<Vec<(ProjectId, MergeOutcome)>> {
        self.before("delivery_merge_outcomes_by_project").await;
        self.inner
            .delivery_merge_outcomes_by_project(since, until)
            .await
    }

    async fn delivery_followup_days(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<axle::store::FollowupDay>> {
        self.before("delivery_followup_days").await;
        self.inner.delivery_followup_days(filter).await
    }

    async fn process_metrics(&self, filter: &ProcessMetricsFilter) -> StoreResult<ProcessMetrics> {
        self.before("process_metrics").await;
        self.inner.process_metrics(filter).await
    }

    async fn record_ready_wait(&self, w: &ReadyWaitWrite<'_>) -> StoreResult<bool> {
        self.before("record_ready_wait").await;
        self.inner.record_ready_wait(w).await
    }

    async fn task_spans(&self, task: TaskId) -> StoreResult<Vec<TaskSpan>> {
        self.before("task_spans").await;
        self.inner.task_spans(task).await
    }
    async fn backfill_task_spans(
        &self,
        limit: u32,
        now: OffsetDateTime,
    ) -> StoreResult<SpanBackfill> {
        self.before("backfill_task_spans").await;
        self.inner.backfill_task_spans(limit, now).await
    }

    async fn task_spans_page(&self, q: &SpanPage<'_>) -> StoreResult<Vec<TaskSpan>> {
        self.before("task_spans_page").await;
        self.inner.task_spans_page(q).await
    }

    async fn task_delivery_waits(&self, task: TaskId) -> StoreResult<Vec<DeliveryWait>> {
        self.before("task_delivery_waits").await;
        self.inner.task_delivery_waits(task).await
    }

    async fn delivery_wait_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<WaitSample>> {
        self.before("delivery_wait_samples").await;
        self.inner.delivery_wait_samples(filter).await
    }

    async fn push_to_deploy_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<FlowSample>> {
        self.before("push_to_deploy_samples").await;
        self.inner.push_to_deploy_samples(filter).await
    }

    async fn process_metrics_raw(
        &self,
        filter: &ProcessMetricsFilter,
    ) -> StoreResult<ProcessMetrics> {
        self.before("process_metrics_raw").await;
        self.inner.process_metrics_raw(filter).await
    }

    async fn metrics_counts(
        &self,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
    ) -> StoreResult<MetricsCounts> {
        self.before("metrics_counts").await;
        self.maybe_fail("metrics_counts")?;
        self.inner.metrics_counts(now, live_since).await
    }

    async fn db_stats(&self, table_rows: bool) -> StoreResult<DbStats> {
        self.before("db_stats").await;
        self.inner.db_stats(table_rows).await
    }

    fn observe_pool_acquire(&self, observer: AcquireObserver) {
        self.inner.observe_pool_acquire(observer);
    }

    fn forget_identity(&self) {
        self.inner.forget_identity();
    }

    async fn archive_schema(&self) -> StoreResult<archive::ArchiveSchema> {
        self.before("archive_schema").await;
        self.inner.archive_schema().await
    }

    async fn sqlite_backup_into(&self, dest: &std::path::Path) -> StoreResult<()> {
        self.before("sqlite_backup_into").await;
        self.inner.sqlite_backup_into(dest).await
    }

    async fn archive_counts(&self) -> StoreResult<std::collections::BTreeMap<String, u64>> {
        self.before("archive_counts").await;
        self.inner.archive_counts().await
    }

    async fn archive_export(&self, sink: &mut dyn archive::ArchiveSink) -> StoreResult<()> {
        self.before("archive_export").await;
        self.inner.archive_export(sink).await
    }

    async fn archive_import(
        &self,
        plan: &archive::ImportPlan,
        source: &mut dyn archive::ArchiveSource,
    ) -> StoreResult<archive::ImportOutcome> {
        self.before("archive_import").await;
        self.inner.archive_import(plan, source).await
    }

    async fn get_project_delivery(
        &self,
        project: ProjectId,
    ) -> StoreResult<Option<ProjectDelivery>> {
        self.before("get_project_delivery").await;
        self.inner.get_project_delivery(project).await
    }

    async fn list_project_delivery(&self) -> StoreResult<Vec<ProjectDelivery>> {
        self.before("list_project_delivery").await;
        self.inner.list_project_delivery().await
    }

    async fn set_project_delivery(
        &self,
        d: &ProjectDelivery,
        token: Option<TokenId>,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        self.before("set_project_delivery").await;
        self.inner.set_project_delivery(d, token, unblock).await
    }

    async fn reconcile_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        self.before("reconcile_project_delivery").await;
        self.inner
            .reconcile_project_delivery(project, now, unblock)
            .await
    }

    async fn sync_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        force: bool,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<StagesApplied>> {
        self.before("sync_project_delivery").await;
        self.inner
            .sync_project_delivery(project, now, force, unblock)
            .await
    }

    async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
        self.before("link_pr").await;
        self.inner.link_pr(req).await
    }

    async fn link_pr_and_transition(
        &self,
        link: &LinkPrRequest,
        req: &TransitionRequest,
    ) -> StoreResult<LinkedTransition> {
        self.before("link_pr_and_transition").await;
        self.inner.link_pr_and_transition(link, req).await
    }

    async fn unlink_pr(
        &self,
        task: TaskId,
        url: &str,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        self.before("unlink_pr").await;
        self.inner.unlink_pr(task, url, actor, token, now).await
    }

    async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        self.before("record_workspace").await;
        self.inner.record_workspace(w).await
    }

    async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        self.before("task_workspace").await;
        self.inner.task_workspace(task).await
    }

    async fn tasks_at_workspace(
        &self,
        project: ProjectId,
        host: &str,
        path: Option<&str>,
        branch: Option<&str>,
    ) -> StoreResult<Vec<TaskId>> {
        self.before("tasks_at_workspace").await;
        self.inner
            .tasks_at_workspace(project, host, path, branch)
            .await
    }

    async fn record_push(&self, w: &PushWrite<'_>) -> StoreResult<Vec<TaskId>> {
        self.before("record_push").await;
        self.inner.record_push(w).await
    }

    async fn task_push(&self, task: TaskId) -> StoreResult<Option<TaskPush>> {
        self.before("task_push").await;
        self.inner.task_push(task).await
    }

    async fn record_branch_hunks(
        &self,
        w: &axle::store::BranchHunksWrite<'_>,
    ) -> StoreResult<bool> {
        self.before("record_branch_hunks").await;
        self.inner.record_branch_hunks(w).await
    }

    async fn task_branch_hunks(&self, task: TaskId) -> StoreResult<Vec<axle::store::BranchHunks>> {
        self.before("task_branch_hunks").await;
        self.inner.task_branch_hunks(task).await
    }

    async fn post_finding(
        &self,
        f: &axle::store::NewProjectFinding<'_>,
    ) -> StoreResult<axle::store::PostedFinding> {
        self.before("post_finding").await;
        self.inner.post_finding(f).await
    }

    async fn list_findings(
        &self,
        filter: &axle::store::FindingFilter<'_>,
    ) -> StoreResult<Vec<axle::store::Finding>> {
        self.before("list_findings").await;
        self.inner.list_findings(filter).await
    }

    async fn create_standing_job(
        &self,
        d: &axle::store::StandingJobDraft<'_>,
    ) -> StoreResult<axle::store::StandingJobWrite> {
        self.before("create_standing_job").await;
        self.inner.create_standing_job(d).await
    }

    async fn update_standing_job(
        &self,
        d: &axle::store::StandingJobDraft<'_>,
    ) -> StoreResult<axle::store::StandingJobWrite> {
        self.before("update_standing_job").await;
        self.inner.update_standing_job(d).await
    }

    async fn list_standing_jobs(
        &self,
        project: axle::domain::ProjectId,
    ) -> StoreResult<Vec<axle::store::StandingJob>> {
        self.before("list_standing_jobs").await;
        self.inner.list_standing_jobs(project).await
    }

    async fn get_standing_job(
        &self,
        id: axle::domain::StandingJobId,
    ) -> StoreResult<Option<axle::store::StandingJob>> {
        self.before("get_standing_job").await;
        self.inner.get_standing_job(id).await
    }

    async fn set_standing_job_enabled(
        &self,
        id: axle::domain::StandingJobId,
        enabled: bool,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("set_standing_job_enabled").await;
        self.inner.set_standing_job_enabled(id, enabled, now).await
    }

    async fn list_task_standing_jobs(
        &self,
        tasks: &[axle::domain::TaskId],
    ) -> StoreResult<Vec<axle::store::TaskStandingJob>> {
        self.before("list_task_standing_jobs").await;
        self.inner.list_task_standing_jobs(tasks).await
    }

    async fn list_pinned_standing_jobs(&self) -> StoreResult<Vec<axle::store::StandingJob>> {
        self.before("list_pinned_standing_jobs").await;
        self.inner.list_pinned_standing_jobs().await
    }

    async fn list_standing_job_sources(
        &self,
        project: axle::domain::ProjectId,
    ) -> StoreResult<Vec<axle::store::StandingJobSource>> {
        self.before("list_standing_job_sources").await;
        self.inner.list_standing_job_sources(project).await
    }

    async fn set_standing_job_sources(
        &self,
        job: axle::domain::StandingJobId,
        sources: &[(String, String)],
    ) -> StoreResult<bool> {
        self.before("set_standing_job_sources").await;
        self.inner.set_standing_job_sources(job, sources).await
    }

    async fn fleet_queue_run(
        &self,
        run: &axle::store::NewRun,
    ) -> StoreResult<Result<axle::store::FleetRun, axle::store::QueueRefusal>> {
        self.before("fleet_queue_run").await;
        self.inner.fleet_queue_run(run).await
    }

    async fn fleet_queue_operator_run(
        &self,
        run: &axle::store::NewRun,
        token: TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Result<axle::store::FleetRun, axle::store::QueueRefusal>> {
        self.before("fleet_queue_operator_run").await;
        self.inner
            .fleet_queue_operator_run(run, token, request_id)
            .await
    }

    async fn fleet_claim(
        &self,
        node: axle::domain::FleetNodeId,
        offer: &axle::store::ClaimOffer,
    ) -> StoreResult<Option<axle::store::FleetRun>> {
        self.before("fleet_claim").await;
        self.inner.fleet_claim(node, offer).await
    }

    async fn fleet_heartbeat(
        &self,
        node: axle::domain::FleetNodeId,
        report: &axle::store::HeartbeatReport,
    ) -> StoreResult<Option<axle::store::HeartbeatOutcome>> {
        self.before("fleet_heartbeat").await;
        self.inner.fleet_heartbeat(node, report).await
    }

    async fn fleet_phase(
        &self,
        run: axle::domain::FleetRunId,
        epoch: i64,
        detail: Option<&str>,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("fleet_phase").await;
        self.inner.fleet_phase(run, epoch, detail, now).await
    }

    async fn fleet_append_log(
        &self,
        run: axle::domain::FleetRunId,
        epoch: i64,
        chunks: &[axle::store::LogChunk],
        cap: i64,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<axle::store::LogAppend>> {
        self.before("fleet_append_log").await;
        self.inner
            .fleet_append_log(run, epoch, chunks, cap, now)
            .await
    }

    async fn fleet_finish(
        &self,
        run: axle::domain::FleetRunId,
        epoch: i64,
        finish: &axle::store::RunFinish,
    ) -> StoreResult<Option<axle::store::FleetRun>> {
        self.before("fleet_finish").await;
        self.inner.fleet_finish(run, epoch, finish).await
    }

    async fn fleet_cancel(
        &self,
        run: axle::domain::FleetRunId,
        by: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<axle::store::FleetRun>> {
        self.before("fleet_cancel").await;
        self.inner.fleet_cancel(run, by, now).await
    }

    async fn fleet_expire(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<axle::store::ExpiredRun>> {
        self.before("fleet_expire").await;
        self.inner.fleet_expire(now).await
    }

    async fn fleet_set_outcome(
        &self,
        run: axle::domain::FleetRunId,
        outcome: axle::store::RunOutcome,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("fleet_set_outcome").await;
        self.inner.fleet_set_outcome(run, outcome, now).await
    }

    async fn fleet_nodes(&self) -> StoreResult<Vec<axle::store::FleetNode>> {
        self.before("fleet_nodes").await;
        self.inner.fleet_nodes().await
    }

    async fn fleet_node_by_token(
        &self,
        token: axle::domain::TokenId,
    ) -> StoreResult<Option<axle::store::FleetNode>> {
        self.before("fleet_node_by_token").await;
        self.inner.fleet_node_by_token(token).await
    }

    async fn fleet_set_node_status(
        &self,
        node: axle::domain::FleetNodeId,
        status: axle::store::NodeStatus,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("fleet_set_node_status").await;
        self.inner.fleet_set_node_status(node, status, now).await
    }

    async fn fleet_run(
        &self,
        run: axle::domain::FleetRunId,
    ) -> StoreResult<Option<axle::store::FleetRun>> {
        self.before("fleet_run").await;
        self.inner.fleet_run(run).await
    }

    async fn fleet_runs(
        &self,
        filter: &axle::store::RunFilter,
    ) -> StoreResult<Vec<axle::store::FleetRun>> {
        self.before("fleet_runs").await;
        self.inner.fleet_runs(filter).await
    }

    async fn fleet_run_events(
        &self,
        run: axle::domain::FleetRunId,
    ) -> StoreResult<Vec<axle::store::RunEvent>> {
        self.before("fleet_run_events").await;
        self.inner.fleet_run_events(run).await
    }

    async fn fleet_run_logs(
        &self,
        run: axle::domain::FleetRunId,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<axle::store::RunLogLine>> {
        self.before("fleet_run_logs").await;
        self.inner.fleet_run_logs(run, after_seq, limit).await
    }

    async fn fleet_run_log_tail(
        &self,
        run: axle::domain::FleetRunId,
        limit: u32,
    ) -> StoreResult<Vec<axle::store::RunLogLine>> {
        self.before("fleet_run_log_tail").await;
        self.inner.fleet_run_log_tail(run, limit).await
    }

    async fn fleet_run_by_short(
        &self,
        short: &str,
    ) -> StoreResult<Option<axle::domain::FleetRunId>> {
        self.before("fleet_run_by_short").await;
        self.inner.fleet_run_by_short(short).await
    }

    async fn fleet_credentials(&self) -> StoreResult<Vec<FleetCredentialMetadata>> {
        self.before("fleet_credentials").await;
        self.inner.fleet_credentials().await
    }

    async fn fleet_credential_bindings(
        &self,
        credential: &str,
    ) -> StoreResult<Vec<FleetCredentialBinding>> {
        self.before("fleet_credential_bindings").await;
        self.inner.fleet_credential_bindings(credential).await
    }

    async fn fleet_credential_audit(
        &self,
    ) -> StoreResult<Vec<axle::store::FleetCredentialAuditRecord>> {
        self.before("fleet_credential_audit").await;
        self.inner.fleet_credential_audit().await
    }

    async fn fleet_put_credential(
        &self,
        credential: &FleetCredentialWrite,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("fleet_put_credential").await;
        self.inner.fleet_put_credential(credential, actor, at).await
    }

    async fn fleet_bind_credential(
        &self,
        binding: &FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("fleet_bind_credential").await;
        self.inner.fleet_bind_credential(binding, actor, at).await
    }

    async fn fleet_unbind_credential(
        &self,
        binding: &FleetCredentialBinding,
        actor: &str,
        at: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("fleet_unbind_credential").await;
        self.inner.fleet_unbind_credential(binding, actor, at).await
    }

    async fn fleet_fetch_run_credential(
        &self,
        fetch: FleetCredentialFetch,
    ) -> StoreResult<Option<SealedFleetCredential>> {
        self.before("fleet_fetch_run_credential").await;
        self.inner.fleet_fetch_run_credential(fetch).await
    }

    async fn fleet_put_github_token(
        &self,
        token: &axle::store::RunGithubToken,
        epoch: i64,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("fleet_put_github_token").await;
        self.inner.fleet_put_github_token(token, epoch, now).await
    }

    async fn fleet_github_token(
        &self,
        run: axle::domain::FleetRunId,
        fresh_until: time::OffsetDateTime,
    ) -> StoreResult<Option<axle::store::RunGithubToken>> {
        self.before("fleet_github_token").await;
        self.inner.fleet_github_token(run, fresh_until).await
    }

    async fn fleet_github_tokens_to_revoke(
        &self,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<axle::store::RunGithubToken>> {
        self.before("fleet_github_tokens_to_revoke").await;
        self.inner.fleet_github_tokens_to_revoke(now).await
    }

    async fn fleet_mark_github_token_revoked(
        &self,
        id: uuid::Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("fleet_mark_github_token_revoked").await;
        self.inner.fleet_mark_github_token_revoked(id, now).await
    }

    async fn fleet_prune_logs(&self, before: time::OffsetDateTime, limit: u32) -> StoreResult<u64> {
        self.before("fleet_prune_logs").await;
        self.inner.fleet_prune_logs(before, limit).await
    }

    async fn get_finding(
        &self,
        id: axle::domain::FindingId,
    ) -> StoreResult<Option<(axle::store::Finding, Vec<axle::store::FindingEvent>)>> {
        self.before("get_finding").await;
        self.inner.get_finding(id).await
    }

    async fn set_finding_status(
        &self,
        c: &axle::store::FindingStatusChange<'_>,
    ) -> StoreResult<bool> {
        self.before("set_finding_status").await;
        self.inner.set_finding_status(c).await
    }

    async fn set_finding_embedding(
        &self,
        w: &axle::store::FindingEmbeddingWrite<'_>,
    ) -> StoreResult<bool> {
        self.before("set_finding_embedding").await;
        self.inner.set_finding_embedding(w).await
    }

    async fn list_findings_needing_embedding(
        &self,
        model: &str,
        limit: u32,
    ) -> StoreResult<Vec<axle::store::Finding>> {
        self.before("list_findings_needing_embedding").await;
        self.inner
            .list_findings_needing_embedding(model, limit)
            .await
    }

    async fn live_branch_hunks(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(ProjectId, axle::store::BranchHunks)>> {
        self.before("live_branch_hunks").await;
        self.inner.live_branch_hunks(project).await
    }

    async fn declare_paths(&self, d: &PathsDeclaration<'_>) -> StoreResult<Option<PathsDeclared>> {
        self.before("declare_paths").await;
        self.inner.declare_paths(d).await
    }

    async fn live_reservations(
        &self,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<LiveReservation>> {
        self.before("live_reservations").await;
        self.inner.live_reservations(project, now).await
    }

    async fn record_pr_paths(
        &self,
        w: &axle::store::PrPathsWrite,
    ) -> StoreResult<Option<axle::store::PrPathsRecorded>> {
        self.before("record_pr_paths").await;
        self.inner.record_pr_paths(w).await
    }

    async fn record_delegation(&self, d: &DelegationDispatch<'_>) -> StoreResult<Delegation> {
        self.before("record_delegation").await;
        self.inner.record_delegation(d).await
    }

    async fn delegation_activity(
        &self,
        a: &DelegationActivity<'_>,
    ) -> StoreResult<Option<Delegation>> {
        self.before("delegation_activity").await;
        self.inner.delegation_activity(a).await
    }

    async fn mark_delegations_lost(
        &self,
        session: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        self.before("mark_delegations_lost").await;
        self.inner.mark_delegations_lost(session, now).await
    }

    async fn list_delegations(
        &self,
        q: &DelegationQuery,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<Delegation>> {
        self.before("list_delegations").await;
        self.inner.list_delegations(q, now).await
    }

    async fn get_delegation(
        &self,
        id: DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Delegation>> {
        self.before("get_delegation").await;
        self.inner.get_delegation(id, now).await
    }

    async fn record_session_tool(
        &self,
        session: SessionId,
        tool: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("record_session_tool").await;
        self.inner.record_session_tool(session, tool, now).await
    }

    async fn session_tools(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionTool>> {
        self.before("session_tools").await;
        self.inner.session_tools(sessions).await
    }

    async fn open_delegations(&self, now: OffsetDateTime) -> StoreResult<Vec<Delegation>> {
        self.before("open_delegations").await;
        self.inner.open_delegations(now).await
    }

    async fn release_delegation(
        &self,
        id: DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Delegation>> {
        self.before("release_delegation").await;
        self.inner.release_delegation(id, now).await
    }

    async fn list_settings(&self, scope: SettingScope) -> StoreResult<Vec<StoredSetting>> {
        self.before("list_settings").await;
        self.inner.list_settings(scope).await
    }

    async fn all_settings(&self) -> StoreResult<Vec<(SettingScope, StoredSetting)>> {
        self.before("all_settings").await;
        self.inner.all_settings().await
    }

    async fn put_setting(
        &self,
        scope: SettingScope,
        key: &str,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("put_setting").await;
        self.inner.put_setting(scope, key, value, by, now).await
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
        self.before("put_setting_if").await;
        self.inner
            .put_setting_if(scope, key, expected, value, by, now)
            .await
    }

    async fn apply_settings_pack(
        &self,
        project: ProjectId,
        changes: &[PackSetting<'_>],
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("apply_settings_pack").await;
        self.inner
            .apply_settings_pack(project, changes, by, now)
            .await
    }

    async fn setting_events(
        &self,
        scope: SettingScope,
        limit: u32,
    ) -> StoreResult<Vec<SettingEvent>> {
        self.before("setting_events").await;
        self.inner.setting_events(scope, limit).await
    }

    async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        self.before("get_etag").await;
        self.inner.get_etag(key).await
    }

    async fn put_etag(&self, key: &str, etag: &str, now: OffsetDateTime) -> StoreResult<()> {
        self.before("put_etag").await;
        self.inner.put_etag(key, etag, now).await
    }

    async fn pending_pr_merge(&self, task: TaskId) -> StoreResult<Option<PendingPrMerge>> {
        self.before("pending_pr_merge").await;
        self.inner.pending_pr_merge(task).await
    }

    async fn pending_pr_merge_tasks(&self) -> StoreResult<Vec<TaskId>> {
        self.before("pending_pr_merge_tasks").await;
        self.inner.pending_pr_merge_tasks().await
    }

    async fn start_pr_merge(&self, task: TaskId, pending: &PendingPrMerge) -> StoreResult<bool> {
        self.before("start_pr_merge").await;
        self.inner.start_pr_merge(task, pending).await
    }

    async fn finish_pr_merge(
        &self,
        event: &TaskEvent,
        note: Option<&Message>,
        pending_uuid: Option<&str>,
    ) -> StoreResult<bool> {
        self.before("finish_pr_merge").await;
        self.inner.finish_pr_merge(event, note, pending_uuid).await
    }

    async fn delivery_in_flight(&self) -> StoreResult<Vec<InFlight>> {
        self.before("delivery_in_flight").await;
        self.maybe_fail("delivery_in_flight")?;
        self.inner.delivery_in_flight().await
    }

    async fn resume_late_links(
        &self,
        host: &str,
        now: OffsetDateTime,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<Task>> {
        self.before("resume_late_links").await;
        self.inner.resume_late_links(host, now, since).await
    }

    async fn delivery_settled(&self, since: OffsetDateTime) -> StoreResult<Vec<InFlight>> {
        self.before("delivery_settled").await;
        self.maybe_fail("delivery_settled")?;
        self.inner.delivery_settled(since).await
    }

    async fn followed_pr_repos(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(axle::domain::ProjectId, String)>> {
        self.before("followed_pr_repos").await;
        self.maybe_fail("followed_pr_repos")?;
        self.inner.followed_pr_repos(since).await
    }

    async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>> {
        self.before("fallback_candidates").await;
        self.inner.fallback_candidates(repo).await
    }

    async fn linked_pr_numbers(&self, repo: &str, numbers: &[i64]) -> StoreResult<Vec<i64>> {
        self.before("linked_pr_numbers").await;
        self.inner.linked_pr_numbers(repo, numbers).await
    }

    async fn update_pr_snapshot(
        &self,
        s: &PrSnapshot,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        self.before("update_pr_snapshot").await;
        self.maybe_fail("update_pr_snapshot")?;
        self.inner.update_pr_snapshot(s, now).await
    }

    async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>> {
        self.before("set_ci").await;
        self.inner.set_ci(w).await
    }

    async fn record_review(&self, w: &ReviewWrite) -> StoreResult<bool> {
        self.before("record_review").await;
        self.inner.record_review(w).await
    }

    async fn mark_review(&self, w: &ReviewMarkWrite) -> StoreResult<bool> {
        self.before("mark_review").await;
        self.inner.mark_review(w).await
    }

    async fn review_findings(&self, task: TaskId) -> StoreResult<Vec<ReviewFinding>> {
        self.before("review_findings").await;
        self.inner.review_findings(task).await
    }

    async fn reviewed_open_prs(&self) -> StoreResult<Vec<TaskPr>> {
        self.before("reviewed_open_prs").await;
        self.inner.reviewed_open_prs().await
    }

    async fn set_pr_stack_parent(&self, url: &str, task: TaskId, number: i64) -> StoreResult<bool> {
        self.before("set_pr_stack_parent").await;
        self.inner.set_pr_stack_parent(url, task, number).await
    }

    async fn set_pr_queue(&self, w: &PrQueueWrite) -> StoreResult<Option<bool>> {
        self.before("set_pr_queue").await;
        self.inner.set_pr_queue(w).await
    }

    async fn enqueue_review_job(&self, j: &NewReviewJob<'_>) -> StoreResult<ReviewJob> {
        self.before("enqueue_review_job").await;
        self.inner.enqueue_review_job(j).await
    }

    async fn review_job(&self, id: uuid::Uuid) -> StoreResult<Option<ReviewJob>> {
        self.before("review_job").await;
        self.inner.review_job(id).await
    }

    async fn claim_review_job(
        &self,
        claimer: ReviewClaimer<'_>,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<ReviewJob>> {
        self.before("claim_review_job").await;
        self.inner.claim_review_job(claimer, now, lease_for).await
    }

    async fn renew_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<bool> {
        self.before("renew_review_job").await;
        self.inner
            .renew_review_job(id, lease_token, now, lease_for)
            .await
    }

    async fn release_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("release_review_job").await;
        self.inner.release_review_job(id, lease_token, now).await
    }

    async fn finish_review_job(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: ReviewJobEnd,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("finish_review_job").await;
        self.inner
            .finish_review_job(id, lease_token, end, now)
            .await
    }

    async fn cancel_review_jobs_for_older_heads(
        &self,
        repo: &str,
        number: i64,
        current_head: &str,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        self.before("cancel_review_jobs_for_older_heads").await;
        self.inner
            .cancel_review_jobs_for_older_heads(repo, number, current_head, now)
            .await
    }

    async fn insert_review_receipt(
        &self,
        r: &NewReviewReceipt<'_>,
    ) -> StoreResult<Option<ReviewReceipt>> {
        self.before("insert_review_receipt").await;
        self.inner.insert_review_receipt(r).await
    }

    async fn list_review_receipts(
        &self,
        repo: &str,
        number: i64,
        head_sha: Option<&str>,
    ) -> StoreResult<Vec<ReviewReceipt>> {
        self.before("list_review_receipts").await;
        self.inner
            .list_review_receipts(repo, number, head_sha)
            .await
    }

    async fn prs_by_heads(&self, heads: &[(String, String)]) -> StoreResult<Vec<TaskPr>> {
        self.before("prs_by_heads").await;
        self.inner.prs_by_heads(heads).await
    }

    async fn engine_marks_of(&self, keys: &[PrKey]) -> StoreResult<Vec<EngineMark>> {
        self.before("engine_marks_of").await;
        self.inner.engine_marks_of(keys).await
    }

    async fn prs_by_branch(
        &self,
        repo: &str,
        branch: &str,
        side: BranchSide,
    ) -> StoreResult<Vec<TaskPr>> {
        self.before("prs_by_branch").await;
        self.inner.prs_by_branch(repo, branch, side).await
    }

    async fn clear_pr_stack_parent(&self, url: &str) -> StoreResult<bool> {
        self.before("clear_pr_stack_parent").await;
        self.inner.clear_pr_stack_parent(url).await
    }

    async fn claim_restack(&self, url: &str, parent_sha: &str) -> StoreResult<bool> {
        self.before("claim_restack").await;
        self.inner.claim_restack(url, parent_sha).await
    }

    async fn upsert_untracked_pr(
        &self,
        seen: &axle::store::UntrackedSeen,
    ) -> StoreResult<Option<axle::store::UntrackedPr>> {
        self.before("upsert_untracked_pr").await;
        self.inner.upsert_untracked_pr(seen).await
    }

    async fn untracked_prs(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<axle::store::UntrackedPr>> {
        self.before("untracked_prs").await;
        self.inner.untracked_prs(project).await
    }

    async fn dismiss_untracked_pr(
        &self,
        repo: &str,
        number: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("dismiss_untracked_pr").await;
        self.inner.dismiss_untracked_pr(repo, number, now).await
    }

    async fn adopt_untracked_pr(
        &self,
        req: &axle::store::AdoptRequest,
    ) -> StoreResult<Option<Task>> {
        self.before("adopt_untracked_pr").await;
        self.inner.adopt_untracked_pr(req).await
    }

    async fn set_github_health(
        &self,
        scope: &str,
        state: HealthState,
        until: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("set_github_health").await;
        self.inner.set_github_health(scope, state, until, now).await
    }

    async fn github_health(&self) -> StoreResult<Vec<GithubHealth>> {
        self.before("github_health").await;
        self.inner.github_health().await
    }

    async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>> {
        self.before("task_pr").await;
        self.inner.task_pr(task).await
    }

    async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>> {
        self.before("task_prs").await;
        self.inner.task_prs(tasks).await
    }

    async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        self.before("task_stages").await;
        self.inner.task_stages(task).await
    }

    async fn record_notice_wake(
        &self,
        key: &NoticeKey,
        woke: NoticeWoke,
        reason: &str,
    ) -> StoreResult<bool> {
        self.before("record_notice_wake").await;
        self.inner.record_notice_wake(key, woke, reason).await
    }

    async fn task_notices(&self, task: TaskId) -> StoreResult<Vec<DependencyNotice>> {
        self.before("task_notices").await;
        self.inner.task_notices(task).await
    }

    async fn recent_notices(&self, limit: u32) -> StoreResult<Vec<DependencyNotice>> {
        self.before("recent_notices").await;
        self.inner.recent_notices(limit).await
    }

    async fn subtask_releases(
        &self,
        parents: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, TaskStageRow)>> {
        self.before("subtask_releases").await;
        self.inner.subtask_releases(parents).await
    }

    async fn complete_task(&self, req: &CompleteRequest) -> StoreResult<Option<Completed>> {
        self.before("complete_task").await;
        self.maybe_fail("complete_task")?;
        self.inner.complete_task(req).await
    }

    async fn released_stranded(&self) -> StoreResult<Vec<(Task, bool)>> {
        self.before("released_stranded").await;
        self.maybe_fail("released_stranded")?;
        self.inner.released_stranded().await
    }

    async fn advance_stage(&self, m: &StageMove) -> StoreResult<Option<StageMoved>> {
        self.before("advance_stage").await;
        self.maybe_fail("advance_stage")?;
        self.inner.advance_stage(m).await
    }

    async fn mark_delivered(
        &self,
        task: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<Transitioned>> {
        self.before("mark_delivered").await;
        self.inner
            .mark_delivered(task, actor, token, now, unblock)
            .await
    }

    async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert> {
        self.before("insert_signal").await;
        self.maybe_fail("insert_signal")?;
        self.inner.insert_signal(s).await
    }

    async fn record_version(&self, v: &DeliveryVersion) -> StoreResult<bool> {
        self.before("record_version").await;
        self.maybe_fail("record_version")?;
        self.inner.record_version(v).await
    }

    async fn get_version(
        &self,
        project: ProjectId,
        version: &str,
    ) -> StoreResult<Option<DeliveryVersion>> {
        self.before("get_version").await;
        self.inner.get_version(project, version).await
    }

    async fn latest_versions(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliveryVersion>> {
        self.before("latest_versions").await;
        self.inner.latest_versions(project, limit).await
    }

    async fn tasks_by_merge_sha(
        &self,
        project: ProjectId,
        sha_prefix: &str,
    ) -> StoreResult<Vec<TaskId>> {
        self.before("tasks_by_merge_sha").await;
        self.inner.tasks_by_merge_sha(project, sha_prefix).await
    }

    async fn task_by_short_id(
        &self,
        project: ProjectId,
        short: &str,
    ) -> StoreResult<Option<TaskId>> {
        self.before("task_by_short_id").await;
        self.inner.task_by_short_id(project, short).await
    }

    async fn recent_signals(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliverySignal>> {
        self.before("recent_signals").await;
        self.inner.recent_signals(project, limit).await
    }

    async fn claim_signal(
        &self,
        s: &DeliverySignal,
        token: uuid::Uuid,
        lease_until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<SignalClaim> {
        self.before("claim_signal").await;
        self.inner.claim_signal(s, token, lease_until, now).await
    }

    async fn tasks_moved_by(&self, signal: uuid::Uuid) -> StoreResult<Vec<TaskId>> {
        self.before("tasks_moved_by").await;
        self.inner.tasks_moved_by(signal).await
    }

    async fn append_signal_note(
        &self,
        event: &TaskEvent,
        signal: uuid::Uuid,
        token: uuid::Uuid,
    ) -> StoreResult<bool> {
        self.before("append_signal_note").await;
        self.inner.append_signal_note(event, signal, token).await
    }

    async fn abandon_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("abandon_signal").await;
        self.inner.abandon_signal(id, token, now).await
    }

    async fn settle_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        outcome: SignalOutcome,
        matched: u32,
    ) -> StoreResult<bool> {
        self.before("settle_signal").await;
        self.maybe_fail("settle_signal")?;
        self.inner.settle_signal(id, token, outcome, matched).await
    }

    async fn signal_seen(&self, project: ProjectId, delivery_id: &str) -> StoreResult<bool> {
        self.before("signal_seen").await;
        self.inner.signal_seen(project, delivery_id).await
    }

    async fn put_hook(&self, h: &DeliveryHook) -> StoreResult<()> {
        self.before("put_hook").await;
        self.inner.put_hook(h).await
    }

    async fn delete_hook(&self, project: ProjectId) -> StoreResult<bool> {
        self.before("delete_hook").await;
        self.inner.delete_hook(project).await
    }

    async fn hook_by_id(&self, hook_id: &str) -> StoreResult<Option<DeliveryHook>> {
        self.before("hook_by_id").await;
        self.inner.hook_by_id(hook_id).await
    }

    async fn hook_for_project(&self, project: ProjectId) -> StoreResult<Option<DeliveryHook>> {
        self.before("hook_for_project").await;
        self.inner.hook_for_project(project).await
    }

    // ---- session handoff ----

    async fn create_handoff(&self, h: &NewHandoff) -> StoreResult<Option<Handoff>> {
        self.before("create_handoff").await;
        self.inner.create_handoff(h).await
    }

    async fn handoffs_of_sessions(&self, sessions: &[SessionId]) -> StoreResult<Vec<Handoff>> {
        self.before("handoffs_of_sessions").await;
        self.inner.handoffs_of_sessions(sessions).await
    }

    async fn live_handoff(&self, session: SessionId) -> StoreResult<Option<Handoff>> {
        self.before("live_handoff").await;
        self.inner.live_handoff(session).await
    }

    async fn get_handoff(&self, id: HandoffId) -> StoreResult<Option<Handoff>> {
        self.before("get_handoff").await;
        self.inner.get_handoff(id).await
    }

    async fn transition_handoff(
        &self,
        id: HandoffId,
        from: &[HandoffState],
        c: &HandoffChange<'_>,
    ) -> StoreResult<Option<Handoff>> {
        self.before("transition_handoff").await;
        self.inner.transition_handoff(id, from, c).await
    }

    async fn list_handoffs(&self, q: &HandoffQuery) -> StoreResult<Vec<Handoff>> {
        self.before("list_handoffs").await;
        self.inner.list_handoffs(q).await
    }

    async fn due_handoffs(
        &self,
        composing_before: OffsetDateTime,
        resetting_before: OffsetDateTime,
    ) -> StoreResult<Vec<Handoff>> {
        self.before("due_handoffs").await;
        self.inner
            .due_handoffs(composing_before, resetting_before)
            .await
    }

    async fn handoff_tick_due(&self, consumed_since: OffsetDateTime) -> StoreResult<bool> {
        self.before("handoff_tick_due").await;
        self.inner.handoff_tick_due(consumed_since).await
    }

    async fn record_runtime(&self, r: &RuntimeReport<'_>) -> StoreResult<()> {
        self.before("record_runtime").await;
        self.inner.record_runtime(r).await
    }

    async fn session_runtime(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionRuntime>> {
        self.before("session_runtime").await;
        self.inner.session_runtime(sessions).await
    }

    async fn rekey_match(&self, m: &RekeyMatch<'_>) -> StoreResult<Option<Handoff>> {
        self.before("rekey_match").await;
        self.inner.rekey_match(m).await
    }

    async fn rekey_session(
        &self,
        from: SessionId,
        to: SessionId,
        handoff: HandoffId,
        trigger: HandoffTrigger,
        now: OffsetDateTime,
    ) -> StoreResult<Option<RekeyOutcome>> {
        self.before("rekey_session").await;
        self.inner
            .rekey_session(from, to, handoff, trigger, now)
            .await
    }

    async fn retarget_handoff(
        &self,
        id: HandoffId,
        from: SessionId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Handoff>> {
        self.before("retarget_handoff").await;
        self.inner.retarget_handoff(id, from, to, now).await
    }

    async fn consume_handoff(
        &self,
        id: HandoffId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Handoff>> {
        self.before("consume_handoff").await;
        self.inner.consume_handoff(id, to, now).await
    }

    async fn enqueue_engine_work(&self, w: &NewEngineWork<'_>) -> StoreResult<EngineWork> {
        self.before("enqueue_engine_work").await;
        self.inner.enqueue_engine_work(w).await
    }

    async fn claim_engine_work(
        &self,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<EngineWork>> {
        self.before("claim_engine_work").await;
        self.inner.claim_engine_work(now, lease_for).await
    }

    async fn finish_engine_work(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: WorkEnd<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("finish_engine_work").await;
        self.maybe_fail("finish_engine_work")?;
        self.inner
            .finish_engine_work(id, lease_token, end, now)
            .await
    }

    async fn engine_work(&self, key: &PrKey) -> StoreResult<Option<EngineWork>> {
        self.before("engine_work").await;
        self.inner.engine_work(key).await
    }

    async fn next_engine_work_due(&self) -> StoreResult<Option<OffsetDateTime>> {
        self.before("next_engine_work_due").await;
        self.inner.next_engine_work_due().await
    }

    async fn upsert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
        self.before("upsert_pr_snapshot").await;
        self.inner.upsert_pr_snapshot(s).await
    }

    async fn insert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
        self.before("insert_pr_snapshot").await;
        self.inner.insert_pr_snapshot(s).await
    }

    async fn replace_pr_snapshot(
        &self,
        s: &SnapshotWrite<'_>,
        expected_revision: i64,
    ) -> StoreResult<bool> {
        self.before("replace_pr_snapshot").await;
        self.inner.replace_pr_snapshot(s, expected_revision).await
    }

    async fn write_pr_snapshot_merge(
        &self,
        s: &SnapshotWrite<'_>,
        expected_revision: Option<i64>,
        merge: Option<&DeliveryMergeWrite<'_>>,
    ) -> StoreResult<bool> {
        self.before("write_pr_snapshot_merge").await;
        self.maybe_fail("write_pr_snapshot_merge")?;
        self.inner
            .write_pr_snapshot_merge(s, expected_revision, merge)
            .await
    }

    async fn record_patch_drift(
        &self,
        rows: &[axle::store::PatchDriftWrite<'_>],
    ) -> StoreResult<()> {
        self.before("record_patch_drift").await;
        self.inner.record_patch_drift(rows).await
    }

    async fn patch_drift(&self, since: time::Date) -> StoreResult<Vec<axle::store::PatchDriftRow>> {
        self.before("patch_drift").await;
        self.inner.patch_drift(since).await
    }

    async fn prune_patch_drift(&self, before: time::Date) -> StoreResult<u64> {
        self.before("prune_patch_drift").await;
        self.inner.prune_patch_drift(before).await
    }

    async fn pr_snapshot(&self, key: &PrKey) -> StoreResult<Option<StoredSnapshot>> {
        self.before("pr_snapshot").await;
        self.inner.pr_snapshot(key).await
    }

    async fn pr_snapshots(&self, keys: &[PrKey]) -> StoreResult<Vec<StoredSnapshot>> {
        self.before("pr_snapshots").await;
        self.inner.pr_snapshots(keys).await
    }

    async fn repo_pr_snapshots(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<StoredSnapshot>> {
        self.before("repo_pr_snapshots").await;
        self.inner.repo_pr_snapshots(forge, host, repo_path).await
    }

    async fn mark_pr_gone(&self, key: &PrKey, at: time::OffsetDateTime) -> StoreResult<()> {
        self.before("mark_pr_gone").await;
        self.inner.mark_pr_gone(key, at).await
    }

    async fn clear_found_prs(&self, forge: &str, host: &str, repo_path: &str) -> StoreResult<u64> {
        self.before("clear_found_prs").await;
        self.inner.clear_found_prs(forge, host, repo_path).await
    }

    async fn repo_prs_gone(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<(i64, time::OffsetDateTime)>> {
        self.before("repo_prs_gone").await;
        self.inner.repo_prs_gone(forge, host, repo_path).await
    }

    async fn open_snapshots_by_branch(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
        branch: &str,
        side: BranchSide,
    ) -> StoreResult<Vec<StoredSnapshot>> {
        self.before("open_snapshots_by_branch").await;
        self.inner
            .open_snapshots_by_branch(forge, host, repo_path, branch, side)
            .await
    }

    async fn prune_engine_log(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<EnginePruned> {
        self.before("prune_engine_log").await;
        self.inner.prune_engine_log(before, batch).await
    }

    async fn record_engine_action(&self, w: &EngineActionWrite<'_>) -> StoreResult<EngineAction> {
        self.before("record_engine_action").await;
        self.inner.record_engine_action(w).await
    }

    async fn engine_action_done(&self, idempotency_key: &str) -> StoreResult<bool> {
        self.before("engine_action_done").await;
        self.inner.engine_action_done(idempotency_key).await
    }

    async fn list_engine_actions(&self, f: &EngineActionFilter) -> StoreResult<Vec<EngineAction>> {
        self.before("list_engine_actions").await;
        self.inner.list_engine_actions(f).await
    }

    async fn engine_dequeue_removal_counts_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<EngineDequeueReasonCount>> {
        self.before("engine_dequeue_removal_counts_since").await;
        self.inner.engine_dequeue_removal_counts_since(since).await
    }

    async fn repeated_dequeues_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<RepeatedDequeue>> {
        self.before("repeated_dequeues_since").await;
        self.inner.repeated_dequeues_since(since).await
    }

    async fn latest_engine_actions_for_task(
        &self,
        task: uuid::Uuid,
    ) -> StoreResult<Vec<EngineAction>> {
        self.before("latest_engine_actions_for_task").await;
        self.inner.latest_engine_actions_for_task(task).await
    }

    async fn put_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool> {
        self.before("put_engine_mark").await;
        self.inner.put_engine_mark(m).await
    }

    async fn put_engine_mark_and_enqueue(
        &self,
        marks: &[EngineMarkWrite<'_>],
        w: &NewEngineWork<'_>,
    ) -> StoreResult<()> {
        self.before("put_engine_mark_and_enqueue").await;
        self.maybe_fail("put_engine_mark_and_enqueue")?;
        self.inner.put_engine_mark_and_enqueue(marks, w).await
    }

    async fn put_engine_mark_capped(
        &self,
        m: &EngineMarkWrite<'_>,
        rules: &[&str],
        cap: i64,
    ) -> StoreResult<bool> {
        self.before("put_engine_mark_capped").await;
        self.inner.put_engine_mark_capped(m, rules, cap).await
    }

    async fn update_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool> {
        self.before("update_engine_mark").await;
        self.inner.update_engine_mark(m).await
    }

    async fn merge_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<()> {
        self.before("merge_engine_mark").await;
        self.inner.merge_engine_mark(m).await
    }

    async fn engine_marks(&self, key: &PrKey) -> StoreResult<Vec<EngineMark>> {
        self.before("engine_marks").await;
        self.inner.engine_marks(key).await
    }

    async fn latest_engine_actions_of_rule(
        &self,
        rule: &str,
        keys: &[PrKey],
    ) -> StoreResult<Vec<EngineAction>> {
        self.before("latest_engine_actions_of_rule").await;
        self.inner.latest_engine_actions_of_rule(rule, keys).await
    }

    async fn engine_marks_of_rule(
        &self,
        rule: &str,
        keys: &[PrKey],
    ) -> StoreResult<Vec<EngineMark>> {
        self.before("engine_marks_of_rule").await;
        self.inner.engine_marks_of_rule(rule, keys).await
    }

    async fn live_task_marks(
        &self,
        rule: &str,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<EngineMark>> {
        self.before("live_task_marks").await;
        self.inner
            .live_task_marks(rule, forge, host, repo_path)
            .await
    }

    async fn ended_followup_prs(&self) -> StoreResult<Vec<(TaskId, PrKey)>> {
        self.before("ended_followup_prs").await;
        self.inner.ended_followup_prs().await
    }

    async fn claim_engine_send(&self, c: &EngineSendClaim<'_>) -> StoreResult<SendClaim> {
        self.before("claim_engine_send").await;
        self.inner.claim_engine_send(c).await
    }

    async fn finish_engine_send(&self, f: &EngineSendFinish<'_>) -> StoreResult<bool> {
        self.before("finish_engine_send").await;
        self.inner.finish_engine_send(f).await
    }

    async fn seed_engine_send(&self, s: &EngineSendSeed<'_>) -> StoreResult<bool> {
        self.before("seed_engine_send").await;
        self.inner.seed_engine_send(s).await
    }

    async fn engine_send(&self, send_key: &str) -> StoreResult<Option<EngineSend>> {
        self.before("engine_send").await;
        self.inner.engine_send(send_key).await
    }

    async fn upsert_shadow_diff(&self, d: &ShadowDiffWrite<'_>) -> StoreResult<ShadowDiff> {
        self.before("upsert_shadow_diff").await;
        self.inner.upsert_shadow_diff(d).await
    }

    async fn list_shadow_diffs(&self, f: &ShadowDiffFilter) -> StoreResult<Vec<ShadowDiff>> {
        self.before("list_shadow_diffs").await;
        self.inner.list_shadow_diffs(f).await
    }

    async fn record_engine_observation(&self, o: &NewEngineObservation<'_>) -> StoreResult<()> {
        self.before("record_engine_observation").await;
        self.maybe_fail("record_engine_observation")?;
        self.inner.record_engine_observation(o).await
    }

    async fn finish_engine_work_logged(
        &self,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
        end: WorkEnd<'_>,
        now: OffsetDateTime,
        log: &NewEngineObservation<'_>,
    ) -> StoreResult<bool> {
        self.before("finish_engine_work_logged").await;
        self.maybe_fail("finish_engine_work_logged")?;
        self.inner
            .finish_engine_work_logged(id, lease_token, end, now, log)
            .await
    }

    async fn latest_engine_observations(&self) -> StoreResult<Vec<EngineObservation>> {
        self.before("latest_engine_observations").await;
        self.maybe_fail("latest_engine_observations")?;
        self.inner.latest_engine_observations().await
    }

    async fn record_engine_pass(&self, pass: &EnginePass) -> StoreResult<()> {
        self.before("record_engine_pass").await;
        self.maybe_fail("record_engine_pass")?;
        self.inner.record_engine_pass(pass).await
    }

    async fn last_engine_pass(&self) -> StoreResult<Option<EnginePass>> {
        self.before("last_engine_pass").await;
        self.maybe_fail("last_engine_pass")?;
        self.inner.last_engine_pass().await
    }

    async fn engine_observation_tally(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<ObservationTally>> {
        self.before("engine_observation_tally").await;
        self.maybe_fail("engine_observation_tally")?;
        self.inner.engine_observation_tally(since).await
    }

    async fn list_engine_work(&self, limit: u32) -> StoreResult<Vec<EngineWork>> {
        self.before("list_engine_work").await;
        self.maybe_fail("list_engine_work")?;
        self.inner.list_engine_work(limit).await
    }

    async fn engine_snapshot_counts(&self) -> StoreResult<Vec<RepoSnapshotCount>> {
        self.before("engine_snapshot_counts").await;
        self.maybe_fail("engine_snapshot_counts")?;
        self.inner.engine_snapshot_counts().await
    }

    async fn put_forge_credential(
        &self,
        c: &NewForgeCredential<'_>,
    ) -> StoreResult<ForgeCredentialInfo> {
        self.before("put_forge_credential").await;
        self.inner.put_forge_credential(c).await
    }

    async fn forge_credential_sealed(
        &self,
        forge: &str,
        host: &str,
        kind: ForgeCredentialKind,
        purpose: CredentialPurpose,
    ) -> StoreResult<Option<SealedForgeCredential>> {
        self.before("forge_credential_sealed").await;
        self.inner
            .forge_credential_sealed(forge, host, kind, purpose)
            .await
    }

    async fn list_forge_credentials(&self) -> StoreResult<Vec<ForgeCredentialInfo>> {
        self.before("list_forge_credentials").await;
        self.inner.list_forge_credentials().await
    }

    async fn set_forge_credential_status(
        &self,
        id: uuid::Uuid,
        status: ForgeCredentialStatus,
        reason: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("set_forge_credential_status").await;
        self.inner
            .set_forge_credential_status(id, status, reason, now)
            .await
    }

    async fn touch_forge_credential(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<()> {
        self.before("touch_forge_credential").await;
        self.inner.touch_forge_credential(id, now).await
    }

    async fn upsert_forge_account(&self, a: &ForgeAccountWrite<'_>) -> StoreResult<ForgeAccount> {
        self.before("upsert_forge_account").await;
        self.inner.upsert_forge_account(a).await
    }

    async fn list_forge_accounts(&self, forge: &str, host: &str) -> StoreResult<Vec<ForgeAccount>> {
        self.before("list_forge_accounts").await;
        self.inner.list_forge_accounts(forge, host).await
    }

    async fn set_forge_account_status(
        &self,
        forge: &str,
        host: &str,
        external_id: &str,
        status: AccountStatus,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("set_forge_account_status").await;
        self.inner
            .set_forge_account_status(forge, host, external_id, status, now)
            .await
    }

    async fn claim_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("claim_webhook_delivery").await;
        self.inner
            .claim_webhook_delivery(forge, host, delivery_id, now)
            .await
    }

    async fn finish_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("finish_webhook_delivery").await;
        self.inner
            .finish_webhook_delivery(forge, host, delivery_id, now)
            .await
    }

    async fn enqueue_webhook_delivery(&self, w: &WebhookEnqueue<'_>) -> StoreResult<bool> {
        self.before("enqueue_webhook_delivery").await;
        self.maybe_fail("enqueue_webhook_delivery")?;
        self.inner.enqueue_webhook_delivery(w).await
    }

    async fn claim_webhook_deliveries(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<QueuedWebhook>> {
        self.before("claim_webhook_deliveries").await;
        self.inner.claim_webhook_deliveries(now, limit).await
    }

    async fn renew_webhook_delivery(
        &self,
        forge: &str,
        host: &str,
        delivery_id: &str,
        attempts: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("renew_webhook_delivery").await;
        self.maybe_fail("renew_webhook_delivery")?;
        self.inner
            .renew_webhook_delivery(forge, host, delivery_id, attempts, now)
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
        self.before("settle_webhook_delivery").await;
        self.inner
            .settle_webhook_delivery(forge, host, delivery_id, attempts, settle, now)
            .await
    }

    async fn record_webhook(&self, r: &WebhookRecord<'_>) -> StoreResult<()> {
        self.before("record_webhook").await;
        self.inner.record_webhook(r).await
    }

    async fn add_webhook_health(&self, rows: &[WebhookHealthRow]) -> StoreResult<()> {
        self.before("add_webhook_health").await;
        self.maybe_fail("add_webhook_health")?;
        self.inner.add_webhook_health(rows).await
    }

    async fn webhook_health(
        &self,
        forge: &str,
        since: time::Date,
    ) -> StoreResult<Vec<WebhookHealthRow>> {
        self.before("webhook_health").await;
        self.inner.webhook_health(forge, since).await
    }

    async fn prune_webhook_log(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64> {
        self.before("prune_webhook_log").await;
        self.inner.prune_webhook_log(before, batch).await
    }

    async fn put_config_snapshot(&self, x: &ConfigSnapshotWrite) -> StoreResult<ConfigSnapshot> {
        self.before("put_config_snapshot").await;
        self.inner.put_config_snapshot(x).await
    }
    async fn put_config_blob(&self, x: &ConfigBlobWrite) -> StoreResult<()> {
        self.before("put_config_blob").await;
        self.inner.put_config_blob(x).await
    }
    async fn apply_config_snapshot(
        &self,
        snapshot: &ConfigSnapshotWrite,
        replaces: Option<uuid::Uuid>,
        supersede: Option<&str>,
        changes: &[PendingChangeWrite],
        fence: Option<&str>,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        self.before("apply_config_snapshot").await;
        self.inner
            .apply_config_snapshot(snapshot, replaces, supersede, changes, fence)
            .await
    }
    async fn live_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        self.before("live_config_snapshots").await;
        self.inner.live_config_snapshots().await
    }
    async fn open_pending_changes(&self) -> StoreResult<Vec<PendingChange>> {
        self.before("open_pending_changes").await;
        self.inner.open_pending_changes().await
    }
    async fn approve_pending_change(
        &self,
        id: uuid::Uuid,
        actor: &str,
        snapshot: &ConfigSnapshotWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<bool> {
        self.before("approve_pending_change").await;
        self.inner
            .approve_pending_change(id, actor, snapshot, replaces)
            .await
    }
    async fn refused_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        self.before("refused_config_snapshots").await;
        self.inner.refused_config_snapshots().await
    }
    async fn put_snapshot_file(&self, x: &SnapshotFileWrite) -> StoreResult<()> {
        self.before("put_snapshot_file").await;
        self.inner.put_snapshot_file(x).await
    }
    async fn create_pending_change(&self, x: &PendingChangeWrite) -> StoreResult<PendingChange> {
        self.before("create_pending_change").await;
        self.inner.create_pending_change(x).await
    }
    async fn replace_pending_change(
        &self,
        x: &PendingChangeWrite,
        replace: &PendingChangeReplace,
    ) -> StoreResult<Option<PendingChange>> {
        self.before("replace_pending_change").await;
        self.inner.replace_pending_change(x, replace).await
    }

    async fn find_pending_change(
        &self,
        kind: &str,
        subject: &str,
    ) -> StoreResult<Option<PendingChange>> {
        self.before("find_pending_change").await;
        self.inner.find_pending_change(kind, subject).await
    }
    async fn decide_pending_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
    ) -> StoreResult<PendingChange> {
        self.before("decide_pending_change").await;
        self.inner
            .decide_pending_change(id, state, actor, now)
            .await
    }
    async fn approve_extension_config_change(
        &self,
        review: &ExtensionConfigReviewWrite,
        replaces: uuid::Uuid,
    ) -> StoreResult<()> {
        self.before("approve_extension_config_change").await;
        self.inner
            .approve_extension_config_change(review, replaces)
            .await
    }
    async fn approve_registry_config_change(
        &self,
        review: &RegistryConfigReviewWrite,
    ) -> StoreResult<()> {
        self.before("approve_registry_config_change").await;
        self.inner.approve_registry_config_change(review).await
    }
    async fn put_extension_registry(
        &self,
        x: &ExtensionRegistryWrite,
    ) -> StoreResult<ExtensionRegistry> {
        self.before("put_extension_registry").await;
        self.inner.put_extension_registry(x).await
    }
    async fn list_extension_registries(&self) -> StoreResult<Vec<ExtensionRegistry>> {
        self.before("list_extension_registries").await;
        self.inner.list_extension_registries().await
    }
    async fn registry_entry_read(
        &self,
        source_id: uuid::Uuid,
        name: &str,
        version: &str,
        checksum: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        self.before("registry_entry_read").await;
        self.inner
            .registry_entry_read(source_id, name, version, checksum)
            .await
    }
    async fn latest_config_snapshot(
        &self,
        source_id: uuid::Uuid,
        commit_sha: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        self.before("latest_config_snapshot").await;
        self.inner
            .latest_config_snapshot(source_id, commit_sha)
            .await
    }
    async fn publish_registry_read(
        &self,
        read: &RegistryReadWrite,
    ) -> StoreResult<RegistryReadOutcome> {
        self.before("publish_registry_read").await;
        self.maybe_fail("publish_registry_read")?;
        self.inner.publish_registry_read(read).await
    }
    async fn update_extension_registry(
        &self,
        id: uuid::Uuid,
        commit_sha: Option<&str>,
        state: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<ExtensionRegistry>> {
        self.before("update_extension_registry").await;
        self.inner
            .update_extension_registry(id, commit_sha, state, now)
            .await
    }
    async fn put_config_binding(&self, x: &ConfigBindingWrite) -> StoreResult<ConfigBinding> {
        self.before("put_config_binding").await;
        self.inner.put_config_binding(x).await
    }
    async fn get_config_binding(&self) -> StoreResult<Option<ConfigBinding>> {
        self.before("get_config_binding").await;
        self.inner.get_config_binding().await
    }
    async fn queue_config_sync(
        &self,
        repo: &str,
        branch: &str,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("queue_config_sync").await;
        self.inner
            .queue_config_sync(repo, branch, commit, now)
            .await
    }
    async fn claim_config_sync(
        &self,
        token: &str,
        until: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Option<ConfigBinding>> {
        self.before("claim_config_sync").await;
        self.inner.claim_config_sync(token, until, now).await
    }
    async fn finish_config_sync(
        &self,
        token: &str,
        seen: Option<&str>,
        synced: Option<&str>,
        error: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("finish_config_sync").await;
        self.inner
            .finish_config_sync(token, seen, synced, error, now)
            .await
    }
    async fn queue_project_config_sync(
        &self,
        project: ProjectId,
        commit: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("queue_project_config_sync").await;
        self.inner
            .queue_project_config_sync(project, commit, now)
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
        self.before("claim_project_config_syncs").await;
        self.inner
            .claim_project_config_syncs(projects, limit, stale_before, until, now)
            .await
    }
    async fn finish_project_config_sync(
        &self,
        finish: &ProjectConfigSyncFinish,
    ) -> StoreResult<bool> {
        self.before("finish_project_config_sync").await;
        self.inner.finish_project_config_sync(finish).await
    }
    async fn project_config_sync_error(&self, project: ProjectId) -> StoreResult<Option<String>> {
        self.inner.project_config_sync_error(project).await
    }
    async fn record_source_poll(&self, poll: &SourcePollWrite) -> StoreResult<bool> {
        self.before("record_source_poll").await;
        self.inner.record_source_poll(poll).await
    }
    async fn decide_source_change(
        &self,
        id: uuid::Uuid,
        state: &str,
        actor: &str,
        now: OffsetDateTime,
        apply: Option<&SourceMove>,
    ) -> StoreResult<bool> {
        self.before("decide_source_change").await;
        self.inner
            .decide_source_change(id, state, actor, now, apply)
            .await
    }
    async fn put_source(&self, x: &AgentSourceWrite) -> StoreResult<AgentSource> {
        self.before("put_source").await;
        self.inner.put_source(x).await
    }
    async fn put_source_guarded(
        &self,
        x: &AgentSourceWrite,
        expect_rev: &str,
        expect_policy: &str,
    ) -> StoreResult<AgentSource> {
        self.before("put_source_guarded").await;
        self.inner
            .put_source_guarded(x, expect_rev, expect_policy)
            .await
    }
    async fn list_sources(&self) -> StoreResult<Vec<AgentSource>> {
        self.before("list_sources").await;
        self.inner.list_sources().await
    }
    async fn set_source_facts(
        &self,
        id: uuid::Uuid,
        license: Option<&str>,
        behind: Option<(i64, &str)>,
    ) -> StoreResult<()> {
        self.before("set_source_facts").await;
        self.inner.set_source_facts(id, license, behind).await
    }
    async fn remove_source(&self, id: uuid::Uuid) -> StoreResult<()> {
        self.before("remove_source").await;
        self.inner.remove_source(id).await
    }
    async fn set_source_auto_install(&self, id: uuid::Uuid, on: bool) -> StoreResult<bool> {
        self.before("set_source_auto_install").await;
        self.inner.set_source_auto_install(id, on).await
    }
    async fn set_source_applies_to(
        &self,
        id: uuid::Uuid,
        applies_to: &serde_json::Value,
    ) -> StoreResult<bool> {
        self.before("set_source_applies_to").await;
        self.inner.set_source_applies_to(id, applies_to).await
    }
    async fn set_source_disable(
        &self,
        project: uuid::Uuid,
        kind: &str,
        target: &str,
        disabled: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        self.before("set_source_disable").await;
        self.inner
            .set_source_disable(project, kind, target, disabled, now)
            .await
    }
    async fn source_disables(&self, project: uuid::Uuid) -> StoreResult<Vec<SourceDisable>> {
        self.before("source_disables").await;
        self.inner.source_disables(project).await
    }
    async fn replace_plugin_installs(&self, report: &PluginInstallReport) -> StoreResult<()> {
        self.before("replace_plugin_installs").await;
        self.inner.replace_plugin_installs(report).await
    }
    async fn list_plugin_installs(&self) -> StoreResult<Vec<PluginInstall>> {
        self.before("list_plugin_installs").await;
        self.inner.list_plugin_installs().await
    }
    async fn put_plugin_answer(&self, answer: &PluginAnswer) -> StoreResult<()> {
        self.before("put_plugin_answer").await;
        self.inner.put_plugin_answer(answer).await
    }
    async fn plugin_answers(&self, host: &str, harness: &str) -> StoreResult<Vec<PluginAnswer>> {
        self.before("plugin_answers").await;
        self.inner.plugin_answers(host, harness).await
    }
    async fn list_plugin_answers(&self) -> StoreResult<Vec<PluginAnswer>> {
        self.before("list_plugin_answers").await;
        self.inner.list_plugin_answers().await
    }
    async fn delete_plugin_answer(&self, key: &PluginAnswerKey) -> StoreResult<bool> {
        self.before("delete_plugin_answer").await;
        self.inner.delete_plugin_answer(key).await
    }
    async fn put_extension_approval(&self, x: &ExtensionApprovalWrite) -> StoreResult<()> {
        self.before("put_extension_approval").await;
        self.inner.put_extension_approval(x).await
    }
    async fn extension_approvals(
        &self,
        project_id: uuid::Uuid,
    ) -> StoreResult<Vec<ExtensionApproval>> {
        self.before("extension_approvals").await;
        self.inner.extension_approvals(project_id).await
    }
    async fn all_extension_approvals(&self) -> StoreResult<Vec<ExtensionApproval>> {
        self.before("all_extension_approvals").await;
        self.inner.all_extension_approvals().await
    }
    async fn event_sinks(&self) -> StoreResult<Vec<EventSink>> {
        self.before("event_sinks").await;
        self.inner.event_sinks().await
    }
    async fn claim_event_sink(&self, claim: &EventSinkClaim) -> StoreResult<Option<EventSink>> {
        self.before("claim_event_sink").await;
        self.inner.claim_event_sink(claim).await
    }
    async fn settle_event_sink(&self, settle: &EventSinkSettle) -> StoreResult<bool> {
        self.before("settle_event_sink").await;
        self.inner.settle_event_sink(settle).await
    }
    async fn set_registry_secret(
        &self,
        id: uuid::Uuid,
        sealed: &[u8],
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.before("set_registry_secret").await;
        self.inner.set_registry_secret(id, sealed, now).await
    }
    async fn registry_secret(&self, id: uuid::Uuid) -> StoreResult<Option<Vec<u8>>> {
        self.before("registry_secret").await;
        self.inner.registry_secret(id).await
    }
    async fn pin_extension_tools(
        &self,
        key: &ExtensionKey,
        tools_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        self.before("pin_extension_tools").await;
        self.inner.pin_extension_tools(key, tools_hash, now).await
    }
    async fn append_extension_audit(&self, x: &ExtensionAuditWrite) -> StoreResult<()> {
        self.before("append_extension_audit").await;
        self.inner.append_extension_audit(x).await
    }
    async fn extension_audit(&self, limit: u32) -> StoreResult<Vec<ExtensionAudit>> {
        self.before("extension_audit").await;
        self.inner.extension_audit(limit).await
    }
}
