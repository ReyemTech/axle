//! `/v1/knowledge` (behind the `/v1` bearer auth): `GET` lists as `knowledge_list` does,
//! `POST` posts as `knowledge_post` does, and `GET /v1/knowledge/summary` answers `whoami`'s
//! `findings`, for the session the token registered (`?session=` or `X-Axl-Session`). Same
//! objects as the tools, texts framed. The old `/v1/findings` routes are served by the same
//! handlers with a `Deprecation: true` header for one release.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use serde::Deserialize;
use serde_json::Value;

use super::v1::{named_session, session_for};
use super::{ApiError, AppState, AuthToken};
use crate::domain::SessionId;
use crate::mcp::ToolError;
use crate::mcp::knowledge::{FindingKindParam, FindingListParams, FindingPostParams};

#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    #[serde(default)]
    pub session: Option<SessionId>,
}

/// `/v1/findings` and `/v1/findings/summary`, the names before Knowledge, answered with
/// `Deprecation: true`. shortcut: removed in the release after the rename.
pub(super) fn deprecated_routes() -> Router<AppState> {
    async fn mark(mut res: Response) -> Response {
        res.headers_mut()
            .insert("deprecation", axum::http::HeaderValue::from_static("true"));
        res
    }
    Router::new()
        .route("/findings", get(list).post(post))
        .route("/findings/summary", get(summary))
        .layer(axum::middleware::map_response(mark))
}

/// `knowledge_list`'s parameters as a query; `paths` comma-separated.
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub session: Option<SessionId>,
    #[serde(default)]
    pub paths: Option<String>,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub kind: Option<FindingKindParam>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub include_closed: Option<bool>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub project: Option<String>,
}

fn api_error(e: ToolError) -> ApiError {
    match e {
        ToolError::Invalid(m) | ToolError::Coded { message: m, .. } => {
            ApiError::new(StatusCode::BAD_REQUEST, m)
        }
        ToolError::Internal => ApiError::internal("knowledge"),
    }
}

pub(super) async fn list(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let me = session_for(&state, token, named_session(q.session, &headers)?).await?;
    let paths = q.paths.map(|p| {
        p.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    });
    let params = FindingListParams {
        paths,
        task: q.task,
        kind: q.kind,
        tag: q.tag,
        include_closed: q.include_closed,
        query: q.query,
        limit: q.limit,
        project: q.project,
    };
    crate::mcp::knowledge::list_for(&state, &me, params)
        .await
        .map(Json)
        .map_err(api_error)
}

/// The board's summary for the session (`whoami`'s `findings`), for the SessionStart hook.
pub(super) async fn summary(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: HeaderMap,
    Query(q): Query<SessionQuery>,
) -> Result<Json<Value>, ApiError> {
    let me = session_for(&state, token, named_session(q.session, &headers)?).await?;
    crate::mcp::knowledge::summary_for(&state, &me, None)
        .await
        .map(Json)
        .map_err(api_error)
}

pub(super) async fn post(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    headers: HeaderMap,
    Query(q): Query<SessionQuery>,
    Json(p): Json<FindingPostParams>,
) -> Result<Json<Value>, ApiError> {
    let me = session_for(&state, token, named_session(q.session, &headers)?).await?;
    crate::mcp::knowledge::post_as(&state, &me, p)
        .await
        .map(Json)
        .map_err(api_error)
}
