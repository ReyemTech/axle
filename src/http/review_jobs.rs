//! `/v1/review-jobs`: the local reviewer worker's claim, release, renew and receipt
//! (`service::review_jobs`). Agent tokens only; a worker calls without a session, so the
//! claim excludes jobs by its token (every session of the author's agent uses it).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, AppState, AuthKind, AuthToken};
use crate::domain::TokenKind;
use crate::service::review_jobs::{ReceiptRequest, ReviewJobError, ReviewJobService};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/review-jobs/claim", post(claim))
        .route("/review-jobs/{id}/release", post(release))
        .route("/review-jobs/{id}/renew", post(renew))
        .route("/review-jobs/{id}/receipt", post(receipt))
}

fn service(state: &AppState) -> ReviewJobService {
    ReviewJobService::new(
        state.store.clone(),
        state.clock.clone(),
        state.review_client.clone(),
    )
}

fn agent_only(kind: TokenKind) -> Result<(), ApiError> {
    if kind == TokenKind::Agent {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "review jobs need an agent token",
        ))
    }
}

fn api_error(e: ReviewJobError) -> ApiError {
    let status = match &e {
        ReviewJobError::NotFound => StatusCode::NOT_FOUND,
        ReviewJobError::NotHolder | ReviewJobError::HeadMoved(_) => StatusCode::CONFLICT,
        ReviewJobError::Invalid(_) => StatusCode::BAD_REQUEST,
        ReviewJobError::Store(_) => return ApiError::internal(e),
    };
    ApiError::new(status, e.to_string())
}

/// `POST /v1/review-jobs/claim`: `{"job": {...}}` with the lease, or `{"job": null}`.
async fn claim(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Extension(AuthKind(kind)): Extension<AuthKind>,
    body: Option<Json<ClaimRequest>>,
) -> Result<Json<Value>, ApiError> {
    agent_only(kind)?;
    // No body (an older worker) claims any job.
    let ClaimRequest {
        reviewer,
        skip,
        after,
    } = body.map(|Json(b)| b).unwrap_or_default();
    let reviewer = reviewer
        .map(|r| {
            r.parse().map_err(|_| {
                ApiError::new(StatusCode::BAD_REQUEST, "reviewer must be codex or claude")
            })
        })
        .transpose()?;
    let job = service(&state)
        .claim(token, None, reviewer, &skip, after)
        .await
        .map_err(api_error)?;
    Ok(Json(json!({ "job": job })))
}

#[derive(Debug, Default, Deserialize)]
struct ClaimRequest {
    reviewer: Option<String>,
    /// Jobs not to hand out: the ones this worker already tried.
    #[serde(default)]
    skip: Vec<Uuid>,
    /// Only jobs after this one in claim order (a worker whose skip list is full).
    #[serde(default)]
    after: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
struct ReleaseRequest {
    lease_token: Uuid,
}

/// `POST /v1/review-jobs/{id}/release`: requeues the job immediately; 409 when the lease is lost.
async fn release(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Extension(AuthKind(kind)): Extension<AuthKind>,
    Path(id): Path<Uuid>,
    Json(req): Json<ReleaseRequest>,
) -> Result<Json<Value>, ApiError> {
    agent_only(kind)?;
    service(&state)
        .release(token, id, req.lease_token)
        .await
        .map_err(api_error)?;
    Ok(Json(json!({"released": true})))
}

#[derive(Debug, Deserialize)]
struct RenewRequest {
    lease_token: Uuid,
}

/// `POST /v1/review-jobs/{id}/renew`: `{"lease_until"}`; 409 once the lease is lost.
async fn renew(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Extension(AuthKind(kind)): Extension<AuthKind>,
    Path(id): Path<Uuid>,
    Json(req): Json<RenewRequest>,
) -> Result<Json<Value>, ApiError> {
    agent_only(kind)?;
    let until = service(&state)
        .renew(token, id, req.lease_token)
        .await
        .map_err(api_error)?;
    Ok(Json(json!({ "lease_until": until })))
}

/// `POST /v1/review-jobs/{id}/receipt`: the receipt's outcome; 409 when the lease is lost or
/// the head moved.
async fn receipt(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Extension(AuthKind(kind)): Extension<AuthKind>,
    Path(id): Path<Uuid>,
    Json(req): Json<ReceiptRequest>,
) -> Result<Json<Value>, ApiError> {
    agent_only(kind)?;
    let out = service(&state)
        .receipt(token, id, &req)
        .await
        .map_err(api_error)?;
    if let (Some(engine), Some(repo)) = (
        state.engine_handle.as_ref(),
        crate::shared::links::RepoRef::parse(&out.repo),
    ) {
        // Read the PR again soon, so the gates see the receipt.
        engine.nudge(repo);
    }
    Ok(Json(serde_json::to_value(out).map_err(ApiError::internal)?))
}
