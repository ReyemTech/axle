//! `Store` on Postgres (native `uuid` and `timestamptz`).

use async_trait::async_trait;
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{PgConnection, PgPool, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    AddProjectsRequest, AttemptQuery, CiWrite, CiWritten, ClaimAttempt, ClaimRequest,
    CompleteRequest, Completed, EditRequest, InFlight, InboxFilter, InsertParentRequest,
    LinkOutcome, LinkPrRequest, LinkedTransition, MessageReceipt, MoveRequest, Moved,
    NewEnrollment, NewToken, ParentInserted, PollOutcome, PrSnapshot, Priced, Pricer,
    ProjectsAdded, Recipient, RelateRequest, Related, RepriceRow, RequestAdmission, RequestInsert,
    Reservation, ReviewWrite, SignalInsert, StageMove, StageMoved, StagesApplied, Store,
    StoreResult, StoredUsage, TaskFilter, TaskInsert, TaskScope, TransitionRequest, Transitioned,
    UnblockRule, UsageBatch, UsageCounts, UsageFilter, UsageGroup, UsageRow, UsageWritten,
    WorkspaceWrite,
};
use crate::domain::{
    Actor, Adoption, Agent, AgentId, DeliverySignal, Enrollment, EnrollmentId, GithubHealth,
    HealthState, Importance, InboxItem, Message, MessageId, Project, ProjectDelivery, ProjectId,
    ProjectWakeSettings, ServerSettings, Session, SessionId, Task, TaskEvent, TaskEventKind,
    TaskId, TaskLink, TaskPr, TaskStageRow, TokenId, TokenInfo, TurnState, UsageId, WakeAttempt,
    WakeChannel, Workspace,
};
use crate::settings::{SettingEvent, SettingScope, StoredSetting};

#[macro_use]
mod common;
mod agents;
mod auth;
mod delivery;
mod done_ack;
mod events;
mod github;
mod links;
mod messages;
mod projects;
mod settings;
mod tasks;
mod wake;
mod wake_queue;
mod workspace;
use common::{begin, live_agent, live_project, opt_id, parse_text};

pub struct PostgresStore {
    pool: PgPool,
}

impl PostgresStore {
    /// Connects to `url` and runs migrations.
    pub async fn connect(url: &str) -> StoreResult<Self> {
        Self::from_pool(PgPoolOptions::new().connect(url).await?).await
    }

    /// Wraps an existing pool (e.g. one with a test `search_path`) and runs migrations.
    pub async fn from_pool(pool: PgPool) -> StoreResult<Self> {
        sqlx::migrate!("migrations/postgres").run(&pool).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Store for PostgresStore {
    async fn ping(&self) -> StoreResult<()> {
        PostgresStore::ping(self).await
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

    async fn use_token(&self, hash: &str, now: OffsetDateTime) -> StoreResult<Option<TokenId>> {
        PostgresStore::use_token(self, hash, now).await
    }

    async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        PostgresStore::revoke_token(self, id, now).await
    }

    async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>> {
        PostgresStore::list_tokens(self).await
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
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        PostgresStore::decide_device(self, id, approve, now).await
    }

    async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        PostgresStore::poll_device(self, secret_hash, now, token).await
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
    ) -> StoreResult<()> {
        PostgresStore::insert_outbox(self, kind, project, payload, now).await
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

    async fn rename_project(&self, id: ProjectId, display_name: &str) -> StoreResult<()> {
        PostgresStore::rename_project(self, id, display_name).await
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
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        PostgresStore::unlink_pr(self, task, actor, token, now).await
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

    async fn complete_task(&self, req: &CompleteRequest) -> StoreResult<Option<Completed>> {
        PostgresStore::complete_task(self, req).await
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

    async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        PostgresStore::get_etag(self, key).await
    }

    async fn put_etag(&self, key: &str, etag: &str, now: OffsetDateTime) -> StoreResult<()> {
        PostgresStore::put_etag(self, key, etag, now).await
    }

    async fn delivery_in_flight(&self) -> StoreResult<Vec<InFlight>> {
        PostgresStore::delivery_in_flight(self).await
    }

    async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>> {
        PostgresStore::fallback_candidates(self, repo).await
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

    async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>> {
        PostgresStore::list_agents(self, limit).await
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

    async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        PostgresStore::get_session(self, id).await
    }

    async fn list_sessions(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        PostgresStore::list_sessions(self, project).await
    }

    async fn insert_task(
        &self,
        task: &Task,
        extra_projects: &[ProjectId],
        cover: Option<SessionId>,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
    ) -> StoreResult<TaskInsert> {
        PostgresStore::insert_task(
            self,
            task,
            extra_projects,
            cover,
            token,
            event,
            first_message,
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

    async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>> {
        PostgresStore::task_links(self, task).await
    }

    async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        PostgresStore::get_task(self, id).await
    }

    async fn list_settings(&self, scope: SettingScope) -> StoreResult<Vec<StoredSetting>> {
        PostgresStore::list_settings(self, scope).await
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

    async fn last_wake_sent(&self, session: SessionId) -> StoreResult<Option<WakeAttempt>> {
        PostgresStore::last_wake_sent(self, session).await
    }

    async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        PostgresStore::count_wake_attempts(self, q).await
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
    ) -> StoreResult<Option<SessionId>> {
        PostgresStore::report_turn_at(self, session, state, channel, reported_at, now).await
    }

    async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        PostgresStore::reserve_session(self, r).await
    }

    async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        PostgresStore::clear_session_reservation(self, session, task).await
    }

    async fn clear_task_reservations(&self, task: TaskId) -> StoreResult<Vec<SessionId>> {
        PostgresStore::clear_task_reservations(self, task).await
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

    async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        PostgresStore::list_tasks(self, filter).await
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

    async fn transition_task(&self, req: &TransitionRequest) -> StoreResult<Option<Transitioned>> {
        PostgresStore::transition_task(self, req).await
    }

    async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        PostgresStore::edit_task(self, req).await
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

    async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        PostgresStore::record_workspace(self, w).await
    }

    async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        PostgresStore::task_workspace(self, task).await
    }

    async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        PostgresStore::insert_message(self, message, token).await
    }

    async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        PostgresStore::insert_human_reply(self, message, now).await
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

    async fn list_messages(
        &self,
        project: Option<ProjectId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        PostgresStore::list_messages(self, project, before, limit).await
    }

    async fn human_attention(&self, limit: u32) -> StoreResult<Vec<Message>> {
        PostgresStore::human_attention(self, limit).await
    }

    async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>> {
        PostgresStore::urgent_attention_tasks(self).await
    }

    async fn message_receipts(&self, ids: &[MessageId]) -> StoreResult<Vec<MessageReceipt>> {
        PostgresStore::message_receipts(self, ids).await
    }

    async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten> {
        let mut written = UsageWritten::default();
        let mut tx = begin(&self.pool).await?;
        let agent = live_agent(&mut tx, batch.agent.id).await?;
        let project = match batch.agent.project_id {
            Some(p) => Some(live_project(&mut tx, p).await?),
            None => None,
        };
        for r in batch.records {
            let id = UsageId::new();
            let priced = pricer.price(&r.model, r.speed.as_deref(), &r.counts);
            let row = sqlx::query(
                "INSERT INTO usage_records (id, harness, dedupe_key, session_id, agent_id,
                     project_id, token_id, model, input_tokens, output_tokens,
                     cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
                     reasoning_tokens, speed, billing, cost_micros, price_ref, parser,
                     harness_session_id, occurred_at, received_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                         $17, $18, $19, $20, $21, $22)
                 ON CONFLICT (harness, dedupe_key) DO UPDATE SET
                     input_tokens = GREATEST(usage_records.input_tokens, excluded.input_tokens),
                     output_tokens = GREATEST(usage_records.output_tokens,
                                              excluded.output_tokens),
                     cache_write_5m_tokens = GREATEST(usage_records.cache_write_5m_tokens,
                                                      excluded.cache_write_5m_tokens),
                     cache_write_1h_tokens = GREATEST(usage_records.cache_write_1h_tokens,
                                                      excluded.cache_write_1h_tokens),
                     cache_read_tokens = GREATEST(usage_records.cache_read_tokens,
                                                  excluded.cache_read_tokens),
                     reasoning_tokens = GREATEST(usage_records.reasoning_tokens,
                                                 excluded.reasoning_tokens)
                 WHERE usage_records.token_id = excluded.token_id
                 RETURNING id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                           cache_write_1h_tokens, cache_read_tokens, reasoning_tokens",
            )
            .bind(id.as_uuid())
            .bind(&batch.agent.harness)
            .bind(&r.key)
            .bind(batch.session.as_uuid())
            .bind(agent.as_uuid())
            .bind(project.map(|p| p.as_uuid()))
            .bind(batch.token.as_uuid())
            .bind(&r.model)
            .bind(r.counts.input)
            .bind(r.counts.output)
            .bind(r.counts.cache_write_5m)
            .bind(r.counts.cache_write_1h)
            .bind(r.counts.cache_read)
            .bind(r.counts.reasoning)
            .bind(&r.speed)
            .bind(r.billing.as_str())
            .bind(priced.as_ref().map(|p| p.cost_micros))
            .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
            .bind(batch.parser)
            .bind(batch.harness_session_id)
            .bind(r.occurred_at)
            .bind(batch.now)
            .fetch_optional(&mut *tx)
            .await?;
            // No row: another token already holds this key. Its counts are not ours to merge.
            let Some(row) = row else {
                written.duplicate += 1;
                continue;
            };
            let stored: UsageId = row.try_get::<Uuid, _>("id")?.into();
            if stored == id {
                written.inserted += 1;
                let tasks = held_tasks(&mut tx, batch.session, r.occurred_at).await?;
                let parts = tasks.len().max(1) as i64;
                let tasks: Vec<Option<Uuid>> = if tasks.is_empty() {
                    vec![None]
                } else {
                    tasks.into_iter().map(Some).collect()
                };
                for task in tasks {
                    sqlx::query(
                        "INSERT INTO usage_allocations (usage_id, task_id, parts)
                         VALUES ($1, $2, $3)",
                    )
                    .bind(id.as_uuid())
                    .bind(task)
                    .bind(parts)
                    .execute(&mut *tx)
                    .await?;
                }
            } else {
                written.duplicate += 1;
                let model: String = row.try_get("model")?;
                let speed: Option<String> = row.try_get("speed")?;
                let priced = pricer.price(&model, speed.as_deref(), &counts_from(&row)?);
                sqlx::query(
                    "UPDATE usage_records SET cost_micros = $1, price_ref = $2 WHERE id = $3",
                )
                .bind(priced.as_ref().map(|p| p.cost_micros))
                .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                .bind(stored.as_uuid())
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(written)
    }

    async fn get_usage(&self, harness: &str, key: &str) -> StoreResult<Option<StoredUsage>> {
        let Some(row) = sqlx::query(
            "SELECT id, harness, session_id, agent_id, project_id, model, input_tokens,
                    output_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
                    cache_read_tokens, reasoning_tokens, speed, billing, cost_micros, price_ref,
                    parser, harness_session_id, occurred_at, received_at
             FROM usage_records WHERE harness = $1 AND dedupe_key = $2",
        )
        .bind(harness)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let id: Uuid = row.try_get("id")?;
        let allocations = sqlx::query(
            "SELECT task_id, parts FROM usage_allocations
             WHERE usage_id = $1 ORDER BY COALESCE(task_id::text, '')",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|a| Ok((opt_id(a, "task_id")?, a.try_get("parts")?)))
        .collect::<StoreResult<Vec<_>>>()?;
        Ok(Some(StoredUsage {
            id: id.into(),
            harness: row.try_get("harness")?,
            session: row.try_get::<Uuid, _>("session_id")?.into(),
            agent: row.try_get::<Uuid, _>("agent_id")?.into(),
            project: opt_id(&row, "project_id")?,
            model: row.try_get("model")?,
            counts: counts_from(&row)?,
            speed: row.try_get("speed")?,
            billing: parse_text(row.try_get("billing")?)?,
            cost_micros: row.try_get("cost_micros")?,
            price_ref: row.try_get("price_ref")?,
            parser: row.try_get("parser")?,
            harness_session_id: row.try_get("harness_session_id")?,
            occurred_at: row.try_get("occurred_at")?,
            received_at: row.try_get("received_at")?,
            allocations,
        }))
    }

    async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        let (mode, task) = match filter.task {
            None => (0_i32, None),
            Some(TaskScope::NoTask) => (1, None),
            Some(TaskScope::Task { id, subtasks }) => (if subtasks { 3 } else { 2 }, Some(id)),
        };
        sqlx::query(usage_summary_sql(group))
            .bind(filter.from)
            .bind(filter.to)
            .bind(filter.project.map(|p| p.as_uuid()))
            .bind(filter.agent.map(|a| a.as_uuid()))
            .bind(filter.harness.as_deref())
            .bind(filter.host.as_deref())
            .bind(filter.model.as_deref())
            .bind(filter.billing.map(|b| b.as_str()))
            .bind(mode)
            .bind(task.map(|t| t.as_uuid()))
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|r| {
                Ok(UsageRow {
                    key: r.try_get("key")?,
                    requests: r.try_get("requests")?,
                    sessions: r.try_get("sessions")?,
                    input: r.try_get("input")?,
                    output: r.try_get("output")?,
                    cache_write: r.try_get("cache_write")?,
                    cache_read: r.try_get("cache_read")?,
                    cost_micros: r.try_get("cost_micros")?,
                    unpriced: r.try_get("unpriced")?,
                    estimated: r.try_get("estimated")?,
                    estimated_cost_micros: r.try_get("estimated_cost_micros")?,
                })
            })
            .collect()
    }

    async fn usage_to_reprice(
        &self,
        since: Option<OffsetDateTime>,
        unpriced_only: bool,
        after: Option<UsageId>,
        limit: u32,
    ) -> StoreResult<Vec<RepriceRow>> {
        sqlx::query(
            "SELECT id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                    cache_write_1h_tokens, cache_read_tokens, reasoning_tokens
             FROM usage_records
             WHERE ($1::timestamptz IS NULL OR occurred_at >= $1)
               AND (NOT $2 OR cost_micros IS NULL)
               AND ($3::uuid IS NULL OR id > $3)
             ORDER BY id LIMIT $4",
        )
        .bind(since)
        .bind(unpriced_only)
        .bind(after.map(|a| a.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| {
            Ok(RepriceRow {
                id: r.try_get::<Uuid, _>("id")?.into(),
                model: r.try_get("model")?,
                speed: r.try_get("speed")?,
                counts: counts_from(r)?,
            })
        })
        .collect()
    }

    async fn set_usage_costs(&self, costs: &[(UsageId, Option<Priced>)]) -> StoreResult<()> {
        let mut tx = self.pool.begin().await?;
        for (id, priced) in costs {
            sqlx::query("UPDATE usage_records SET cost_micros = $1, price_ref = $2 WHERE id = $3")
                .bind(priced.as_ref().map(|p| p.cost_micros))
                .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                .bind(id.as_uuid())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

/// The aggregate statement for `group` (binds: from, to, project, agent, harness, host,
/// model, billing, task mode 0 none / 1 no task / 2 task / 3 task and subtasks, task id).
macro_rules! usage_sql {
    ($key:literal, $group_by:literal) => {
        concat!(
            "WITH RECURSIVE tree(id) AS (
                 SELECT $10::uuid UNION ALL
                 SELECT t.id FROM tasks t JOIN tree ON t.parent_id = tree.id)
             SELECT ",
            $key,
            " AS key,
                    COUNT(DISTINCT r.id) AS requests,
                    COUNT(DISTINCT r.session_id) AS sessions,
                    COALESCE(SUM(r.input_tokens::float8 / a.parts), 0)::float8 AS input,
                    COALESCE(SUM(r.output_tokens::float8 / a.parts), 0)::float8 AS output,
                    COALESCE(SUM((r.cache_write_5m_tokens + r.cache_write_1h_tokens)::float8
                                 / a.parts), 0)::float8 AS cache_write,
                    COALESCE(SUM(r.cache_read_tokens::float8 / a.parts), 0)::float8
                        AS cache_read,
                    COALESCE(SUM(r.cost_micros::float8 / a.parts), 0)::float8 AS cost_micros,
                    COUNT(DISTINCT CASE WHEN r.cost_micros IS NULL THEN r.id END) AS unpriced,
                    COUNT(DISTINCT CASE WHEN r.billing <> 'api' THEN r.id END) AS estimated,
                    COALESCE(SUM(CASE WHEN r.billing <> 'api'
                                      THEN r.cost_micros::float8 / a.parts END), 0)::float8
                        AS estimated_cost_micros
             FROM usage_records r
             JOIN usage_allocations a ON a.usage_id = r.id
             JOIN agents g ON g.id = r.agent_id
             WHERE ($1::timestamptz IS NULL OR r.occurred_at >= $1)
               AND ($2::timestamptz IS NULL OR r.occurred_at < $2)
               AND ($3::uuid IS NULL OR COALESCE((SELECT merged_into FROM projects WHERE id = r.project_id), r.project_id) = $3)
               AND ($4::uuid IS NULL OR COALESCE((SELECT merged_into FROM agents WHERE id = r.agent_id), r.agent_id) = $4)
               AND ($5::text IS NULL OR r.harness = $5)
               AND ($6::text IS NULL OR g.host = $6)
               AND ($7::text IS NULL OR r.model = $7)
               AND ($8::text IS NULL OR r.billing = $8)
               AND ($9::int = 0
                    OR ($9 = 1 AND a.task_id IS NULL)
                    OR ($9 = 2 AND a.task_id = $10)
                    OR ($9 = 3 AND a.task_id IN (SELECT id FROM tree)))",
            $group_by
        )
    };
}

fn usage_summary_sql(group: UsageGroup) -> &'static str {
    match group {
        UsageGroup::Total => usage_sql!("NULL::text", ""),
        UsageGroup::Project => usage_sql!(
            "COALESCE((SELECT merged_into FROM projects WHERE id = r.project_id), r.project_id)::text",
            " GROUP BY 1"
        ),
        UsageGroup::Task => usage_sql!("a.task_id::text", " GROUP BY 1"),
        UsageGroup::Agent => usage_sql!(
            "COALESCE((SELECT merged_into FROM agents WHERE id = r.agent_id), r.agent_id)::text",
            " GROUP BY 1"
        ),
        UsageGroup::Harness => usage_sql!("r.harness", " GROUP BY 1"),
        UsageGroup::Host => usage_sql!("g.host", " GROUP BY 1"),
        UsageGroup::Model => usage_sql!("r.model", " GROUP BY 1"),
        UsageGroup::Day => usage_sql!(
            "to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')",
            " GROUP BY 1"
        ),
        UsageGroup::Hour => usage_sql!(
            "to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24')",
            " GROUP BY 1"
        ),
    }
}

fn counts_from(row: &PgRow) -> StoreResult<UsageCounts> {
    Ok(UsageCounts {
        input: row.try_get("input_tokens")?,
        output: row.try_get("output_tokens")?,
        cache_write_5m: row.try_get("cache_write_5m_tokens")?,
        cache_write_1h: row.try_get("cache_write_1h_tokens")?,
        cache_read: row.try_get("cache_read_tokens")?,
        reasoning: row.try_get("reasoning_tokens")?,
    })
}

/// The tasks `session` held at `at`: claimed by it (a `claimed`, which covers a resume and
/// a same-agent takeover, or a `lease_expired_takeover`) at or before `at`, with no release,
/// finish or claim by another session after that claim and up to `at`. A session that
/// re-claimed a task it still held has two qualifying claims, hence `DISTINCT`.
async fn held_tasks(
    conn: &mut PgConnection,
    session: SessionId,
    at: OffsetDateTime,
) -> StoreResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT e.task_id FROM task_events e
         WHERE e.kind IN ('claimed', 'lease_expired_takeover')
           AND e.actor_session_id = $1 AND e.created_at <= $2
           AND NOT EXISTS (SELECT 1 FROM task_events x
             WHERE x.task_id = e.task_id AND x.created_at > e.created_at
               AND x.created_at <= $2
               AND (x.kind IN ('released', 'done', 'cancelled', 'force_released')
                    OR (x.kind IN ('claimed', 'lease_expired_takeover')
                        AND x.actor_session_id IS DISTINCT FROM $1)))",
    )
    .bind(session.as_uuid())
    .bind(at)
    .fetch_all(conn)
    .await?)
}
