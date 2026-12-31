//! The small JSON API used by the bridge and the wake-up adapters (spec §5, §10): register,
//! heartbeat, the per-session SSE event stream and an inbox summary for hooks.
//!
//! Every route sits behind `require_token`, and a session is only usable with the token
//! that registered it.

use std::collections::HashMap;
use std::convert::Infallible;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

use super::{ApiError, AppState, AuthToken};
use crate::domain::{
    Actor, Address, AgentId, Importance, MessageId, Priority, Project, ProjectId, SessionId,
    TaskId, TaskStatus, TurnState, WakeChannel, WakeOutcome,
};
use crate::events::Event;
use crate::service::identity::{IdentityError, IdentityInput, IdentityService, Resolved};
use crate::service::messages::InboxFilter;
use crate::service::settings;
use crate::service::throttle::BeatReport;
use crate::service::usage::UsageError;
use crate::store::{DoneFilter, Store, TaskFilter};
use crate::usage::report::{IngestOutcome, MAX_BODY_BYTES, MAX_RECORDS, UsageReport};

/// Longest inbox-summary preview, in characters.
pub const PREVIEW_CHARS: usize = 120;
/// Inbox-summary page size when the caller does not ask for one, and the most it may ask.
const SUMMARY_LIMIT: u32 = 20;
const SUMMARY_MAX: u32 = 100;
const TASKS_LIMIT: u32 = 20;
const TASKS_MAX: u32 = 100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/register", post(register))
        .route("/heartbeat", post(heartbeat))
        .route("/turn", post(turn))
        .route("/activity", post(activity))
        .route("/wake/result", post(wake_result))
        .route("/wake/validate", post(wake_validate))
        .route("/wake/pending", post(wake_pending))
        .route("/receiver", post(receiver).delete(release_receiver))
        .route("/receiver/pending", post(receiver_pending))
        .route("/session", get(session_state))
        .route("/events", get(events))
        .route("/inbox/summary", get(inbox_summary))
        .route("/leases", get(leases))
        .route("/tasks", get(tasks_list))
        .route("/tasks/{id}/timeline", get(task_timeline))
        .route("/conversations/{agent}", get(conversation))
        .route("/metrics", get(super::process_metrics::metrics))
        .route("/workspace", post(workspace))
        .route("/plugin-installs", post(plugin_installs))
        .route("/push", post(push))
        .route("/checks", post(checks))
        .route("/resume", post(resume))
        .route("/project", get(session_project))
        .route("/context", get(session_context))
        .route("/usage", post(usage))
        .route("/limits", post(limits))
        .route("/session/usage-warnings", get(usage_warnings))
        .route("/models", post(models))
        .route("/whoami", get(whoami))
        .route("/review-local", get(review_local))
        .route("/scopes", get(super::scope::list))
        .route("/settings", get(settings_get))
        .route("/config/validate", post(config_validate))
        .route("/autonomy", get(autonomy_get))
        .route("/token/revoke", post(revoke_self))
        .route("/reservations/check", post(reservations_check))
        .route("/push-intent", post(push_intent))
        .route("/worktree/evidence", get(worktree_evidence))
        .route("/delivery/report", post(super::delivery::report))
        .route("/pr/thread/reply", post(pr_thread_reply))
        .route("/handoff/check", post(handoff_check))
        .route("/handoff/reset", post(handoff_reset))
        .route(
            "/knowledge",
            get(super::knowledge::list).post(super::knowledge::post),
        )
        .route("/knowledge/summary", get(super::knowledge::summary))
        .merge(super::sizing::routes())
        .merge(super::review_jobs::routes())
}

#[derive(Debug, Deserialize)]
pub struct ConversationQuery {
    /// The bearer token's registered session (else the `X-Axl-Session` header).
    #[serde(default)]
    pub session: Option<SessionId>,
    /// Messages sent before this one (an older page).
    #[serde(default)]
    pub before: Option<MessageId>,
    /// The newest messages after this one.
    #[serde(default)]
    pub after: Option<MessageId>,
}

#[derive(Debug, Serialize)]
pub struct ConversationResponse {
    pub agent: AgentId,
    /// Oldest first.
    pub messages: Vec<crate::service::chat::ChatMessage>,
    /// The `before` cursor of the page before this one.
    pub older: Option<MessageId>,
}

/// `GET /v1/conversations/{agent}`: the agent's conversation with the human, in the chat's
/// neutral shape. An agent reads only its own.
async fn conversation(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    axum::extract::Path(agent): axum::extract::Path<AgentId>,
    headers: axum::http::HeaderMap,
    Query(q): Query<ConversationQuery>,
) -> Result<Json<ConversationResponse>, ApiError> {
    let caller = session_for(&state, token, named_session(q.session, &headers)?).await?;
    if caller.agent.id != agent {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "a session reads only its own agent's conversation",
        ));
    }
    let page = match (q.before, q.after) {
        (Some(b), _) => crate::service::chat::Page::Before(b),
        (None, Some(a)) => crate::service::chat::Page::After(a),
        (None, None) => crate::service::chat::Page::Latest,
    };
    let conv = crate::ui::chat::service(&state)
        .conversation(agent, page)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(ConversationResponse {
        agent,
        messages: conv.messages,
        older: conv.older,
    }))
}

#[derive(Debug, Deserialize)]
pub struct PrThreadReplyRequest {
    pub session_id: SessionId,
    pub task: TaskId,
    pub thread: String,
    pub body: String,
    #[serde(default)]
    pub resolve: bool,
    /// `invalid` or `stale`: see `pr_thread_reply`.
    #[serde(default)]
    pub verdict: Option<String>,
}

async fn pr_thread_reply(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<PrThreadReplyRequest>,
) -> Result<Json<crate::service::review_thread_reply::ReplyOutcome>, ApiError> {
    let me = session_for(&state, token, req.session_id).await?;
    let github = state.review_client.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "no GitHub read credential is configured",
        )
    })?;
    let svc = crate::service::review_thread_reply::ReviewThreadReplyService::new(
        state.store.clone(),
        github.clone(),
        state.clock.clone(),
    );
    let result = svc
        .reply(
            &me,
            req.task,
            &req.thread,
            &req.body,
            req.resolve,
            req.verdict.as_deref(),
        )
        .await
        .map_err(reply_api_error)?;
    Ok(Json(result))
}

fn reply_api_error(error: crate::service::review_thread_reply::ReplyError) -> ApiError {
    use crate::delivery::github::client::GhError;
    use crate::service::review_thread_reply::ReplyError;
    let status = match &error {
        ReplyError::NotOwner => StatusCode::FORBIDDEN,
        ReplyError::NotFound | ReplyError::GitHub(GhError::NotFound) => StatusCode::NOT_FOUND,
        ReplyError::InvalidBody | ReplyError::InvalidVerdict => StatusCode::BAD_REQUEST,
        ReplyError::NoLinkedPr | ReplyError::ThreadMismatch => StatusCode::CONFLICT,
        ReplyError::GitHub(GhError::RateLimited { .. } | GhError::Secondary) => {
            StatusCode::TOO_MANY_REQUESTS
        }
        ReplyError::GitHub(GhError::NoToken | GhError::Credentials | GhError::Credential(_)) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        ReplyError::GitHub(GhError::MissingPullRequestWrite) => StatusCode::FORBIDDEN,
        ReplyError::Store(_) | ReplyError::GitHub(GhError::Store(_)) => {
            return ApiError::internal(error);
        }
        ReplyError::GitHub(GhError::ReplyPostedResolveFailed) => StatusCode::BAD_GATEWAY,
        ReplyError::GitHub(
            GhError::Unauthorized
            | GhError::Server(_)
            | GhError::Unexpected(_)
            | GhError::Unreachable
            | GhError::Decode
            | GhError::Graphql,
        ) => StatusCode::BAD_GATEWAY,
    };
    ApiError::new(status, error.to_string())
}

// ---------------------------------------------------------------- tasks

#[derive(Debug, Deserialize)]
pub struct TasksQuery {
    /// The bearer token's registered session; its home project scopes this list. Without
    /// it, the `X-Axl-Session` header names it ([`named_session`]).
    #[serde(default)]
    pub session: Option<SessionId>,
    /// Project key or display name. If present, it must be the session's home project.
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub status: Option<TaskStatus>,
    /// Owning agent within the session's project, as `<project>/<host>/<harness>` or `<host>/<harness>`.
    #[serde(default)]
    pub owner: Option<String>,
    /// Default 20, at most 100.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Page cursor: the `next` value from the prior response.
    #[serde(default)]
    pub after: Option<TaskId>,
    /// Also return done tasks the human acked or that auto-acked (default false).
    #[serde(default)]
    pub include_acked: Option<bool>,
    /// Only tasks of exactly this priority.
    #[serde(default)]
    pub priority: Option<Priority>,
    /// Only tasks at or above this priority.
    #[serde(default)]
    pub min_priority: Option<Priority>,
}

#[derive(Debug, Serialize)]
pub struct TaskListResponse {
    pub tasks: Vec<serde_json::Value>,
    pub next: Option<TaskId>,
}

/// Lists tasks for REST clients with the same stable `(created_at, id)` cursor order as
/// `task_list`. This route is inside the bearer-authenticated `/v1` router.
async fn tasks_list(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<TasksQuery>,
) -> Result<Json<TaskListResponse>, ApiError> {
    let caller = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let scoped_project = caller
        .project
        .as_ref()
        .map(|project| project.id)
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "session has no project"))?;
    if let Some(name) = q.project.as_deref() {
        let requested_project = resolve_task_project(&state, name).await?;
        if requested_project != scoped_project {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "project is outside the session's scope",
            ));
        }
    }
    let owner = match q.owner.as_deref() {
        Some(label) => Some(resolve_task_owner(&state, label, scoped_project).await?),
        None => None,
    };
    if let Some(cursor_id) = q.after {
        let cursor = state
            .store
            .get_task(cursor_id)
            .await
            .map_err(ApiError::internal)?;
        let in_scope = match cursor {
            Some(task) if task.project_id == scoped_project => true,
            Some(_) => state
                .store
                .task_projects(cursor_id)
                .await
                .map_err(ApiError::internal)?
                .contains(&scoped_project),
            None => false,
        };
        if !in_scope {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "unknown cursor task",
            ));
        }
    }
    let limit = q.limit.unwrap_or(TASKS_LIMIT).clamp(1, TASKS_MAX);
    let mut filter = TaskFilter {
        project: Some(scoped_project),
        status: q.status,
        owner,
        after: q.after,
        limit: Some(limit + 1),
        priority: q.priority,
        min_priority: q.min_priority,
        ..TaskFilter::default()
    };
    if !q.include_acked.unwrap_or(false) {
        settings::all_effective(&*state.store)
            .await
            .map_err(ApiError::internal)?
            .done_filter(&mut filter, false, state.clock.now());
    } else {
        filter.done = DoneFilter::Any;
    }

    let mut tasks = state.tasks.list(filter).await.map_err(ApiError::internal)?;
    let next = if tasks.len() > limit as usize {
        tasks.truncate(limit as usize);
        tasks.last().map(|task| task.id)
    } else {
        None
    };
    let mut labels = crate::mcp::Labels::new(&*state.store);
    let mut summaries = Vec::with_capacity(tasks.len());
    for task in &tasks {
        summaries.push(
            labels
                .task_summary(task)
                .await
                .map_err(|error| ApiError::internal(format!("{error:?}")))?,
        );
    }
    Ok(Json(TaskListResponse {
        tasks: summaries,
        next,
    }))
}

#[derive(Debug, Deserialize)]
pub struct TimelineQuery {
    /// Deprecated: the `X-Axl-Session` header names the session.
    #[serde(default)]
    pub session: Option<SessionId>,
    /// Also the descendants' spans, at any depth (default true).
    #[serde(default)]
    pub rollup: Option<bool>,
    /// Comma-separated lanes (`owner,agent,ci,review,delivery,delegation,push`).
    #[serde(default)]
    pub lane: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub since: Option<time::OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub until: Option<time::OffsetDateTime>,
    /// The `older` cursor from the previous page.
    #[serde(default)]
    pub before: Option<String>,
    /// Default 200, at most 500.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `GET /v1/tasks/{id}/timeline`: a task's timeline spans (`service::timeline`), with its
/// descendants' by default. A task outside the session's project is not found.
async fn task_timeline(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    axum::extract::Path(id): axum::extract::Path<TaskId>,
    headers: axum::http::HeaderMap,
    Query(q): Query<TimelineQuery>,
) -> Result<Json<crate::service::timeline::Timeline>, ApiError> {
    use crate::service::timeline::{TimelineRequest, read};
    let caller = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let project = caller
        .project
        .as_ref()
        .map(|project| project.id)
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "session has no project"))?;
    let not_found = || ApiError::new(StatusCode::NOT_FOUND, "unknown task");
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(not_found)?;
    if task.project_id != project
        && !state
            .store
            .task_projects(id)
            .await
            .map_err(ApiError::internal)?
            .contains(&project)
    {
        return Err(not_found());
    }
    let mut lanes = Vec::new();
    for name in q.lane.iter().flat_map(|l| l.split(',')).map(str::trim) {
        if name.is_empty() {
            continue;
        }
        lanes.push(crate::store::SpanLane::parse(name).ok_or_else(|| {
            ApiError::new(StatusCode::BAD_REQUEST, format!("unknown lane {name:?}"))
        })?);
    }
    let before = match q.before.as_deref().filter(|b| !b.is_empty()) {
        Some(b) => Some(
            b.parse()
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "bad cursor"))?,
        ),
        None => None,
    };
    let req = TimelineRequest {
        rollup: q.rollup.unwrap_or(true),
        project: Some(project),
        lanes,
        since: q.since,
        until: q.until,
        before,
        limit: q.limit,
    };
    let timeline = read(&*state.store, &task, &req, state.clock.now())
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(timeline))
}

async fn resolve_task_project(state: &AppState, name: &str) -> Result<ProjectId, ApiError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "project cannot be empty",
        ));
    }
    if let Some(project) = state
        .store
        .get_project_by_key(name)
        .await
        .map_err(ApiError::internal)?
    {
        return Ok(project.id);
    }
    let projects = state
        .store
        .list_projects()
        .await
        .map_err(ApiError::internal)?;
    let exact: Vec<&Project> = projects
        .iter()
        .filter(|project| project.display_name == name)
        .collect();
    let matches: Vec<&Project> = if exact.is_empty() {
        projects
            .iter()
            .filter(|project| project.display_name.eq_ignore_ascii_case(name))
            .collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [one] => Ok(one.id),
        [] => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("unknown project {name:?}"),
        )),
        many => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "project name {name:?} is ambiguous; use a key: {}",
                many.iter()
                    .map(|project| project.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

async fn resolve_task_owner(
    state: &AppState,
    label: &str,
    scoped_project: ProjectId,
) -> Result<AgentId, ApiError> {
    let mut parts = label.trim().rsplitn(3, '/');
    let (Some(harness), Some(host)) = (parts.next(), parts.next()) else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("owner {label:?} must look like <project>/<host>/<harness>"),
        ));
    };
    if let Some(name) = parts.next() {
        let scoped = state
            .store
            .get_project(scoped_project)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::internal("session project not found"))?;
        let name = name.trim();
        if name != scoped.key
            && name != scoped.display_name
            && !name.eq_ignore_ascii_case(&scoped.display_name)
        {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "unknown owner"));
        }
    }
    state
        .store
        .list_sessions(Some(scoped_project))
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .map(|(agent, _)| agent)
        .find(|agent| {
            agent.project_id == Some(scoped_project)
                && agent.host == host
                && agent.harness == harness
        })
        .map(|agent| agent.id)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "unknown owner"))
}

// ---------------------------------------------------------------- whoami

/// The calling token's label, the server version and the oldest client it accepts.
async fn whoami(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
) -> Result<Response, ApiError> {
    let tokens = state.auth.list().await.map_err(ApiError::internal)?;
    let label = tokens
        .into_iter()
        .find(|t| t.id == token && t.revoked_at.is_none())
        .map(|t| t.label)
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"))?;
    Ok(super::enroll::no_store(
        Json(serde_json::json!({
            "label": label,
            "version": crate::version::VERSION,
            "min_client": crate::version::MIN_CLIENT,
        }))
        .into_response(),
    )
    .await)
}

// ---------------------------------------------------------------- reservations check

#[derive(Debug, Deserialize)]
pub struct ReservationsCheckRequest {
    /// The committing agent's session, when the guard runs under one: tasks it holds are left
    /// out. One this token did not register is ignored.
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// The repository's project, resolved like the bridge does (`AXL_PROJECT`, `.axl`, git
    /// `origin`, else `local/<host>/<folder>`).
    #[serde(default)]
    pub project_key: Option<String>,
    /// The bridge's folder hash for the repository's top level.
    #[serde(default)]
    pub folder: Option<String>,
    /// The machine name, as the bridge sends it.
    pub host: String,
    /// Repo-relative file names (the staged files); at most `MAX_CHECK_FILES` are looked at.
    pub paths: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct CheckOverlap {
    pub task: TaskId,
    pub short_id: String,
    /// Peer-written and not framed: clients frame it with `created_by`, `edited_by` and
    /// `project`, like `LeaseItem::title`.
    pub title: String,
    pub created_by: String,
    pub edited_by: Option<String>,
    pub project: String,
    /// The holder's agent label; `None` for an unheld task (a PR reservation).
    pub owner: Option<String>,
    /// The other task's overlapping globs, declared by its holder or taken from its PR; not
    /// framed.
    pub paths: Vec<String>,
    /// The caller's files they overlap, as literal globs.
    pub yours: Vec<String>,
    /// `declared` and/or `pr`.
    pub sources: Vec<&'static str>,
    /// The open PR's number, when `sources` has `pr`.
    pub pr: Option<i64>,
    /// The branch to stack on: its open PR's head branch, else its recorded workspace
    /// branch; never a default branch.
    pub branch: Option<String>,
    /// Its open PR's number, whichever files that PR changes.
    pub open_pr: Option<i64>,
    /// `same_region` when its pushed branch changes the same code as a branch the
    /// committing session's tasks pushed (`regions` says where); `paths` while either has no
    /// pushed hunks. A same-file, different-code match is not listed.
    pub severity: &'static str,
    /// Where both change the same code ("lines 4–8 of `src/x.rs`").
    pub regions: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ReservationsCheckResponse {
    /// The project's key; `null` when the repository has no project on this server yet.
    pub project: Option<String>,
    pub checked: usize,
    pub skipped: usize,
    pub overlaps: Vec<CheckOverlap>,
    /// Short ids of the live tasks in this project the request's session holds (none without
    /// a session of this token): the guard warns when they are committed on `main`.
    pub held: Vec<String>,
    /// The branches whose PR a follow-up is fixing, held by a session other than the
    /// request's (one pusher per PR): the guard warns when they are committed or pushed.
    pub fixing: Vec<FixingBranch>,
}

#[derive(Debug, Serialize)]
pub struct FixingBranch {
    pub branch: String,
    /// The PR's repository, `owner/name`.
    pub repo: String,
    pub pr: i64,
    /// The follow-up's short id.
    pub followup: String,
    /// Its holder's label.
    pub agent: String,
    /// Whether the PR's head is in a fork (the stored snapshot's `cross_repository`): the
    /// guard then keeps a push to a remote other than `repo`.
    pub fork: bool,
}

/// The git guard's read-only check: the other live tasks in the repository's project whose
/// reservations (declared, or a linked open PR's files) overlap the staged files. Writes
/// nothing, renews nothing, creates no project, agent or session.
async fn reservations_check(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<ReservationsCheckRequest>,
) -> Result<Json<ReservationsCheckResponse>, ApiError> {
    let project = IdentityService::find_project(
        &*state.store,
        req.project_key.as_deref(),
        req.folder.as_deref(),
        &req.host,
    )
    .await
    .map_err(identity_error)?;
    let Some(project) = project else {
        return Ok(Json(ReservationsCheckResponse {
            project: None,
            checked: 0,
            skipped: 0,
            overlaps: Vec::new(),
            held: Vec::new(),
            fixing: Vec::new(),
        }));
    };
    let session = match req.session_id {
        Some(id) => IdentityService::load(&*state.store, id)
            .await
            .map_err(identity_error)?
            .filter(|r| r.session.token_id == token)
            .map(|r| r.session.id),
        None => None,
    };
    let check = state
        .tasks
        .check_files(project.id, &req.paths, session)
        .await
        .map_err(ApiError::internal)?;
    let mut labels = crate::mcp::Labels::new(&*state.store);
    let mut overlaps = Vec::with_capacity(check.overlaps.len());
    for o in check.overlaps {
        let (created_by, edited_by, project) = labels
            .title_frame(&o.task)
            .await
            .map_err(|_| ApiError::internal("cannot label an overlapping task"))?;
        let owner = match o.task.owner_agent_id {
            Some(a) => Some(
                labels
                    .agent(a)
                    .await
                    .map_err(|_| ApiError::internal("cannot label a task's holder"))?,
            ),
            None => None,
        };
        let sources = o.sources();
        let severity = o.severity_word();
        let regions = o.regions.iter().map(|r| r.describe()).collect();
        overlaps.push(CheckOverlap {
            task: o.task.id,
            short_id: crate::domain::short_id(o.task.id),
            title: o.task.title,
            created_by,
            edited_by,
            project,
            owner,
            paths: o.theirs,
            yours: o.mine,
            sources,
            pr: o.pr,
            branch: o.branch,
            open_pr: o.open_pr,
            severity,
            regions,
        });
    }
    let held = match session {
        Some(s) => state
            .tasks
            .held_by_session(project.id, s)
            .await
            .map_err(ApiError::internal)?
            .into_iter()
            .map(|t| crate::domain::short_id(t.id))
            .collect(),
        None => Vec::new(),
    };
    let claimed = state
        .store
        .list_tasks(&crate::store::TaskFilter {
            project: Some(project.id),
            status: Some(crate::domain::TaskStatus::Claimed),
            ..Default::default()
        })
        .await
        .map_err(ApiError::internal)?;
    let pushers =
        crate::service::delivery::followup::pushers(&*state.store, claimed, state.clock.now())
            .await
            .map_err(ApiError::internal)?;
    let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
    let mut fixing = Vec::new();
    for p in pushers {
        if p.followup.owner_session_id == session {
            continue;
        }
        let key = crate::store::PrKey {
            forge: "github".into(),
            host: host.clone(),
            repo_path: p.repo.to_ascii_lowercase(),
            number: p.number,
        };
        let fork = state
            .store
            .pr_snapshot(&key)
            .await
            .map_err(ApiError::internal)?
            .and_then(|s| s.snapshot.pointer("/change/cross_repository")?.as_bool())
            == Some(true);
        fixing.push(FixingBranch {
            followup: crate::domain::short_id(p.followup.id),
            branch: p.branch,
            repo: p.repo,
            pr: p.number,
            agent: p.agent,
            fork,
        });
    }
    Ok(Json(ReservationsCheckResponse {
        project: Some(project.key),
        checked: check.checked,
        skipped: check.skipped,
        overlaps,
        held,
        fixing,
    }))
}

#[derive(Debug, Deserialize)]
pub struct PushIntentRequest {
    pub session_id: SessionId,
    /// The GitHub host of the remote (`github.com` or a configured Enterprise host).
    pub host: String,
    /// The linked PR repository (`owner/name`) targeted by Git.
    pub repo: String,
    pub intents: Vec<PushIntent>,
}

#[derive(Debug, Deserialize)]
pub struct PushIntent {
    pub branch: String,
    pub head: String,
}

/// Records a short-lived intent from the installed pre-push guard. It is accepted only for a
/// task currently held by this authenticated session and an exact linked PR repo/branch.
async fn push_intent(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<PushIntentRequest>,
) -> Result<StatusCode, ApiError> {
    let caller = session_for(&state, token, req.session_id).await?;
    if req.intents.is_empty()
        || req.intents.len() > 16
        || req.intents.iter().any(|intent| {
            intent.branch.is_empty()
                || intent.branch.len() > 200
                || !matches!(intent.head.len(), 40 | 64)
                || !intent.head.bytes().all(|b| b.is_ascii_hexdigit())
        })
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid push intent",
        ));
    }
    let repo = crate::delivery::links::RepoRef::parse(&req.repo)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid push intent repository"))?
        .to_string();
    let Some(project) = caller.project else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "session has no project for this push intent",
        ));
    };
    let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
    if !req.host.eq_ignore_ascii_case(&host) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "push intent host does not match this server's GitHub host",
        ));
    }
    let now = state.clock.now();
    // A fleet run's session may hold a delivering task as well as claimed work.
    let mut tasks = Vec::new();
    for status in [
        TaskStatus::Planning,
        TaskStatus::Claimed,
        TaskStatus::Delivering,
    ] {
        let listed = state
            .store
            .list_tasks(&crate::store::TaskFilter {
                project: Some(project.id),
                status: Some(status),
                ..Default::default()
            })
            .await
            .map_err(ApiError::internal)?;
        tasks.extend(listed.into_iter().filter(|t| {
            t.owner_session_id == Some(caller.session.id)
                && t.lease_expires_at.is_some_and(|e| e > now)
        }));
    }
    let mut recorded = false;
    for task in tasks {
        let pr = if let Some(pr) = state
            .store
            .task_pr(task.id)
            .await
            .map_err(ApiError::internal)?
        {
            Some(pr)
        } else {
            crate::service::delivery::followup::pr_task(&*state.store, &task)
                .await
                .map_err(ApiError::internal)?
                .map(|(_, pr)| pr)
        };
        let Some(pr) = pr.filter(|pr| pr.number.is_some() && pr.repo.eq_ignore_ascii_case(&repo))
        else {
            continue;
        };
        let Some(intent) = req
            .intents
            .iter()
            .find(|intent| pr.head_ref.as_deref() == Some(intent.branch.as_str()))
        else {
            continue;
        };
        let key = crate::store::PrKey {
            forge: "github".into(),
            host: host.clone(),
            repo_path: pr.repo.to_ascii_lowercase(),
            number: pr.number.expect("filtered above"),
        };
        // One mark per (task, session, lease, head): a retried push refreshes its window
        // instead of adding a row. A retry inside the current window keeps its start, so a
        // webhook received in the first window still matches when it is worked later; a
        // retry after it expired starts a new window.
        let intent_head = format!(
            "intent:{}:{}:{}:{}",
            task.id, caller.session.id, task.lease_epoch, intent.head
        );
        let at = state
            .store
            .engine_marks(&key)
            .await
            .map_err(ApiError::internal)?
            .iter()
            .find(|m| {
                m.rule == crate::service::delivery::followup::PUSH_INTENT_RULE
                    && m.head_sha == intent_head
            })
            .and_then(|m| {
                let at = m.detail.get("at")?.as_i64()?;
                let expires = m.detail.get("expires_at")?.as_i64()?;
                (expires > now.unix_timestamp()).then_some(at)
            })
            .unwrap_or(now.unix_timestamp());
        let expires_at = now + crate::service::delivery::followup::PUSH_INTENT_TTL;
        let detail = serde_json::json!({
            "task_id": task.id,
            "session_id": caller.session.id,
            "lease_epoch": task.lease_epoch,
            "branch": intent.branch,
            "head": intent.head,
            "at": at,
            "expires_at": expires_at.unix_timestamp(),
        });
        let mark = crate::store::EngineMarkWrite {
            key: &key,
            head_sha: &intent_head,
            rule: crate::service::delivery::followup::PUSH_INTENT_RULE,
            detail: &detail,
            now,
        };
        if !state
            .store
            .put_engine_mark(&mark)
            .await
            .map_err(ApiError::internal)?
        {
            state
                .store
                .update_engine_mark(&mark)
                .await
                .map_err(ApiError::internal)?;
        }
        recorded = true;
    }
    if recorded {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(
            StatusCode::CONFLICT,
            "no held task matches the linked PR branch",
        ))
    }
}

// ---------------------------------------------------------------- worktree evidence

/// `GET /v1/worktree/evidence?project_key=&folder=&host=&short_id=…&branch=…&path=…`: for
/// `axl worktree cleanup`, the repository's project tasks the listed short ids name, whose
/// PR head is a listed branch, or whose workspace on `host` is a listed path or branch, each with its status, lease, last change, workspace
/// and PRs. Read-only. A session (`X-Axl-Session`) must be this token's and in that project;
/// without one, the enrolled machine must have a session in it.
async fn worktree_evidence(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Extension(crate::http::AuthKind(kind)): Extension<crate::http::AuthKind>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<Json<crate::shared::worktree::Evidence>, ApiError> {
    use crate::shared::worktree::{
        Evidence, EvidencePr, EvidenceTask, EvidenceWorkspace, MAX_NAMES,
    };
    let (mut project_key, mut folder, mut host) = (None, None, String::new());
    let (mut shorts, mut branches, mut paths) = (Vec::new(), Vec::new(), Vec::new());
    for (k, v) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        match &*k {
            "project_key" => project_key = Some(v.into_owned()),
            "folder" => folder = Some(v.into_owned()),
            "host" => host = v.into_owned(),
            "short_id" => shorts.push(v.into_owned()),
            "branch" => branches.push(v.into_owned()),
            "path" => paths.push(v.into_owned()),
            _ => {}
        }
    }
    if [shorts.len(), branches.len(), paths.len()]
        .iter()
        .any(|n| *n > MAX_NAMES)
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("at most {MAX_NAMES} each of short ids, branches and paths"),
        ));
    }
    let project = IdentityService::find_project(
        &*state.store,
        project_key.as_deref(),
        folder.as_deref(),
        &host,
    )
    .await
    .map_err(identity_error)?;
    let Some(project) = project else {
        return Ok(Json(Evidence::default()));
    };
    if headers.contains_key(crate::mcp::SESSION_HEADER) {
        let r = session_for(&state, token, named_session(None, &headers)?).await?;
        if r.project.as_ref().map(|p| p.id) != Some(project.id) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "project is outside the session's scope",
            ));
        }
    } else if !matches!(
        kind,
        crate::domain::TokenKind::Agent | crate::domain::TokenKind::Run
    ) || !IdentityService::machine_owns_project(&*state.store, project.id, token)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "the enrolled machine has no registered session in this project",
        ));
    }
    let repository = crate::shared::links::repo_of_key(&project.key).map(|r| r.to_string());
    let mut ids = Vec::new();
    for s in &shorts {
        if let Some(id) = state
            .store
            .task_by_short_id(project.id, &s.to_ascii_lowercase())
            .await
            .map_err(ApiError::internal)?
        {
            ids.push(id);
        }
    }
    // A task recording a listed branch at another path on this host is found too, so
    // cleanup sees it as a second claim on the branch.
    let at = paths
        .iter()
        .map(|p| (Some(p.as_str()), None))
        .chain(branches.iter().map(|b| (None, Some(b.as_str()))));
    for (path, branch) in at {
        ids.extend(
            state
                .store
                .tasks_at_workspace(project.id, &host, path, branch)
                .await
                .map_err(ApiError::internal)?,
        );
    }
    if let Some(repo) = &repository {
        for b in &branches {
            for pr in state
                .store
                .prs_by_branch(repo, b, crate::store::BranchSide::Head)
                .await
                .map_err(ApiError::internal)?
            {
                if pr.project_id == project.id {
                    ids.push(pr.task_id);
                }
            }
        }
    }
    ids.sort();
    ids.dedup();
    let now = state.clock.now();
    let mut tasks = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(t) = state.store.get_task(id).await.map_err(ApiError::internal)? else {
            continue;
        };
        if t.project_id != project.id {
            continue;
        }
        let workspace = state
            .store
            .task_workspace(id)
            .await
            .map_err(ApiError::internal)?
            .map(|w| EvidenceWorkspace {
                host: w.host,
                path: w.path,
                branch: w.branch,
            });
        let prs = state
            .store
            .task_prs(&[id])
            .await
            .map_err(ApiError::internal)?
            .into_iter()
            .map(|p| EvidencePr {
                repository: p.repo,
                number: p.number,
                branch: p.head_ref,
                head_sha: p.head_sha,
                merged: p.state == crate::domain::PrState::Merged,
            })
            .collect();
        let lease_live = !matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled)
            && t.owner_session_id.is_some()
            && t.lease_expires_at.is_none_or(|until| until > now);
        tasks.push(EvidenceTask {
            id: t.id.to_string(),
            short_id: crate::domain::short_id(t.id),
            status: t.status.as_str().to_string(),
            lease_live,
            last_activity_at: crate::mcp::timestamp(t.updated_at),
            workspace,
            prs,
        });
    }
    Ok(Json(Evidence {
        project: Some(project.key),
        repository,
        tasks,
    }))
}

// ---------------------------------------------------------------- settings

#[derive(Debug, Deserialize)]
pub struct SettingsQuery {
    /// A project key; without one, the owner's defaults.
    #[serde(default)]
    pub project: Option<String>,
}

/// The effective settings for `?project=<key>` (or the owner's defaults): each key's value,
/// source and whether this release enforces it. Read-only; only the UI writes settings.
pub(crate) async fn settings_get(
    State(state): State<AppState>,
    Query(q): Query<SettingsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = match q.project.as_deref().map(str::trim) {
        Some(key) if !key.is_empty() => Some(
            state
                .store
                .get_project_by_key(key)
                .await
                .map_err(ApiError::internal)?
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown project"))?,
        ),
        _ => None,
    };
    let effective =
        crate::service::settings::effective(&*state.store, project.as_ref().map(|p| p.id))
            .await
            .map_err(ApiError::internal)?;
    Ok(Json(serde_json::json!({
        "project": project.map(|p| ProjectView {
            key: p.key,
            display_name: p.display_name,
        }),
        "settings": effective.to_json(),
    })))
}

#[derive(Debug, Deserialize)]
struct ConfigValidateRequest {
    /// `workspace` validates `axle.toml`; `repo` validates `.axle/config.toml`.
    file: String,
    text: String,
    #[serde(default)]
    project: Option<String>,
}

/// Validate a config file using the server's registry of setting keys and references.
async fn config_validate(
    State(state): State<AppState>,
    Json(req): Json<ConfigValidateRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let file = match req.file.as_str() {
        "workspace" => crate::settings::ConfigFile::Workspace,
        "repo" => crate::settings::ConfigFile::Repo,
        _ => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "unknown config file kind",
            ));
        }
    };
    let project = match req.project.as_deref().map(str::trim) {
        // Validation must also work in a fresh checkout before its first session registers
        // the project. Without a registered project, project-independent references still
        // validate; project-specific references are rejected by `check_references`.
        Some(key) if !key.is_empty() => state
            .store
            .get_project_by_key(key)
            .await
            .map_err(ApiError::internal)?,
        _ => None,
    };
    let parsed = crate::service::config_files::validate(
        &*state.store,
        project.as_ref().map(|p| p.id),
        file,
        &req.text,
    )
    .await
    .map_err(ApiError::internal)?;
    match parsed {
        Ok(parsed) => Ok(Json(
            serde_json::json!({ "valid": true, "settings": parsed.settings, "lock": parsed.lock }),
        )),
        Err(errors) => Ok(Json(
            serde_json::json!({ "valid": false, "errors": errors }),
        )),
    }
}

/// What autonomy does and why not, per project (`?project=<key>` for one): the mode, its
/// state, holds in words, account limit readings, the API budget, the tasks it is nudging
/// and those waiting for an agent (offered and unclaimed, or not routed). Read-only.
pub(crate) async fn autonomy_get(
    State(state): State<AppState>,
    Query(q): Query<SettingsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let projects = match q.project.as_deref().map(str::trim) {
        Some(key) if !key.is_empty() => vec![
            state
                .store
                .get_project_by_key(key)
                .await
                .map_err(ApiError::internal)?
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown project"))?,
        ],
        _ => state
            .store
            .list_projects()
            .await
            .map_err(ApiError::internal)?,
    };
    let now = state.clock.now();
    let mut out = Vec::with_capacity(projects.len());
    for p in projects {
        let mut s = state
            .autonomy
            .status(p.id)
            .await
            .map_err(ApiError::internal)?;
        crate::service::wake::add_unrouted(&*state.store, p.id, &mut s.not_offered, now)
            .await
            .map_err(ApiError::internal)?;
        out.push(autonomy_json(&p, &s, now));
    }
    Ok(Json(serde_json::json!({ "projects": out })))
}

fn autonomy_json(
    p: &crate::domain::Project,
    s: &crate::service::autonomy::ProjectStatus,
    now: time::OffsetDateTime,
) -> serde_json::Value {
    use crate::service::autonomy::limits;
    use serde_json::json;
    use time::format_description::well_known::Rfc3339;
    let ts = |t: time::OffsetDateTime| t.format(&Rfc3339).ok();
    let budget = |b: &crate::service::autonomy::ApiBudget| {
        json!({
            "spent_micros": b.spent_micros,
            "limit_micros": b.limit_micros,
            "unpriced": b.unpriced,
        })
    };
    let accounts: Vec<_> = s
        .accounts
        .iter()
        .map(|a| {
            let mut rows = limits::newest(&a.limits);
            rows.sort_by_key(|l| l.window.minutes);
            json!({
                "label": a.label,
                "host": a.key.host,
                "harness": a.key.harness,
                "plan": rows.iter().find_map(|l| l.plan.clone()),
                "line": a.line,
                "holding": a.verdict.holds(),
                "windows": rows.iter().map(|l| json!({
                    "kind": limits::classify(l.window.minutes).label(),
                    "used_percent": l.window.used_percent,
                    "resets_at": l.window.resets_at.and_then(ts),
                    "observed_at": ts(l.observed_at),
                    "usable": limits::usable(l, now),
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "project": ProjectView {
            key: p.key.clone(),
            display_name: p.display_name.clone(),
        },
        "mode": s.mode.as_str(),
        "state": s.state().as_str(),
        "holds": s.hold_sentences(),
        "accounts": accounts,
        "api_budget": budget(&s.api_budget),
        "api_budget_all": s.api_budget_all.as_ref().map(budget),
        "nudging": s.nudging.iter().map(|n| json!({
            "task": n.task.id,
            "short_id": crate::domain::short_id(n.task.id),
            "nudge": n.nudge,
            "of": n.of,
            "next_at": n.next_at.and_then(ts),
        })).collect::<Vec<_>>(),
        "not_offered": s.not_offered.iter().map(|(t, why)| json!({
            "task": t.id,
            "short_id": crate::domain::short_id(t.id),
            "why": why,
        })).collect::<Vec<_>>(),
    })
}

/// Revokes the calling token (`axl logout --revoke`); no other token is touched.
async fn revoke_self(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
) -> Result<Response, ApiError> {
    state.auth.revoke(token).await.map_err(ApiError::internal)?;
    Ok(super::enroll::no_store(Json(serde_json::json!({ "revoked": true })).into_response()).await)
}

// ---------------------------------------------------------------- register

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub session_id: SessionId,
    pub host: String,
    pub harness: String,
    #[serde(default)]
    pub project_key: Option<String>,
    /// The bridge's folder hash (see `bridge::project::folder_hash`).
    #[serde(default)]
    pub folder: Option<String>,
    /// The harness process the bridge runs under (session handoff: re-keys the work of a
    /// session that consumed a handoff from the same process). Older bridges omit it.
    #[serde(default)]
    pub harness_pid: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct ProjectView {
    pub key: String,
    pub display_name: String,
}

#[derive(Debug, Serialize)]
pub struct RegisterResponse {
    pub session_id: SessionId,
    pub agent_id: AgentId,
    pub project: Option<ProjectView>,
}

async fn register(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<RegisterRequest>,
) -> Result<Json<RegisterResponse>, ApiError> {
    let r = IdentityService::resolve(
        &*state.store,
        &*state.clock,
        IdentityInput {
            project_key: req.project_key,
            folder: req.folder,
            host: req.host,
            harness: req.harness,
            session: req.session_id,
            token,
        },
    )
    .await
    .map_err(identity_error)?;
    // The registration has committed: a re-key error is logged, never a failed register.
    if let Err(e) = state.handoff.on_register(&r, req.harness_pid).await {
        eprintln!("axl: handoff re-key at register failed: {e}");
    }
    // A (re)registered session may have just taken over work: its next request writes.
    state.throttle.forget(r.session.id);
    Ok(Json(RegisterResponse {
        session_id: r.session.id,
        agent_id: r.agent.id,
        project: r.project.map(|p| ProjectView {
            key: p.key,
            display_name: p.display_name,
        }),
    }))
}

fn identity_error(e: IdentityError) -> ApiError {
    match e {
        IdentityError::Missing(_) | IdentityError::Invalid { .. } => {
            ApiError::new(StatusCode::BAD_REQUEST, e.to_string())
        }
        IdentityError::SessionAgentMismatch { .. } => {
            ApiError::new(StatusCode::CONFLICT, e.to_string())
        }
        IdentityError::SessionTokenMismatch { .. } => {
            ApiError::new(StatusCode::FORBIDDEN, e.to_string())
        }
        IdentityError::Store(e) => ApiError::internal(e),
    }
}

/// The registered session `id`, which must belong to `token`.
pub(super) async fn session_for(
    state: &AppState,
    token: crate::domain::TokenId,
    id: SessionId,
) -> Result<Resolved, ApiError> {
    let r = IdentityService::load(&*state.store, id)
        .await
        .map_err(identity_error)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown session"))?;
    if r.session.token_id != token {
        return Err(identity_error(IdentityError::SessionTokenMismatch {
            session: id,
        }));
    }
    Ok(r)
}

// ---------------------------------------------------------------- project

/// The session's home project, for the SessionStart hook: `null` with no project.
#[derive(Debug, Serialize)]
pub struct SessionProject {
    pub key: String,
    pub display_name: String,
    /// The machine, for a local project (a folder without a git remote).
    pub local_host: Option<String>,
    /// The git key the folder now has, until the human moves the project to it.
    pub adopt_key: Option<String>,
}

async fn session_project(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<SessionQuery>,
) -> Result<Json<Option<SessionProject>>, ApiError> {
    let r = session_for(&state, token, named_session(q.session, &headers)?).await?;
    Ok(Json(r.project.map(|p| SessionProject {
        key: p.key,
        display_name: p.display_name,
        local_host: p.local_host,
        adopt_key: p.adopt_key,
    })))
}

// ---------------------------------------------------------------- context

/// The agent instructions the session's project composes (`service::context`), for the
/// SessionStart hook: `{instructions, bundle_rev}` with the rev as a strong ETag, or `304`
/// when `If-None-Match` names it. Either way the session row records the rev. With
/// `X-Axl-Skills: mcp` the skills the MCP Skills extension serves are left out.
async fn session_context(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<SessionQuery>,
) -> Result<Response, ApiError> {
    use crate::service::context;
    let r = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let effective = settings::effective(&*state.store, r.project.as_ref().map(|p| p.id))
        .await
        .map_err(ApiError::internal)?;
    let mut skills = state
        .session_skills(r.project.as_ref())
        .await
        .map_err(ApiError::internal)?;
    if headers
        .get(crate::shared::protocol::SKILLS_HEADER)
        .is_some_and(|v| v == "mcp")
    {
        // The hook's harness lists these itself (`skills/list`), as `whoami` does.
        skills
            .skills
            .retain(|x| crate::mcp::skills::skill(x).is_none());
    }
    let asks = crate::service::plugin_asks::for_session(
        &*state.store,
        &r.agent.host,
        &r.agent.harness,
        r.project.as_ref(),
        Some(r.session.started_at),
        state.clock.now(),
    )
    .await
    .map_err(ApiError::internal)?;
    let section = crate::service::plugin_asks::section(&asks);
    let c = context::compose_with(&effective, &skills, section.as_deref());
    context::record(&*state.store, &r.session, &c)
        .await
        .map_err(ApiError::internal)?;
    let etag = format!("\"{}\"", c.bundle_rev);
    let matched = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .map(|t| t.trim().trim_start_matches("W/"))
                .any(|t| t == etag || t == "*")
        });
    let mut res = if matched {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(c).into_response()
    };
    let h = res.headers_mut();
    h.insert(
        axum::http::header::ETAG,
        axum::http::HeaderValue::from_str(&etag).map_err(ApiError::internal)?,
    );
    h.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    Ok(res)
}

// ---------------------------------------------------------------- usage

/// Stores a session's token-usage records. The body is read by hand so an oversize one is a
/// 400 like the other envelope errors. Not a heartbeat: renews no lease, publishes no event.
async fn usage(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    body: axum::body::Body,
) -> Result<Json<IngestOutcome>, ApiError> {
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "body over 256 KB"))?;
    let report: UsageReport = serde_json::from_slice(&bytes)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("bad request: {e}")))?;
    if report.records.len() > MAX_RECORDS {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "more than 500 records",
        ));
    }
    let r = session_for(&state, token, report.session_id).await?;
    match state.usage.ingest(&r, &report).await {
        Ok(outcome) => Ok(Json(outcome)),
        Err(UsageError::Envelope(m)) => Err(ApiError::new(StatusCode::BAD_REQUEST, m)),
        Err(UsageError::Store(e)) => Err(ApiError::internal(e)),
    }
}

/// What `POST /v1/limits` wrote.
#[derive(Debug, Serialize)]
pub struct LimitsWritten {
    /// Window rows written (0 when the stored reading is as new or newer).
    pub written: u32,
}

/// Fresh account usage for the calling session, including low windows for rearming.
async fn usage_warnings(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<SessionQuery>,
) -> Result<Json<Option<crate::service::autonomy::limits::UsageWarningSnapshot>>, ApiError> {
    let session = named_session(q.session, &headers)?;
    let caller = session_for(&state, token, session).await?;
    let billing = state
        .store
        .session_billing(&[session])
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .find_map(|(id, billing)| (id == session).then_some(billing));
    if billing == Some(crate::domain::Billing::Api) {
        return Ok(Json(None));
    }
    let binding = state
        .store
        .session_accounts(&[session])
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .find_map(|(id, key)| (id == session).then_some(key));
    let rows = state
        .store
        .account_limits(Some(&caller.agent.host))
        .await
        .map_err(ApiError::internal)?;
    // `account_limits` stores only harness-reported limits. Retain its source/harness
    // validation here as a defense against legacy or malformed rows; API billing is separate.
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|row| {
            row.key.harness == caller.agent.harness
                && binding.as_ref().is_none_or(|key| &row.key == key)
                && crate::usage::limits::source_fits(row.source, &row.key.harness)
        })
        .collect();
    let effective =
        crate::service::settings::effective(&*state.store, caller.project.as_ref().map(|p| p.id))
            .await
            .map_err(ApiError::internal)?;
    let now = state.clock.now();
    let snapshot = crate::service::autonomy::limits::usage_warning_snapshot(
        &rows,
        effective.autonomy().limit_percent,
        now,
        |at| state.clock.local_offset(at),
    );
    Ok(Json(snapshot))
}

/// Stores a harness rate-limit reading of the calling session (its own host and harness
/// only), for autonomy's subscription gate. Not a heartbeat.
async fn limits(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    body: axum::body::Body,
) -> Result<Json<LimitsWritten>, ApiError> {
    let bytes = axum::body::to_bytes(body, crate::usage::limits::MAX_BODY_BYTES)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "body over 8 KB"))?;
    let wire: crate::usage::limits::WireLimits = serde_json::from_slice(&bytes)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("bad request: {e}")))?;
    let r = session_for(&state, token, wire.session_id).await?;
    match state.usage.ingest_limits(&r, &wire).await {
        Ok(written) => Ok(Json(LimitsWritten { written })),
        Err(UsageError::Envelope(m)) => Err(ApiError::new(StatusCode::BAD_REQUEST, m)),
        Err(UsageError::Store(e)) => Err(ApiError::internal(e)),
    }
}

/// `POST /v1/models`: the models the calling session's harness reports it can run.
#[derive(Debug, Deserialize)]
pub struct ModelsReport {
    pub session_id: SessionId,
    /// When given, must be the session's own harness.
    #[serde(default)]
    pub harness: Option<String>,
    pub models: Vec<crate::store::ReportedModel>,
}

/// Stores the models the calling session's harness reports (Codex `model/list`, Claude
/// Code's initialize) on its agent, for `work.planning_model`'s "best". Entries that are not
/// fit to show are dropped; at most `MAX_REPORTED_MODELS` are kept.
async fn models(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(report): Json<ModelsReport>,
) -> Result<StatusCode, ApiError> {
    let r = session_for(&state, token, report.session_id).await?;
    if report
        .harness
        .as_deref()
        .is_some_and(|h| h != r.agent.harness)
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "harness must be the session's own",
        ));
    }
    let models: Vec<_> = report
        .models
        .into_iter()
        .filter(crate::store::ReportedModel::valid)
        .take(crate::store::MAX_REPORTED_MODELS)
        .collect();
    state
        .store
        .put_agent_models(r.agent.id, &models, state.clock.now())
        .await
        .map_err(ApiError::internal)?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- heartbeat

#[derive(Debug, Deserialize)]
pub struct HeartbeatRequest {
    pub session_id: SessionId,
    /// The bridge's view of the turn (from the hooks' turn file); older bridges omit it.
    #[serde(default)]
    pub turn_state: Option<TurnState>,
    /// When the hooks wrote that turn state (RFC 3339, the agent machine's clock), so an old
    /// one cannot undo a newer report; older bridges omit it, and a malformed one is ignored.
    #[serde(default)]
    pub turn_state_at: Option<String>,
    /// How Axle can wake this session, as the bridge last checked; older bridges omit it.
    #[serde(default)]
    pub wake_channel: Option<WakeChannel>,
    /// The terminal pane the bridge found its harness in (session handoff); older bridges,
    /// and bridges outside herdr and tmux, omit it.
    #[serde(default)]
    pub driver: Option<ResumeLocator>,
    /// Whether that pane's driver can run here.
    #[serde(default)]
    pub driver_usable: Option<bool>,
    /// `false`: the caller reads no `unread` or `leases`, so a Postgres server skips those
    /// reads (and the agent and project lookups behind them). Absent means `true`.
    #[serde(default)]
    pub summary: Option<bool>,
    /// The bridge found recent activity in this session's local git worktree.
    #[serde(default)]
    pub workspace_live: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct HeartbeatResponse {
    /// Absent when a Postgres server skipped the summary the request declined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<u32>,
    /// Tasks this session holds (`planning`, `claimed`, `blocked` or `review`); absent like
    /// `unread`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leases: Option<Vec<TaskId>>,
}

async fn heartbeat(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<HeartbeatRequest>,
) -> Result<Json<HeartbeatResponse>, ApiError> {
    if req.wake_channel == Some(WakeChannel::Extension) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "extension wake channels are not writable in this release",
        ));
    }
    let trim = state.config.trims_heartbeats();
    // Postgres mode, a bridge that reads no summary: the session row alone (its token and
    // its stored report), not its agent and project.
    let lean = trim && req.summary == Some(false);
    let (session, caller) = if lean {
        (own_session(&state, token, req.session_id).await?, None)
    } else {
        let r = session_for(&state, token, req.session_id).await?;
        (r.session.clone(), Some(r))
    };
    let id = session.id;
    // Presence is written at most every 30 s per session (45 s in Postgres mode).
    state
        .record_heartbeat(id, req.workspace_live == Some(true))
        .await
        .map_err(ApiError::internal)?;
    let channel = with_receiver(&state, id, req.wake_channel).await;
    // Postgres mode: a beat that repeats what the session row already holds, and what this
    // process last wrote for it, changes nothing; the wake and handoff tickers do the
    // routing such a repeat would trigger (every 15 s). Any change writes at once.
    let reported_at = report_time(req.turn_state_at.as_deref());
    let fingerprint = trim.then(|| beat_fingerprint(&req, channel));
    let need = match fingerprint {
        Some(f) if beat_repeats_row(&session, req.turn_state, channel) => {
            state.throttle.beat_report(id, f, reported_at)
        }
        _ => BeatReport::Full,
    };
    match need {
        BeatReport::Skip => {}
        BeatReport::Time => {
            // The same state with a newer report time: write the time alone (the store's
            // ordering guard needs it to refuse an older, delayed report), no routing.
            if let (Some(at), Some(turn)) = (reported_at, req.turn_state) {
                match state.wake.on_turn_time(id, turn, at).await {
                    Ok(()) => state.throttle.report_time_written(id, at),
                    Err(e) => eprintln!("axl: recording a heartbeat's turn time failed: {e}"),
                }
            }
        }
        BeatReport::Full => {
            let mut written = true;
            // After the touch, so an idle report can place queued work on this (now live)
            // session. The heartbeat has already committed: a routing error is logged, never
            // a failed beat.
            if let Err(e) = state
                .wake
                .on_turn_report(id, req.turn_state, channel, reported_at)
                .await
            {
                written = false;
                eprintln!("axl: wake routing after a heartbeat failed: {e}");
            }
            if req.driver.is_some() || req.driver_usable.is_some() {
                let report = crate::store::RuntimeReport {
                    driver: req.driver.as_ref().map(|d| Some(d.driver)),
                    pane_id: req.driver.as_ref().map(|d| Some(d.pane_id.as_str())),
                    driver_usable: req.driver_usable,
                    ..crate::store::RuntimeReport::empty(id, state.clock.now())
                };
                if let Err(e) = state.store.record_runtime(&report).await {
                    written = false;
                    eprintln!("axl: recording the pane driver failed: {e}");
                }
            }
            if let Err(e) = state.handoff.on_turn(id, req.turn_state).await {
                // Not recorded as written: the next beat runs the handoff step again.
                written = false;
                eprintln!("axl: handoff after a heartbeat failed: {e}");
            }
            match (fingerprint, written) {
                (Some(f), true) => state.throttle.report_written(id, f, reported_at),
                // Forget the last written report too: the row may match it now, and the
                // failed step must run again on the next beat.
                (Some(_), false) => state.throttle.report_failed(id),
                (None, _) => {}
            }
        }
    }
    let Some(r) = caller else {
        return Ok(Json(HeartbeatResponse {
            unread: None,
            leases: None,
        }));
    };
    let unread = state
        .messages
        .unread_count(&r)
        .await
        .map_err(ApiError::internal)?;
    let leases = held(&state, &r).await?.into_iter().map(|t| t.id).collect();
    Ok(Json(HeartbeatResponse {
        unread: Some(unread),
        leases: Some(leases),
    }))
}

/// The registered session `id`, which must belong to `token`: [`session_for`] without the
/// agent and project reads.
async fn own_session(
    state: &AppState,
    token: crate::domain::TokenId,
    id: SessionId,
) -> Result<crate::domain::Session, ApiError> {
    let s = state
        .store
        .get_session(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown session"))?;
    if s.token_id != token {
        return Err(identity_error(IdentityError::SessionTokenMismatch {
            session: id,
        }));
    }
    Ok(s)
}

/// What a heartbeat reports about its session (turn state, wake channel as recorded, pane
/// driver), hashed: two beats with the same fingerprint would write the same values. The
/// report's time is left out: a newer one alone is written without the rest
/// ([`BeatReport::Time`]), so a bridge that stamps each beat costs one write, not a full report.
fn beat_fingerprint(req: &HeartbeatRequest, channel: Option<WakeChannel>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    req.turn_state.map(|t| t.as_str()).hash(&mut h);
    channel.map(|c| c.as_str()).hash(&mut h);
    req.driver
        .as_ref()
        .map(|d| (d.driver.as_str(), d.pane_id.as_str()))
        .hash(&mut h);
    req.driver_usable.hash(&mut h);
    h.finish()
}

/// Whether writing this beat's turn report would leave session row `s` as it is: the same
/// turn state and wake channel (or none reported), and no wake reservation a busy report
/// would clear (and mark delivered). A reservation is only ever made on an idle row, so one
/// made after this read of a busy row means the row went idle meanwhile: the next busy beat
/// then differs from it and is written in full (as is the hook's own busy report).
fn beat_repeats_row(
    s: &crate::domain::Session,
    turn: Option<TurnState>,
    channel: Option<WakeChannel>,
) -> bool {
    let reservation_cleared_by_busy =
        turn == Some(TurnState::Busy) && s.wake_until.is_some() && s.wake_task_id.is_none();
    turn.is_none_or(|t| t == s.turn_state)
        && channel.is_none_or(|c| c == s.wake_channel)
        && !reservation_cleared_by_busy
}

// ---------------------------------------------------------------- turn

#[derive(Debug, Deserialize)]
pub struct TurnRequest {
    pub session_id: SessionId,
    pub state: TurnState,
    /// When the hook made the report (RFC 3339, the agent machine's clock); older hooks omit
    /// it, and a malformed one is ignored.
    #[serde(default)]
    pub at: Option<String>,
}

/// A client's report time, RFC 3339; anything else is treated as absent.
fn report_time(at: Option<&str>) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(at?, &time::format_description::well_known::Rfc3339).ok()
}

/// A hook's turn report: records the state and, going idle, tries to place queued work
/// (going busy marks a delivered wake). `204` with no body.
async fn turn(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<TurnRequest>,
) -> Result<StatusCode, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    state
        .wake
        .on_turn_report(
            r.session.id,
            Some(req.state),
            None,
            report_time(req.at.as_deref()),
        )
        .await
        .map_err(ApiError::internal)?;
    if let Err(e) = state.handoff.on_turn(r.session.id, Some(req.state)).await {
        eprintln!("axl: handoff after a turn report failed: {e}");
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- activity

#[derive(Debug, Deserialize)]
pub struct ActivityRequest {
    pub session_id: SessionId,
    #[serde(flatten)]
    pub activity: crate::service::delegations::HookActivity,
}

/// One hook event (`axl hook`): a heartbeat that counts as activity (the session's last tool
/// call, so its `claimed` and `planning` leases renew even while it works without calling
/// an Axle tool), then what the event says about the session's delegations. `204`.
async fn activity(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<ActivityRequest>,
) -> Result<StatusCode, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    state
        .record_activity(r.session.id)
        .await
        .map_err(ApiError::internal)?;
    crate::service::delegations::DelegationService::record(
        &*state.store,
        &*state.clock,
        &r,
        &req.activity,
    )
    .await
    .map_err(ApiError::internal)?;
    // The harness is compacting: a handoff not yet reset loses the race (session handoff).
    if req.activity.event == crate::service::delegations::HookEvent::PreCompact {
        state
            .handoff
            .on_pre_compact(r.session.id)
            .await
            .map_err(ApiError::internal)?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct WakeResultRequest {
    pub session_id: SessionId,
    #[serde(default)]
    pub task_id: Option<TaskId>,
    pub outcome: WakeOutcome,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WakeValidateRequest {
    pub session_id: SessionId,
    pub wake_id: String,
}

/// Whether the caller's autonomy wake id still names a live session reservation.
async fn wake_validate(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<WakeValidateRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    let valid = state
        .wake
        .validate_autonomy_wake(r.session.id, &req.wake_id)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(serde_json::json!({ "valid": valid })))
}

/// Longest outcome detail kept, in characters.
const WAKE_DETAIL_MAX: usize = 500;

/// A bridge's report of what its adapter did with a wake. Only the named session's own
/// token may report for it, and only what a bridge can observe (`sent`, `held`, `refused`,
/// `failed`). `204` with no body.
async fn wake_result(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<WakeResultRequest>,
) -> Result<StatusCode, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    if !matches!(
        req.outcome,
        WakeOutcome::Sent | WakeOutcome::Held | WakeOutcome::Refused | WakeOutcome::Failed
    ) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "a bridge reports sent, held, refused or failed",
        ));
    }
    let detail = req
        .detail
        .map(|d| d.chars().take(WAKE_DETAIL_MAX).collect::<String>());
    let accepted = state
        .wake
        .report(r.session.id, req.task_id, req.outcome, detail)
        .await
        .map_err(ApiError::internal)?;
    if !accepted {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "this session was not woken for that task",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Longest lease a watcher may ask for, and the shortest; `ttl_s` is clamped into it.
const RECEIVER_TTL_MAX: u64 = 120;
const RECEIVER_TTL_MIN: u64 = 5;
/// Longest receiver id kept, in bytes.
const RECEIVER_ID_MAX: usize = 128;

#[derive(Debug, Deserialize)]
pub struct ReceiverRequest {
    pub session_id: SessionId,
    pub receiver_id: String,
    #[serde(default = "default_receiver_ttl")]
    pub ttl_s: u64,
    #[serde(default)]
    pub replace: bool,
}

fn default_receiver_ttl() -> u64 {
    30
}

#[derive(Debug, Serialize)]
pub struct ReceiverResponse {
    /// True when the caller holds the lease now.
    pub held: bool,
    /// Seconds until the holder's lease ends, unless renewed.
    pub ttl_s: i64,
}

/// Claims or renews the session's receiver lease for an `axl watch` process (harness
/// adapters design, "Receiver lease"), stored on the session row. Only the session's own
/// token may claim it. `409` when another receiver holds an unexpired lease.
async fn receiver(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<ReceiverRequest>,
) -> Result<Response, ApiError> {
    use crate::service::receiver::{ClaimReceiver, ReceiverClaim};
    let r = session_for(&state, token, req.session_id).await?;
    let id = req.receiver_id.trim();
    if id.is_empty() || id.len() > RECEIVER_ID_MAX {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "receiver_id must be 1 to 128 bytes",
        ));
    }
    let now = state.clock.now();
    let ttl = req.ttl_s.clamp(RECEIVER_TTL_MIN, RECEIVER_TTL_MAX);
    let claim = ClaimReceiver {
        session: r.session.id,
        receiver: id.to_string(),
        until: now + time::Duration::seconds(ttl as i64),
        replace: req.replace,
        now,
    };
    let left = |until: time::OffsetDateTime| (until - now).whole_seconds();
    let claimed = state
        .receivers
        .claim(claim)
        .await
        .map_err(ApiError::internal)?;
    // The bridge cannot see a watcher, so its session may still say `none`: the lease is
    // what makes it wakeable now (a channel the bridge found itself is kept).
    if matches!(claimed, ReceiverClaim::Held { .. })
        && r.session.wake_channel == WakeChannel::None
        && let Err(e) = state
            .wake
            .on_turn_report(r.session.id, None, Some(WakeChannel::Monitor), None)
            .await
    {
        eprintln!("axl: recording the monitor channel failed: {e}");
    }
    Ok(match claimed {
        ReceiverClaim::Held { until } => Json(ReceiverResponse {
            held: true,
            ttl_s: left(until),
        })
        .into_response(),
        ReceiverClaim::Taken { until, .. } => (
            StatusCode::CONFLICT,
            Json(ReceiverResponse {
                held: false,
                ttl_s: left(until),
            }),
        )
            .into_response(),
    })
}

#[derive(Debug, Deserialize)]
pub struct ReleaseRequest {
    pub session_id: SessionId,
    pub receiver_id: String,
}

/// Gives a session's receiver lease up (`axl watch` exiting cleanly). It clears the lease
/// only while the caller's `receiver_id` holds it, so a watcher that was taken over never
/// clears its successor's claim; a `monitor` wake channel falls back to `none`.
/// `200 {"released": bool}`.
async fn release_receiver(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<ReleaseRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    let released = state
        .receivers
        .release(r.session.id, req.receiver_id.trim())
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(serde_json::json!({ "released": released })))
}

#[derive(Debug, Deserialize)]
pub struct PendingRequest {
    pub session_id: SessionId,
    pub receiver_id: String,
    /// The newest message the watcher has already accounted for; absent on its first call.
    #[serde(default)]
    pub after: Option<MessageId>,
}

#[derive(Debug, Serialize)]
pub struct PendingResponse {
    pub wake: bool,
    pub count: u32,
    pub newer: u32,
    pub held: u32,
    pub cursor: Option<MessageId>,
}

/// An `axl watch` reconciling after a gap in its event stream: whether direct mail newer
/// than `after` would wake the session now, by the router's own rules
/// (`WakeService::receiver_pending`). Only the live holder of the session's receiver lease
/// may ask: `409 {"wake": false}` otherwise, so a watcher that lost its lease prints nothing.
async fn receiver_pending(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<PendingRequest>,
) -> Result<Response, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    let holds = state
        .receivers
        .holds(r.session.id, req.receiver_id.trim(), state.clock.now())
        .await
        .map_err(ApiError::internal)?;
    if !holds {
        return Ok((
            StatusCode::CONFLICT,
            Json(PendingResponse {
                wake: false,
                count: 0,
                newer: 0,
                held: 0,
                cursor: req.after,
            }),
        )
            .into_response());
    }
    let p = state
        .wake
        .receiver_pending(r.session.id, req.after)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(PendingResponse {
        wake: p.wake,
        count: p.count,
        newer: p.newer,
        held: p.held,
        cursor: p.cursor,
    })
    .into_response())
}

#[derive(Debug, Deserialize)]
pub struct WakePendingRequest {
    pub session_id: SessionId,
    /// Mail newer than this message counts. An id that names no message (a bridge makes one
    /// up from a time) counts by its UUIDv7 time; absent, all undelivered direct mail does.
    #[serde(default)]
    pub after: Option<MessageId>,
}

/// A bridge reconciling after an in-place switch or a reconnect: whether direct mail newer
/// than `after` would wake the session now, by the router's own rules
/// (`WakeService::receiver_pending`). The session's own token may ask, with no receiver
/// lease: the bridge delivers its wakes itself. Reads only.
async fn wake_pending(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<WakePendingRequest>,
) -> Result<Json<PendingResponse>, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    let p = state
        .wake
        .receiver_pending(r.session.id, req.after)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(PendingResponse {
        wake: p.wake,
        count: p.count,
        newer: p.newer,
        held: p.held,
        cursor: p.cursor,
    }))
}

/// The wake channel a heartbeat records: a live receiver lease (an `axl watch`) makes a
/// session the bridge reports as `none` wakeable as `monitor`, since the bridge cannot see
/// the watcher. Once the lease lapses, the bridge's own report stands again.
async fn with_receiver(
    state: &AppState,
    session: SessionId,
    reported: Option<WakeChannel>,
) -> Option<WakeChannel> {
    if reported != Some(WakeChannel::None) {
        return reported;
    }
    match state.receivers.live(session, state.clock.now()).await {
        Ok(true) => Some(WakeChannel::Monitor),
        _ => reported,
    }
}

#[derive(Debug, Serialize)]
pub struct SessionState {
    pub session_id: SessionId,
    pub wake_channel: WakeChannel,
    pub turn_state: TurnState,
}

/// The session's local review gate, as `whoami` returns it (`review_local`), for the `ask`
/// rules of `axl check`.
async fn review_local(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<SessionQuery>,
) -> Result<Json<crate::service::review_local::ReviewLocal>, ApiError> {
    let r = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let effective =
        crate::service::settings::effective(&*state.store, r.project.as_ref().map(|p| p.id))
            .await
            .map_err(ApiError::internal)?;
    let now = state.clock.now();
    crate::service::review_local::review_local(
        &*state.store,
        &effective,
        &r.agent.harness,
        &r.agent.host,
        r.session.id,
        now,
        state.clock.local_offset(now),
    )
    .await
    .map(Json)
    .map_err(ApiError::internal)
}

/// One session's wake channel and turn state, for `axl status`.
async fn session_state(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<SessionQuery>,
) -> Result<Json<SessionState>, ApiError> {
    let r = session_for(&state, token, named_session(q.session, &headers)?).await?;
    Ok(Json(SessionState {
        session_id: r.session.id,
        wake_channel: r.session.wake_channel,
        turn_state: r.session.turn_state,
    }))
}

/// The tasks this session holds (`planning`, `claimed`, `blocked` or `review`).
async fn held(state: &AppState, r: &Resolved) -> Result<Vec<crate::domain::Task>, ApiError> {
    let list = || async {
        state
            .tasks
            .list(TaskFilter {
                owner: Some(r.agent.id),
                ..TaskFilter::default()
            })
            .await
            .map_err(ApiError::internal)
    };
    let mut tasks = list().await?;
    // Tasks its agent holds through a session that ended move to this live one first.
    if !state
        .wake
        .adopt_orphans_among(r.session.id, &tasks)
        .await
        .map_err(ApiError::internal)?
        .is_empty()
    {
        tasks = list().await?;
    }
    Ok(tasks
        .into_iter()
        .filter(|t| {
            t.owner_session_id == Some(r.session.id)
                && matches!(
                    t.status,
                    TaskStatus::Planning
                        | TaskStatus::Claimed
                        | TaskStatus::Blocked
                        | TaskStatus::Review
                )
        })
        .collect())
}

// ---------------------------------------------------------------- leases

#[derive(Debug, Serialize)]
pub struct LeaseItem {
    pub id: TaskId,
    /// Peer-written and not framed: clients frame it with the three labels below, the way
    /// the MCP tools frame task titles.
    pub title: String,
    pub status: TaskStatus,
    /// `low`, `normal`, `high` or `urgent`.
    pub priority: Priority,
    /// `human` or the author's agent label.
    pub created_by: String,
    /// Who last replaced the title, when that is not its author.
    pub edited_by: Option<String>,
    /// The task's project key.
    pub project: String,
    /// Host that recorded the task workspace, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_host: Option<String>,
    /// Recorded worktree or workspace path, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
}

/// The tasks this session holds, with titles, for the hooks. A plain read: unlike the
/// heartbeat it renews nothing.
async fn leases(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<SessionQuery>,
) -> Result<Json<Vec<LeaseItem>>, ApiError> {
    let r = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let mut labels = crate::mcp::Labels::new(&*state.store);
    let mut out = Vec::new();
    for t in held(&state, &r).await? {
        let (created_by, edited_by, project) = labels
            .title_frame(&t)
            .await
            .map_err(|_| ApiError::internal("cannot label a held task"))?;
        let workspace = state
            .store
            .task_workspace(t.id)
            .await
            .map_err(ApiError::internal)?;
        out.push(LeaseItem {
            id: t.id,
            title: t.title,
            status: t.status,
            priority: t.priority,
            created_by,
            edited_by,
            project,
            workspace_host: workspace.as_ref().map(|w| w.host.clone()),
            workspace_path: workspace.map(|w| w.path),
        });
    }
    Ok(Json(out))
}

// ---------------------------------------------------------------- workspace and resume

/// At most this many held tasks get a resume entry; the rest are counted.
pub const RESUME_MAX: usize = 10;
/// Thread messages read (newest first) when looking for a task's last progress post.
const LAST_POST_PAGE: u32 = 20;
/// Longest last-post body returned, in characters.
const LAST_POST_CHARS: usize = 300;

#[derive(Debug, Deserialize)]
pub struct WorkspaceRequest {
    pub session_id: SessionId,
    #[serde(flatten)]
    pub workspace: crate::bridge::workspace::Detected,
}

/// The session's workspace as its hook reports it (the PreCompact hook), recorded on the
/// tasks it holds like the bridge's headers. Not a heartbeat. `204`; a bad path is a 400.
async fn workspace(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<WorkspaceRequest>,
) -> Result<StatusCode, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    record_workspace(&state, &r, &req.workspace).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn record_workspace(
    state: &AppState,
    r: &Resolved,
    ws: &crate::bridge::workspace::Detected,
) -> Result<(), ApiError> {
    let input = crate::service::tasks::WorkspaceInput::new(ws.path(), ws.branch.as_deref())
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    state
        .tasks
        .capture_workspace(r, &input)
        .await
        .map_err(ApiError::internal)?;
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct PluginInstallsRequest {
    pub session_id: SessionId,
    #[serde(default)]
    pub plugins: Vec<crate::service::plugin_installs::InstalledPlugin>,
}

/// The SessionStart hook's report of the harness's installed plugins
/// (`service::plugin_installs`): the expected ones are recorded for the session's machine and
/// project. `204`.
async fn plugin_installs(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<PluginInstallsRequest>,
) -> Result<StatusCode, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    crate::service::plugin_installs::record(
        &*state.store,
        &r.agent.host,
        &r.agent.harness,
        r.project.as_ref(),
        &req.plugins,
        state.clock.now(),
    )
    .await
    .map_err(ApiError::internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct PushRequest {
    pub session_id: SessionId,
    /// The pushed worktree's root.
    pub path: String,
    pub branch: String,
    pub head: String,
    pub unpushed: bool,
    /// A watch's report rather than a fresh push (absent: fresh).
    #[serde(default)]
    pub watched: bool,
    /// When the hook read the worktree (RFC 3339); absent: now.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub observed_at: Option<time::OffsetDateTime>,
    /// The hook's clock when it sent the report (RFC 3339): with `observed_at`, the server
    /// moves the observation into its own clock. Absent: no skew assumed.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub sent_at: Option<time::OffsetDateTime>,
    /// The pushed branch's changed hunks against its merge base with the default branch
    /// (`delivery::hunks::HunkSet`), on a fresh push. Read leniently: a set that does not
    /// parse is dropped and the push is still recorded.
    #[serde(default)]
    pub hunks: Option<serde_json::Value>,
}

/// A `git push` the PostToolUse hook saw: recorded on the tasks the session holds on that
/// worktree and branch (`TaskService::record_push`), with the branch's hunks when the
/// report carries them (`TaskService::record_push_hunks`). On a fresh push, `unchecked`
/// lists the short ids of those tasks with no passing `axl check` result for the head (the
/// hook's reminder; empty on a watch's report). A bad path, branch or head is a 400.
async fn push(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<PushRequest>,
) -> Result<Json<PushReply>, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    let tasks = state
        .tasks
        .record_push(
            &r,
            &req.path,
            &req.branch,
            &req.head,
            req.unpushed,
            req.watched,
            req.observed_at,
            req.sent_at,
        )
        .await
        .map_err(|e| match e {
            e @ crate::service::tasks::TaskError::InvalidField { .. } => {
                ApiError::new(StatusCode::BAD_REQUEST, e.to_string())
            }
            e => ApiError::internal(e),
        })?;
    // A watch's report describes an older read of the worktree: only a fresh push's hunks
    // are stored.
    if !req.watched
        && !tasks.is_empty()
        && let Some(set) = req
            .hunks
            .and_then(|v| serde_json::from_value::<crate::delivery::hunks::HunkSet>(v).ok())
    {
        // The push is recorded: a failed hunk write is logged, never the push's failure.
        if let Err(e) = state
            .tasks
            .record_push_hunks(
                &tasks,
                &req.branch,
                &req.head,
                set,
                req.observed_at,
                req.sent_at,
            )
            .await
        {
            eprintln!("axl: storing a push's hunks failed: {e}");
        }
    }
    // Only a reminder: a failed read answers no task.
    let unchecked = if req.watched {
        Vec::new()
    } else {
        state
            .tasks
            .unchecked_tasks(&tasks, &req.head)
            .await
            .unwrap_or_default()
    };
    Ok(Json(PushReply {
        unchecked: unchecked.into_iter().map(crate::domain::short_id).collect(),
    }))
}

#[derive(Debug, Serialize)]
pub struct PushReply {
    /// The short ids of the tasks the push went on whose head has no passing `axl check`
    /// result; empty on a watch's report.
    pub unchecked: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ChecksRequest {
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub project_key: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub host: String,
    /// The checked branch: session checks retain their old ownership routing; sessionless
    /// checks are scoped to this project and linked PR/task branch.
    pub branch: String,
    /// The run included uncommitted changes, so it does not pass `head` (absent: clean).
    #[serde(default)]
    pub dirty: bool,
    /// The acceptance specs' results (`axl check`'s `specs`); absent: none ran.
    #[serde(default)]
    pub specs: Vec<crate::service::specs::Reported>,
    /// Optional local PR review result (`axl check --review`).
    #[serde(default)]
    pub review: Option<serde_json::Value>,
    /// `axl check`'s report (`check::Report`), flattened.
    #[serde(flatten)]
    pub report: crate::check::Report,
}

#[derive(Debug, Serialize)]
pub struct ChecksReply {
    /// The short ids of the tasks the result was recorded on; empty when no task matched.
    pub tasks: Vec<String>,
}

/// An `axl check` result (guardrails): recorded on the tasks the session holds on that
/// branch (`TaskService::record_check`). A bad branch or report is a 400.
async fn checks(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Extension(crate::http::AuthKind(kind)): Extension<crate::http::AuthKind>,
    Json(req): Json<ChecksRequest>,
) -> Result<Json<ChecksReply>, ApiError> {
    if let Some(review) = req.review.as_ref() {
        crate::service::guardrails::validate_review(review).map_err(|reason| {
            ApiError::new(StatusCode::BAD_REQUEST, format!("invalid review: {reason}"))
        })?;
    }
    let tasks = if let Some(session) = req.session_id {
        let r = session_for(&state, token, session).await?;
        state
            .tasks
            .record_check_with_review(
                &r,
                &req.branch,
                &req.report,
                &req.specs,
                req.dirty,
                req.review.as_ref(),
            )
            .await
    } else {
        if !matches!(
            kind,
            crate::domain::TokenKind::Agent | crate::domain::TokenKind::Run
        ) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "an enrolled machine token is required",
            ));
        }
        let project = IdentityService::find_project(
            &*state.store,
            req.project_key.as_deref(),
            req.folder.as_deref(),
            &req.host,
        )
        .await
        .map_err(identity_error)?;
        let Some(project) = project else {
            return Ok(Json(ChecksReply { tasks: Vec::new() }));
        };
        let owns_project = IdentityService::machine_owns_project(&*state.store, project.id, token)
            .await
            .map_err(ApiError::internal)?;
        if !owns_project {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "the enrolled machine has no registered session in this project",
            ));
        }
        let label = state
            .store
            .list_tokens()
            .await
            .map_err(ApiError::internal)?
            .into_iter()
            .find(|t| t.id == token && t.revoked_at.is_none())
            .map(|t| t.label)
            .unwrap_or_else(|| "enrolled machine".into());
        state
            .tasks
            .record_check_for_project(crate::service::tasks::ProjectCheck {
                project: project.id,
                branch: &req.branch,
                host: &req.host,
                token_label: &label,
                report: &req.report,
                specs: &req.specs,
                dirty: req.dirty,
                review: req.review.as_ref(),
            })
            .await
    }
    .map_err(|e| match e {
        e @ crate::service::tasks::TaskError::InvalidField { .. } => {
            ApiError::new(StatusCode::BAD_REQUEST, e.to_string())
        }
        e => ApiError::internal(e),
    })?;
    Ok(Json(ChecksReply {
        tasks: tasks
            .iter()
            .map(|t| crate::domain::short_id(t.id))
            .collect(),
    }))
}

#[derive(Debug, Deserialize)]
pub struct ResumeRequest {
    pub session_id: SessionId,
    /// SessionStart's `source`; `compact` or `resume` marks the session's open delegations
    /// `lost` before they are listed (the hook's activity report does the same, racing).
    #[serde(default)]
    pub source: Option<String>,
    /// Where the session works now; recorded first, like `POST /v1/workspace`.
    #[serde(default)]
    pub workspace: Option<crate::bridge::workspace::Detected>,
    /// The harness's own session id, hashed (`bridge::natives::hash_native`); session
    /// handoff. Older hooks omit it, and the rest of this block.
    #[serde(default)]
    pub harness_session_id: Option<String>,
    /// The harness process the hook runs under.
    #[serde(default)]
    pub harness_pid: Option<u32>,
    /// The terminal pane the harness runs in (herdr or tmux).
    #[serde(default)]
    pub locator: Option<ResumeLocator>,
    /// `false` when the hook cannot tell which session it runs for (a Codex thread not bound
    /// to this bridge): no handoff is consumed. Absent (older hooks) is `true`.
    #[serde(default = "yes")]
    pub consume_handoff: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct ResumeLocator {
    pub driver: crate::domain::PaneDriver,
    pub pane_id: String,
}

/// The session handoff a fresh session continues from, injected once at SessionStart.
#[derive(Debug, Serialize)]
pub struct ResumeHandoff {
    pub id: crate::domain::HandoffId,
    /// Agent-written markdown, cut at `INJECT_MAX` (then ending with the "continues" line);
    /// the hook frames it as the agent's words.
    pub body: String,
    /// The writing agent, as a label.
    pub agent: String,
    pub saved_at: Option<String>,
    pub trigger: crate::domain::HandoffTrigger,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct ResumeResponse {
    /// The first `RESUME_MAX` held tasks, oldest claim first.
    pub tasks: Vec<ResumeItem>,
    /// How many tasks the session holds in all.
    pub total: usize,
    /// The session handoff this session continues from, once (session handoff).
    pub handoff: Option<ResumeHandoff>,
}

#[derive(Debug, Serialize)]
pub struct ResumeItem {
    pub id: TaskId,
    /// Peer-written and not framed, like `LeaseItem::title`.
    pub title: String,
    pub status: TaskStatus,
    pub created_by: String,
    pub edited_by: Option<String>,
    pub project: String,
    /// Agent-reported and not framed; the hook frames it as `set_by`'s words.
    pub workspace: Option<ResumeWorkspace>,
    /// The linked pull request, if any.
    pub pr: Option<ResumePr>,
    /// The task's delivery stage (`in_pr`, `merged`, `released`, `deployed`), if any.
    pub stage: Option<crate::domain::DeliveryStage>,
    /// The latest post in the task's thread (not a plan or a system notice).
    pub last: Option<ResumePost>,
    /// `renewed`, `waiting` (a plan with the human), `none` (blocked or review) or
    /// `expired` (could not be renewed).
    pub lease: &'static str,
    pub lease_expires_at: Option<String>,
    /// The task's delegations, open ones first, at most
    /// `service::delegations::RESUME_DELEGATIONS`.
    pub delegations: Vec<ResumeDelegation>,
    /// How many delegations the task has in all.
    pub delegations_total: usize,
}

/// One delegation in a resume entry. `description` and `output_path` are agent-written and
/// not framed: the hook frames them as `by`'s words.
#[derive(Debug, Serialize)]
pub struct ResumeDelegation {
    pub id: crate::domain::DelegationId,
    pub status: crate::store::DelegationStatus,
    /// The dispatching agent, as a label.
    pub by: String,
    pub description: String,
    pub subagent_type: Option<String>,
    pub output_path: Option<String>,
    pub last_tool: Option<String>,
    pub last_activity_at: String,
}

#[derive(Debug, Serialize)]
pub struct ResumeWorkspace {
    pub host: String,
    pub path: String,
    pub branch: Option<String>,
    /// Who recorded it (the latest `workspace` event), as an agent label.
    pub set_by: String,
}

#[derive(Debug, Serialize)]
pub struct ResumePr {
    /// `None` for a PR on a host Axle cannot read.
    pub number: Option<i64>,
    pub state: crate::domain::PrState,
    pub ci: crate::domain::CiState,
}

#[derive(Debug, Serialize)]
pub struct ResumePost {
    pub from: String,
    /// The human typed it in the UI.
    pub from_human: bool,
    /// Peer-written and not framed; at most 300 characters.
    pub body: String,
    pub at: String,
}

/// After a compaction, a cleared context or a restart (the SessionStart hook): records the
/// reported workspace, renews the leases of the tasks the session holds (an expired one only
/// while the session still owns it) and returns, per task, where its work lives and its
/// last post.
async fn resume(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<ResumeRequest>,
) -> Result<Json<ResumeResponse>, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    if let Some(ws) = &req.workspace {
        // A bad report only skips the recording; the resume still answers.
        let _ = record_workspace(&state, &r, ws).await;
    }
    // The handoff first: re-keying moves the old session's tasks here before they are listed.
    let handoff = resume_handoff(&state, &r, &req).await?;
    // A resumed session's next tool call is recorded (it clears a loaded handoff) and its
    // next request renews.
    state.throttle.forget(r.session.id);
    if crate::service::delegations::resumed(req.source.as_deref()) {
        state
            .store
            .mark_delegations_lost(r.session.id, state.clock.now())
            .await
            .map_err(ApiError::internal)?;
    }
    let mut held = held(&state, &r).await?;
    held.sort_by_key(|t| (t.created_at, t.id));
    let total = held.len();
    // Every held lease is renewed; only the response is capped, so a session holding more
    // than `RESUME_MAX` tasks loses none of them to an expired lease.
    let mut renewed = state
        .tasks
        .renew_for_resume(&r, &held)
        .await
        .map_err(ApiError::internal)?;
    renewed.truncate(RESUME_MAX);
    let mut labels = crate::mcp::Labels::new(&*state.store);
    let mut tasks = Vec::with_capacity(renewed.len());
    for (t, lease) in renewed {
        let (created_by, edited_by, project) = labels
            .title_frame(&t)
            .await
            .map_err(|_| ApiError::internal("cannot label a held task"))?;
        let workspace = match state
            .tasks
            .workspace(t.id)
            .await
            .map_err(ApiError::internal)?
        {
            None => None,
            Some(w) => {
                let by = labels
                    .workspace_author(t.id)
                    .await
                    .map_err(|_| ApiError::internal("cannot read a workspace's events"))?;
                let set_by = match by {
                    Some(a) => labels
                        .actor(a)
                        .await
                        .map_err(|_| ApiError::internal("cannot label a workspace"))?,
                    None => "unknown".to_string(),
                };
                Some(ResumeWorkspace {
                    host: w.host,
                    path: w.path,
                    branch: w.branch,
                    set_by,
                })
            }
        };
        let pr = state
            .store
            .task_pr(t.id)
            .await
            .map_err(ApiError::internal)?
            .map(|pr| ResumePr {
                number: pr.number,
                state: pr.state,
                ci: pr.ci_state,
            });
        // Newest first; the thread's first message is the task's own description, not a post.
        let mut page = state
            .store
            .task_thread_page(t.id, None, LAST_POST_PAGE + 1)
            .await
            .map_err(ApiError::internal)?;
        if page.len() <= LAST_POST_PAGE as usize {
            page.pop();
        }
        let last = page
            .into_iter()
            .find(|m| m.kind == crate::domain::MessageKind::Message);
        let last = match last {
            Some(m) => Some(ResumePost {
                from: labels
                    .actor(m.from)
                    .await
                    .map_err(|_| ApiError::internal("cannot label a post"))?,
                from_human: m.from == Actor::Human,
                body: m.body.chars().take(LAST_POST_CHARS).collect(),
                at: crate::mcp::timestamp(m.created_at),
            }),
            None => None,
        };
        let lease_expires_at = match lease {
            crate::service::tasks::ResumeLease::Renewed(until) => {
                Some(crate::mcp::timestamp(until))
            }
            _ => None,
        };
        let (listed, delegations_total) =
            crate::service::delegations::for_resume(&*state.store, &*state.clock, t.id)
                .await
                .map_err(ApiError::internal)?;
        let mut delegations = Vec::with_capacity(listed.len());
        for d in listed {
            delegations.push(ResumeDelegation {
                id: d.id,
                status: d.status,
                by: labels
                    .agent(d.agent_id)
                    .await
                    .map_err(|_| ApiError::internal("cannot label a delegation"))?,
                description: d.description,
                subagent_type: d.subagent_type,
                output_path: d.output_path,
                last_tool: d.last_tool,
                last_activity_at: crate::mcp::timestamp(d.last_activity_at),
            });
        }
        tasks.push(ResumeItem {
            id: t.id,
            title: t.title,
            status: t.status,
            created_by,
            edited_by,
            project,
            workspace,
            pr,
            stage: t.delivery_stage,
            last,
            lease: lease.as_str(),
            lease_expires_at,
            delegations,
            delegations_total,
        });
    }
    Ok(Json(ResumeResponse {
        tasks,
        total,
        handoff,
    }))
}

/// Records where the session runs and consumes the handoff it continues, if any.
async fn resume_handoff(
    state: &AppState,
    r: &Resolved,
    req: &ResumeRequest,
) -> Result<Option<ResumeHandoff>, ApiError> {
    use crate::service::handoff::{Locator, StartReport, rules, text};
    let locator = req.locator.as_ref().map(|l| Locator {
        driver: l.driver,
        pane_id: l.pane_id.chars().take(64).collect(),
    });
    let harness_session: Option<String> = req
        .harness_session_id
        .as_deref()
        .map(|h| h.chars().take(64).collect());
    let report = StartReport {
        source: req.source.as_deref(),
        harness_session: harness_session.as_deref(),
        harness_pid: req.harness_pid,
        locator: locator.as_ref(),
        consume: req.consume_handoff,
    };
    let Some(h) = state
        .handoff
        .on_session_start(r, &report)
        .await
        .map_err(ApiError::internal)?
    else {
        return Ok(None);
    };
    let agent = crate::mcp::Labels::new(&*state.store)
        .agent(h.agent_id)
        .await
        .map_err(|_| ApiError::internal("cannot label a handoff"))?;
    let (body, truncated) =
        text::inject_body(h.body.as_deref().unwrap_or_default(), rules::INJECT_MAX);
    Ok(Some(ResumeHandoff {
        id: h.id,
        body,
        agent,
        saved_at: h.saved_at.map(crate::mcp::timestamp),
        trigger: h.trigger,
        truncated,
    }))
}

// ---------------------------------------------------------------- handoff check

#[derive(Debug, Deserialize)]
pub struct HandoffCheckRequest {
    pub session_id: SessionId,
    /// Whether the Stop hook may block now (not its loop guard, no urgent mail first).
    #[serde(default)]
    pub deliverable: bool,
    /// The session's context reading, when the hook has one.
    #[serde(default)]
    pub context: Option<ContextBody>,
}

#[derive(Debug, Deserialize)]
pub struct ContextBody {
    pub percent: f64,
    #[serde(default)]
    pub tokens: Option<i64>,
    #[serde(default)]
    pub window: Option<i64>,
    pub source: String,
    /// When the reading was taken (RFC 3339); a missing or malformed one is now.
    #[serde(default)]
    pub observed_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HandoffCheckResponse {
    /// The compose request the Stop hook blocks with, when it is due.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compose: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<crate::domain::HandoffId>,
}

/// The Stop hook asks whether a handoff should be composed now (session handoff, "Compose").
async fn handoff_check(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<HandoffCheckRequest>,
) -> Result<Json<HandoffCheckResponse>, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    let reading = req.context.and_then(|c| {
        (c.percent.is_finite() && (0.0..=100.0).contains(&c.percent)).then(|| {
            crate::store::ContextReading {
                percent: c.percent,
                tokens: c.tokens,
                window: c.window,
                source: c.source.chars().take(40).collect(),
                at: report_time(c.observed_at.as_deref()).unwrap_or_else(|| state.clock.now()),
            }
        })
    });
    let due = state
        .handoff
        .on_stop(r.session.id, req.deliverable, reading)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(match due {
        Some((id, compose)) => HandoffCheckResponse {
            compose: Some(compose),
            handoff_id: Some(id),
        },
        None => HandoffCheckResponse {
            compose: None,
            handoff_id: None,
        },
    }))
}

// ---------------------------------------------------------------- events

/// The query of the session reads (`/v1/session`, `/v1/project`, `/v1/leases`).
#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    /// The session; without it, the `X-Axl-Session` header names it ([`named_session`]).
    /// Deprecated: kept for clients from before the header.
    #[serde(default)]
    pub session: Option<SessionId>,
}

/// The session a `/v1` read names: `?session=` (what clients from before the header send)
/// or else the `X-Axl-Session` header (what this `axl` sends, so the id stays out of URLs
/// and access logs). Neither, or a header that is not a session id, is a 400.
pub(super) fn named_session(
    query: Option<SessionId>,
    headers: &axum::http::HeaderMap,
) -> Result<SessionId, ApiError> {
    if let Some(session) = query {
        return Ok(session);
    }
    let Some(value) = headers.get(crate::mcp::SESSION_HEADER) else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "name the session: ?session=<id> or the X-Axl-Session header",
        ));
    };
    value
        .to_str()
        .ok()
        .and_then(|v| v.trim().parse::<SessionId>().ok())
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "X-Axl-Session is not a session id"))
}

/// SSE stream of the events relevant to one session. Event name = `Event` variant, data =
/// its JSON. A subscriber that falls behind gets a `Lagged` event (data: how many were
/// dropped) and should re-read its inbox; the server re-resolves the session's agent and
/// project at that point, in case a dropped event was a merge. The stream ends when the server shuts down.
/// `/v1/events`' query: the session, and optionally a replay window.
#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    /// The session; without it, the `X-Axl-Session` header names it (what a bridge sends,
    /// so its session id is not in the URL).
    #[serde(default)]
    pub session: Option<SessionId>,
    /// Replays this session's wake, cancel and reset events published in the last this many
    /// milliseconds (at most `REPLAY_MAX`) before the live ones: a bridge that switched
    /// binaries in place asks for the time its listener was stopped, so nothing published
    /// in that gap is lost. Live events already replayed are not sent again.
    #[serde(default)]
    pub replay_ms: Option<u64>,
    /// Replays from an outbox position this stream's server named before (a `Cursor`
    /// event's `at`, Unix milliseconds by the server's clock), however long ago, as long as
    /// the outbox still holds it; otherwise sends `ReplayGone`. Wins over `replay_ms`.
    #[serde(default)]
    pub replay_from: Option<u64>,
}

/// The longest replay `/v1/events` serves.
const REPLAY_MAX: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// The events read per page of a replay; one page at a time is held in memory.
const REPLAY_PAGE: u32 = 500;
/// Sent after a replay's events, so the client knows it has all of them.
pub const REPLAY_DONE: &str = "ReplayDone";
/// Sent instead of a replay whose `replay_from` is older than the outbox keeps: the events
/// may be gone, so the client reconciles from durable state.
pub const REPLAY_GONE: &str = "ReplayGone";
/// The stream's position in the outbox (`{"at": <Unix ms>}` by the server's clock): every
/// event this session's stream carries from before `at` (less `CURSOR_SLACK`) was sent
/// ahead of it. Issued only while no publish is under way (`EventBus::settled`), so a slow
/// outbox write is never stamped before it. A client keeps the last one it read to ask for
/// `replay_from` after a gap.
pub const CURSOR: &str = "Cursor";
/// How far back of a cursor a replay starts: the time between an event's outbox row
/// getting its timestamp and its broadcast, inside this server (never a client's latency).
const CURSOR_SLACK: std::time::Duration = std::time::Duration::from_secs(2);
/// How often a live stream that has caught up sends a fresh `Cursor`.
const CURSOR_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// A `Cursor` event at `at`.
fn cursor_event(at: time::OffsetDateTime) -> SseEvent {
    let ms = i64::try_from(at.unix_timestamp_nanos() / 1_000_000).unwrap_or(0);
    SseEvent::default()
        .event(CURSOR)
        .data(serde_json::json!({ "at": ms }).to_string())
}
/// The events a replay covers: those only this session's stream carries.
const REPLAY_KINDS: [&str; 4] = [
    "WakeRequested",
    "AutonomyWakeRequested",
    "WakeCancelled",
    "ResetRequested",
];

/// The ids of the wakes and resets a replay sent, so the live stream skips them.
type ReplayedIds = std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

/// One page of a replay as SSE events, recording the wake and reset ids in `ids`.
fn replay_page(rows: Vec<crate::store::OutboxEvent>, ids: &ReplayedIds) -> Vec<SseEvent> {
    let mut seen = ids.lock().expect("replayed ids lock");
    rows.into_iter()
        .map(|row| {
            if row.kind != "WakeCancelled"
                && let Some(id) = row.payload.get("id").and_then(serde_json::Value::as_str)
            {
                seen.insert(id.to_string());
            }
            SseEvent::default()
                .event(row.kind)
                .data(row.payload.to_string())
        })
        .collect()
}

/// This session's replayable events from the outbox since `since`, read page by
/// page as the client takes them, every page until the outbox has no more, then
/// `ReplayDone`. Its first page is read before responding (a store error is a 500); a
/// later store error yields `None`, which ends the whole response without `ReplayDone`
/// so the client asks again, rather than continuing live after a partial replay.
async fn replay(
    state: &AppState,
    session: SessionId,
    since: time::OffsetDateTime,
    ids: ReplayedIds,
) -> Result<impl Stream<Item = Option<SseEvent>> + use<>, ApiError> {
    let first = state
        .store
        .outbox_since(session, &REPLAY_KINDS, since, 0, REPLAY_PAGE)
        .await
        .map_err(ApiError::internal)?;
    let store = state.store.clone();
    // (the page in hand, whether more may follow, done)
    let init = (Some(first), false);
    let pages = futures_util::stream::unfold(init, move |(page, done)| {
        let (store, ids) = (store.clone(), ids.clone());
        async move {
            if done {
                return None;
            }
            let Some(page) = page else {
                // A later page failed: end everything here.
                return Some((vec![None], (None, true)));
            };
            let full = page.len() == REPLAY_PAGE as usize;
            let after = page.last().map_or(0, |r| r.seq);
            let mut events: Vec<Option<SseEvent>> =
                replay_page(page, &ids).into_iter().map(Some).collect();
            if !full {
                events.push(Some(SseEvent::default().event(REPLAY_DONE).data("{}")));
                return Some((events, (None, true)));
            }
            let next = match store
                .outbox_since(session, &REPLAY_KINDS, since, after, REPLAY_PAGE)
                .await
            {
                Ok(next) => Some(next),
                Err(e) => {
                    eprintln!("axl: replaying events for session {session}: {e}");
                    None
                }
            };
            Some((events, (next, false)))
        }
    });
    Ok(futures_util::StreamExt::flat_map(
        pages,
        futures_util::stream::iter,
    ))
}

/// The id of a live wake or reset event, to match against a replay.
fn replayable_id(event: &Event) -> Option<&str> {
    match event {
        Event::WakeRequested { id, .. } | Event::AutonomyWakeRequested { id, .. } => id.as_deref(),
        Event::ResetRequested { id, .. } => Some(id),
        _ => None,
    }
}

async fn events(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let r = session_for(&state, token, named_session(q.session, &headers)?).await?;
    // The relay's startup watermark defines which outbox rows are treated as backlog.
    // Don't accept a stream subscriber until that boundary is ready, or a live event can
    // be absorbed into the backlog after this request subscribed and then never delivered.
    state.bus.wait_relay_ready().await;
    // Subscribe before responding, so nothing published after this request is missed.
    let rx = state.bus.subscribe();
    // Read after subscribing: everything published from now on is in `rx`, so this is the
    // stream's first position (sent once the replay is through).
    let opened = state.clock.now();
    // A position is issued only once no publish that might be stamped before it is still
    // writing (`EventBus::settled`) and nothing broadcast since the subscription waits to
    // be sent after it; otherwise this stream's first one is the periodic one.
    let opened_settled = state.bus.settled() && rx.is_empty();
    // Read after subscribing: an event published in between is in both, and the live copy
    // is skipped by its id (the live part starts only after the whole replay was sent).
    let replayed_ids = ReplayedIds::default();
    use futures_util::StreamExt as _;
    let replayed: Option<futures_util::stream::BoxStream<'static, Option<SseEvent>>> =
        match (q.replay_from, q.replay_ms) {
            // From the client's last position, by this server's clock: how long its request
            // took to arrive does not move it.
            (Some(from), _) => {
                let from =
                    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(from) * 1_000_000)
                        .map_err(|_| {
                        ApiError::new(StatusCode::BAD_REQUEST, "replay_from is out of range")
                    })?;
                let kept = state.config.outbox_retention_days;
                if kept > 0 && from < opened - time::Duration::days(i64::from(kept)) {
                    // Older than the outbox keeps: events may be gone, and a partial replay
                    // must not pass for a whole one.
                    let gone = SseEvent::default().event(REPLAY_GONE).data("{}");
                    Some(futures_util::stream::iter([Some(gone)]).boxed())
                } else {
                    Some(
                        replay(
                            &state,
                            r.session.id,
                            from - CURSOR_SLACK,
                            replayed_ids.clone(),
                        )
                        .await?
                        .boxed(),
                    )
                }
            }
            // No position known: a window back from now.
            (None, Some(ms)) => {
                let since = opened - std::time::Duration::from_millis(ms).min(REPLAY_MAX);
                Some(
                    replay(&state, r.session.id, since, replayed_ids.clone())
                        .await?
                        .boxed(),
                )
            }
            (None, None) => None,
        };
    let watcher = Watcher {
        store: state.store.clone(),
        session: r.session.id,
        agent: r.agent.id,
        project: r.agent.project_id,
    };
    let shutdown = state.shutdown.clone();
    // Counted while the stream lives: dropped when it ends or the client goes away.
    let counted = state.metrics.sse_subscriber(crate::metrics::SseStream::V1);
    let mut cursors = tokio::time::interval(CURSOR_EVERY);
    cursors.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick is now: the opening cursor is sent separately.
    cursors.reset();
    let clock = state.clock.clone();
    let bus = state.bus.clone();
    let init = (rx, watcher, counted, cursors);
    let stream =
        futures_util::stream::unfold(init, move |(mut rx, mut w, counted, mut cursors)| {
            let shutdown = shutdown.clone();
            let replayed_ids = replayed_ids.clone();
            let clock = clock.clone();
            let bus = bus.clone();
            async move {
                loop {
                    let received = tokio::select! {
                        received = rx.recv() => received,
                        _ = cursors.tick() => {
                            // Only once every event stamped before it has been broadcast (no
                            // publish under way) and taken (sent, or not wanted): read the
                            // clock first, then look.
                            let at = clock.now();
                            if bus.settled() && rx.is_empty() {
                                return Some((Ok(cursor_event(at)), (rx, w, counted, cursors)));
                            }
                            continue;
                        }
                        // End the response so graceful shutdown is not held open by this client.
                        () = shutdown.wait() => return None,
                    };
                    match received {
                        Ok(Event::Lagged { dropped }) => {
                            if let Err(e) = w.reload().await {
                                eprintln!(
                                    "axl: reloading session {} after relay reconnect: {e}",
                                    w.session
                                );
                            }
                            let sse = SseEvent::default()
                                .event("Lagged")
                                .data(dropped.to_string());
                            return Some((Ok(sse), (rx, w, counted, cursors)));
                        }
                        Ok(event) => {
                            if replayable_id(&event).is_some_and(|id| {
                                replayed_ids.lock().expect("replayed ids lock").contains(id)
                            }) {
                                continue;
                            }
                            if w.wants(&event).await {
                                let sse = SseEvent::default()
                                    .event(event.name())
                                    .data(event.into_sse_data());
                                return Some((Ok(sse), (rx, w, counted, cursors)));
                            }
                        }
                        Err(RecvError::Lagged(n)) => {
                            // A dropped `ProjectMerged` would leave the watcher on retired ids, so
                            // re-resolve the session rather than rely on having seen the hint.
                            if let Err(e) = w.reload().await {
                                eprintln!("axl: reloading session {} after lag: {e}", w.session);
                            }
                            let sse = SseEvent::default().event("Lagged").data(n.to_string());
                            return Some((Ok(sse), (rx, w, counted, cursors)));
                        }
                        Err(RecvError::Closed) => return None,
                    }
                }
            }
        });
    // The replay, then the stream's first position, then the live events; a `None` (a
    // replay that could not finish) ends the response there, before any position.
    let stream = futures_util::stream::iter(replayed)
        .flatten()
        .chain(futures_util::stream::iter(
            opened_settled.then(|| Some(cursor_event(opened))),
        ))
        .chain(stream.map(|live: Result<SseEvent, Infallible>| live.ok()))
        .take_while(|e| std::future::ready(e.is_some()))
        .filter_map(|e| std::future::ready(e.map(Ok::<_, Infallible>)));
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// Decides which events one session sees.
struct Watcher {
    store: std::sync::Arc<dyn Store>,
    session: SessionId,
    agent: AgentId,
    project: Option<ProjectId>,
}

impl Watcher {
    /// Messages addressed to this session, its agent, its home project, or a task thread the
    /// agent owns or created — never human-addressed mail, and never mail the agent sent
    /// itself. Task changes for tasks in its home project (or spanning it) or that the agent
    /// owns or created. A lookup failure drops the event (they are hints; the inbox is the
    /// record).
    async fn wants(&mut self, event: &Event) -> bool {
        let result = match *event {
            Event::MessageCreated { id, to, .. } => self.wants_message(id, to).await,
            Event::TaskChanged {
                project_id,
                ref audience,
                ..
            } => Ok(Some(project_id) == self.project
                || audience.as_ref().is_some_and(|audience| {
                    audience.owner_agent_id == Some(self.agent)
                        || audience.creator_agent_id == Some(self.agent)
                        || self
                            .project
                            .is_some_and(|p| audience.extra_projects.contains(&p))
                })),
            // A wake prompt, and a pane reset, go to the one session they name.
            Event::WakeRequested { session, .. }
            | Event::AutonomyWakeRequested { session, .. }
            | Event::WakeCancelled { session, .. }
            | Event::ResetRequested { session, .. } => Ok(session == self.session),
            // The human's inbox, wake results and work-request hints are not an agent's
            // business, nor is the GitHub source's health (it drives the UI banner only).
            Event::HumanArchived { .. }
            | Event::EnrollmentChanged { .. }
            | Event::WakeResult { .. }
            | Event::RequestCreated { .. }
            | Event::RequestDecided { .. }
            | Event::DeliveryHealthChanged { .. }
            | Event::HandoffChanged { .. }
            | Event::EngineActivity { .. }
            | Event::SettingsChanged { .. }
            | Event::EngineNudge { .. }
            | Event::EngineCandidates { .. }
            | Event::WakeSettled { .. }
            | Event::ProjectsChanged { .. }
            | Event::AutonomyStatusChanged { .. }
            | Event::QueueRanked { .. }
            | Event::FleetHint { .. }
            | Event::Lagged { .. } => Ok(false),
            // This session's project was merged: its agent and project may have new ids.
            // Re-resolve them, and pass the event on so the client re-reads its inbox.
            Event::ProjectMerged { from, .. } if Some(from) == self.project => self.reload().await,
            Event::ProjectMerged { .. } => Ok(false),
        };
        result.unwrap_or_else(|e| {
            eprintln!("axl: dropping event for session {}: {e}", self.session);
            false
        })
    }

    /// Re-reads the session's agent and home project (after a merge folded or moved them).
    async fn reload(&mut self) -> crate::store::StoreResult<bool> {
        match IdentityService::load(&*self.store, self.session).await {
            Ok(Some(r)) => {
                self.agent = r.agent.id;
                self.project = r.agent.project_id;
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(IdentityError::Store(e)) => Err(e),
            Err(e) => Err(crate::store::StoreError::Corrupt(e.to_string())),
        }
    }

    async fn wants_message(&self, id: MessageId, to: Address) -> crate::store::StoreResult<bool> {
        let addressed = match to {
            Address::Human => false,
            Address::Session(s) => return Ok(s == self.session),
            Address::Agent(a) => a == self.agent,
            Address::Project(p) => Some(p) == self.project,
            Address::Task(t) => match self.store.get_task(t).await? {
                Some(task) => self.owns_or_created(&task),
                None => false,
            },
        };
        if !addressed {
            return Ok(false);
        }
        let from_self = matches!(
            self.store.get_message(id).await?.map(|m| m.from),
            Some(Actor::Agent(a, _)) if a == self.agent
        );
        Ok(!from_self)
    }

    fn owns_or_created(&self, task: &crate::domain::Task) -> bool {
        task.owner_agent_id == Some(self.agent)
            || matches!(task.created_by, Actor::Agent(a, _) if a == self.agent)
    }
}

// ---------------------------------------------------------------- inbox summary

#[derive(Debug, Deserialize)]
pub struct InboxQuery {
    /// The session; without it, the `X-Axl-Session` header names it ([`named_session`]).
    #[serde(default)]
    pub session: Option<SessionId>,
    /// Page size (default 20, at most 100).
    #[serde(default)]
    pub limit: Option<u32>,
    /// The inbox-visible message before the next page, in message sequence order.
    #[serde(default)]
    pub after: Option<MessageId>,
    /// Only messages at least this important (`high` or `urgent`), filtered before the page
    /// limit so they are never hidden behind older ordinary mail.
    #[serde(default)]
    pub min_importance: Option<Importance>,
}

#[derive(Debug, Serialize)]
pub struct InboxSummaryItem {
    pub id: MessageId,
    /// `human`, or the sending agent as `<project> · <host> · <harness>`.
    pub from: String,
    /// The human typed it in the UI: hooks frame its body as the human's, not as peer data.
    pub from_human: bool,
    /// For a human message with a subject, who wrote that subject (`human`, or the
    /// replied-to agent's label): hooks frame the subject as that author's peer text, never
    /// as the human's.
    pub subject_from: Option<String>,
    pub subject: Option<String>,
    /// The message's project key (where it was sent), for the `in <project>` label.
    pub project: Option<String>,
    pub importance: Importance,
    /// The body on one line, at most `PREVIEW_CHARS` characters.
    pub preview: String,
    /// For a task-thread message, the task's short id (`axl-xxxxxxxx`).
    pub task: Option<String>,
}

/// The session's unacked messages, oldest first, for hooks to inject as short summaries.
/// Like `fetch_inbox`, it marks the returned messages delivered.
async fn inbox_summary(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<InboxQuery>,
) -> Result<Json<Vec<InboxSummaryItem>>, ApiError> {
    let r = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let limit = q.limit.unwrap_or(SUMMARY_LIMIT).clamp(1, SUMMARY_MAX);
    let items = state
        .messages
        .inbox(
            &r,
            InboxFilter {
                limit: Some(limit),
                after: q.after,
                min_importance: q.min_importance,
                ..InboxFilter::default()
            },
        )
        .await
        .map_err(ApiError::internal)?;
    let mut labels: HashMap<AgentId, String> = HashMap::new();
    let mut projects: HashMap<ProjectId, Option<String>> = HashMap::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let m = item.message;
        // A human reply's subject is the original's: name that author for the subject.
        let setter = crate::mcp::subject_setter(&*state.store, &m)
            .await
            .map_err(ApiError::internal)?;
        let subject_from = match setter.from {
            _ if !crate::mcp::is_human_typed(&m) || m.subject.is_none() => None,
            Actor::Human if setter.by_axle() => Some(crate::domain::AXLE.to_string()),
            Actor::Human => Some("human".to_string()),
            Actor::Agent(a, _) => Some(match labels.get(&a) {
                Some(l) => l.clone(),
                None => {
                    let l = agent_label(&*state.store, a)
                        .await
                        .map_err(ApiError::internal)?;
                    labels.insert(a, l.clone());
                    l
                }
            }),
        };
        let from = match m.from {
            // A server note recorded as the human's: Axle's words, framed as `axle`.
            Actor::Human if m.by_axle() => crate::domain::AXLE.to_string(),
            Actor::Human => "human".to_string(),
            Actor::Agent(a, _) => match labels.get(&a) {
                Some(l) => l.clone(),
                None => {
                    let l = agent_label(&*state.store, a)
                        .await
                        .map_err(ApiError::internal)?;
                    labels.insert(a, l.clone());
                    l
                }
            },
        };
        let project = match m.project_id {
            None => None,
            Some(p) => match projects.get(&p) {
                Some(k) => k.clone(),
                None => {
                    let k = state
                        .store
                        .get_project(p)
                        .await
                        .map_err(ApiError::internal)?
                        .map(|p| p.key);
                    projects.insert(p, k.clone());
                    k
                }
            },
        };
        out.push(InboxSummaryItem {
            id: m.id,
            from,
            from_human: crate::mcp::is_human_typed(&m),
            subject_from,
            subject: m.subject,
            project,
            importance: m.importance,
            preview: preview(&m.body),
            task: m.task_id.map(crate::domain::short_id),
        });
    }
    Ok(Json(out))
}

/// `acme/platform-infra · mac · claude-code` (no project part for agents without a home project).
async fn agent_label(store: &dyn Store, id: AgentId) -> crate::store::StoreResult<String> {
    let Some(agent) = store.get_agent(id).await? else {
        return Ok(id.to_string());
    };
    let project = match agent.project_id {
        Some(p) => store.get_project(p).await?.map(|p| p.display_name),
        None => None,
    };
    Ok(match project {
        Some(p) => format!("{p} · {} · {}", agent.host, agent.harness),
        None => format!("{} · {}", agent.host, agent.harness),
    })
}

/// The body with whitespace collapsed, cut to `PREVIEW_CHARS` characters (ending in `…`
/// when cut).
fn preview(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= PREVIEW_CHARS {
        return flat;
    }
    let mut cut: String = flat.chars().take(PREVIEW_CHARS - 1).collect();
    cut.push('…');
    cut
}

// ---------------------------------------------------------------- handoff reset

#[derive(Debug, Deserialize)]
pub struct HandoffResetRequest {
    pub session_id: SessionId,
    pub handoff_id: crate::domain::HandoffId,
    pub outcome: crate::service::handoff::ResetReport,
    /// Why it was refused or failed (at most 300 characters are kept).
    #[serde(default)]
    pub detail: Option<String>,
}

/// The bridge reports how its pane driver's reset went (session handoff, "Reset"). `204`;
/// `409` when the handoff is not this session's or not being reset.
async fn handoff_reset(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<HandoffResetRequest>,
) -> Result<StatusCode, ApiError> {
    let r = session_for(&state, token, req.session_id).await?;
    let applied = state
        .handoff
        .reset_result(
            r.session.id,
            req.handoff_id,
            req.outcome,
            req.detail.as_deref(),
        )
        .await
        .map_err(ApiError::internal)?;
    if applied {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(
            StatusCode::CONFLICT,
            "that handoff is not being reset for this session",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{HeartbeatRequest, PREVIEW_CHARS, preview};

    #[test]
    fn preview_flattens_and_cuts() {
        assert_eq!(preview("a\n  b\tc"), "a b c");
        let long = "é".repeat(300);
        let p = preview(&long);
        assert_eq!(p.chars().count(), PREVIEW_CHARS);
        assert!(p.ends_with('…'));
        assert_eq!(
            preview(&"x".repeat(PREVIEW_CHARS)).chars().count(),
            PREVIEW_CHARS
        );
    }

    #[test]
    fn heartbeat_workspace_live_is_optional_for_older_bridges() {
        let old: HeartbeatRequest = serde_json::from_value(serde_json::json!({
            "session_id": crate::domain::SessionId::new()
        }))
        .unwrap();
        assert_eq!(old.workspace_live, None);

        let live: HeartbeatRequest = serde_json::from_value(serde_json::json!({
            "session_id": crate::domain::SessionId::new(),
            "workspace_live": true
        }))
        .unwrap();
        assert_eq!(live.workspace_live, Some(true));
    }
}
