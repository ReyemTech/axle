//! Task sizing and agent fit on `/v1` (spec `docs/superpowers/specs/task-sizing-and-routing.md`,
//! stage 4): the calling session's agent reads and replaces its declared capability profile,
//! and lists the tasks it could claim in fit order. The agent is always the session's
//! (`?session=` or `X-Axl-Session`, which must belong to the bearer token); no route takes an
//! agent as an argument. The rules are `service::sizing`'s.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::v1::{named_session, session_for};
use super::{ApiError, AppState, AuthToken};
use crate::domain::{SessionId, short_id};
use crate::mcp::Labels;
use crate::mcp::sizing::{NoteHints, fit_json, hidden_note, profile_json};
use crate::service::sizing::{ProfileEntryInput, SizingError, SizingService};
use crate::service::tasks::Caller;

/// The most tasks `/v1/tasks/recommended` returns, and its default.
const RECOMMENDED_MAX: usize = 100;
const RECOMMENDED_LIMIT: usize = 20;

impl AppState {
    /// The sizing service over this state's store, clock and event bus (cheap: it holds
    /// only shared handles).
    pub fn sizing(&self) -> SizingService {
        SizingService::new(self.store.clone(), self.clock.clone()).with_events(
            self.bus.clone(),
            crate::delivery::engine::github::github_host(&self.config.github.api_url),
        )
    }
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/profile", get(profile_get).put(profile_put))
        .route("/tasks/recommended", get(recommended))
}

fn sizing_error(e: SizingError) -> ApiError {
    match e {
        SizingError::Store(e) => ApiError::internal(e),
        e @ (SizingError::NotProfileOwner | SizingError::NotEstimator | SizingError::NotOwner) => {
            ApiError::new(StatusCode::FORBIDDEN, e.to_string())
        }
        e @ (SizingError::AgentNotFound | SizingError::TaskNotFound) => {
            ApiError::new(StatusCode::NOT_FOUND, e.to_string())
        }
        e @ SizingError::Closed(_) => ApiError::new(StatusCode::CONFLICT, e.to_string()),
        e => ApiError::new(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub struct ProfileQuery {
    /// The session; without it, the `X-Axl-Session` header names it.
    #[serde(default)]
    pub session: Option<SessionId>,
}

/// One declared capability, as `PUT /v1/profile` takes it.
#[derive(Debug, Deserialize)]
pub struct ProfileEntry {
    pub capability: String,
    pub state: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// `PUT /v1/profile`: the whole new profile (`[]` clears it).
#[derive(Debug, Deserialize)]
pub struct ProfileRequest {
    pub capabilities: Vec<ProfileEntry>,
}

/// The session's agent's declared profile, notes included (it is the agent's own).
async fn profile_get(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<ProfileQuery>,
) -> Result<Json<Value>, ApiError> {
    let me = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let profile = state
        .sizing()
        .profile(Caller::Agent(&me), me.agent.id)
        .await
        .map_err(sizing_error)?;
    Ok(Json(json!({ "capabilities": profile_json(&profile) })))
}

/// Replaces the session's agent's declared profile; returns it as stored.
async fn profile_put(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<ProfileQuery>,
    Json(body): Json<ProfileRequest>,
) -> Result<Json<Value>, ApiError> {
    let me = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let entries: Vec<ProfileEntryInput> = body
        .capabilities
        .into_iter()
        .map(|e| ProfileEntryInput {
            capability: e.capability,
            state: e.state,
            note: e.note,
        })
        .collect();
    let profile = state
        .sizing()
        .set_profile(Caller::Agent(&me), me.agent.id, &entries)
        .await
        .map_err(sizing_error)?;
    Ok(Json(json!({ "capabilities": profile_json(&profile) })))
}

#[derive(Debug, Deserialize)]
pub struct RecommendedQuery {
    #[serde(default)]
    pub session: Option<SessionId>,
    /// Default 20, at most 100.
    #[serde(default)]
    pub limit: Option<usize>,
    /// List every claimable task, lower-fit ones included (default false).
    #[serde(default)]
    pub show_all: Option<bool>,
}

/// The tasks the session's agent could claim in its home project, in fit order, each with
/// its fit explanation (never a profile note). Read only: nothing is claimed.
async fn recommended(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: axum::http::HeaderMap,
    Query(q): Query<RecommendedQuery>,
) -> Result<Json<Value>, ApiError> {
    let me = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let project = me
        .project
        .as_ref()
        .map(|p| p.id)
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "session has no project"))?;
    let limit = q
        .limit
        .unwrap_or(RECOMMENDED_LIMIT)
        .clamp(1, RECOMMENDED_MAX);
    let show_all = q.show_all.unwrap_or(false);
    let view = state
        .sizing()
        .recommend(&me, project, limit, show_all)
        .await
        .map_err(sizing_error)?;
    let mut labels = Labels::new(&*state.store);
    let mut tasks = Vec::with_capacity(view.tasks.len());
    for r in &view.tasks {
        let mut v = labels
            .task_summary(&r.task)
            .await
            .map_err(|e| ApiError::internal(format!("{e:?}")))?;
        v["short_id"] = json!(short_id(r.task.id));
        v["fit"] = fit_json(&r.explanation);
        tasks.push(v);
    }
    Ok(Json(json!({
        "tasks": tasks,
        "total": view.listed + view.hidden_unknown,
        "hidden_lower_fit": view.hidden_unknown,
        "show_all": view.show_all,
        "note": hidden_note(
            &view,
            &NoteHints {
                show_all: "?show_all=true",
                more: "?limit=",
                max: RECOMMENDED_MAX,
                beyond: "`GET /v1/tasks` without `status`, paged with `after`/`next`,",
            },
        ),
    })))
}
