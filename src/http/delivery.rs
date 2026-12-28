//! Generic delivery signals over HTTP: `POST /v1/delivery/report` for an agent token (behind
//! the `/v1` bearer auth) and the signed webhook `POST /hooks/delivery/{hook_id}`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use super::{ApiError, AppState};
use crate::delivery::signal::{ReportBody, ReportKind, SignalResult};
use crate::domain::{ProjectId, SignalOutcome, SignalSource};
use crate::service::delivery::DeliveryError;

pub use crate::shared::protocol::DELIVERY_HEADER;

/// `X-Axl-Delivery`, when sent (an unreadable value counts as a bad field).
fn delivery_id(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    match headers.get(DELIVERY_HEADER) {
        None => Ok(None),
        Some(v) => v
            .to_str()
            .map(|s| Some(s.trim().to_string()))
            .map_err(|_| bad("X-Axl-Delivery must be printable text")),
    }
}

fn conflict() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "this delivery was already applied")
}

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

/// The report body, or a `400` naming what is wrong (an unknown field included).
pub(super) fn parse_body(bytes: &[u8]) -> Result<ReportBody, ApiError> {
    serde_json::from_slice(bytes).map_err(|e| bad(format!("invalid report: {e}")))
}

/// Validates `body` for `project` and applies it; a `202` with the result. With
/// `duplicate_is_conflict` (the webhook), a delivery id another report claimed first is a
/// `409` instead.
pub(super) async fn apply(
    state: &AppState,
    body: ReportBody,
    project: ProjectId,
    source: SignalSource,
    delivery_id: Option<String>,
    duplicate_is_conflict: bool,
) -> Result<Response, ApiError> {
    let result = match body.kind {
        ReportKind::Released => {
            let s = body
                .into_release(project, source, delivery_id)
                .map_err(bad)?;
            state.delivery.apply_release(s).await
        }
        ReportKind::Deployed => {
            let s = body
                .into_deploy(project, source, delivery_id)
                .map_err(bad)?;
            state.delivery.apply_deploy(s).await
        }
    };
    let result: SignalResult = result.map_err(|e| match e {
        DeliveryError::BadField(m) => bad(m),
        e => ApiError::internal(e),
    })?;
    if duplicate_is_conflict && result.outcome == SignalOutcome::Duplicate {
        return Err(conflict());
    }
    Ok((StatusCode::ACCEPTED, Json(result)).into_response())
}

/// `POST /v1/delivery/report`: a generic released / deployed signal from an agent token,
/// naming its project by key. Source `cli`.
pub async fn report(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let delivery_id = delivery_id(&headers)?;
    let mut body = parse_body(&bytes)?;
    let key = body
        .project
        .take()
        .filter(|k| !k.trim().is_empty())
        .ok_or_else(|| bad("project is required"))?;
    let project = state
        .store
        .get_project_by_key(key.trim())
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| bad(format!("unknown project {}", cap(key.trim(), 200))))?;
    apply(
        &state,
        body,
        project.id,
        SignalSource::Cli,
        delivery_id,
        false,
    )
    .await
}

fn cap(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// The largest webhook body accepted.
pub const HOOK_BODY_MAX: usize = 16 * 1024;
/// Webhook requests a hook may make per minute.
pub const HOOK_PER_MINUTE: u32 = 60;
/// How far `X-Axl-Timestamp` may be from the server's clock, either way, in seconds.
pub const HOOK_SKEW_SECS: i64 = 300;

/// A status with no body.
fn bare(status: StatusCode) -> Response {
    status.into_response()
}

/// `POST /hooks/delivery/{hook_id}`: a released / deployed signal signed with the project's
/// webhook secret. Checked in order: an unknown hook (or webhooks off) is `404`; a body over
/// 16 KB is `413`; over 60 a minute is `429`; missing or garbled headers, a timestamp more
/// than 300 s off, or a bad signature is `401` (no body, no detail); a bad report is `400`;
/// a delivery id the project already logged is `409`; otherwise `202` with the result.
pub async fn webhook(
    State(state): State<AppState>,
    axum::extract::Path(hook_id): axum::extract::Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    match webhook_inner(&state, &hook_id, &headers, body).await {
        Ok(r) | Err(r) => r,
    }
}

// Both arms are finished responses (the error arm is the early answer), so boxing one only
// adds noise.
#[allow(clippy::result_large_err)]
async fn webhook_inner(
    state: &AppState,
    hook_id: &str,
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Result<Response, Response> {
    let (project, secret) = state
        .delivery
        .open_hook(hook_id)
        .await
        .map_err(|e| ApiError::internal(e).into_response())?
        .ok_or_else(|| bare(StatusCode::NOT_FOUND))?;
    let bytes = axum::body::to_bytes(body, HOOK_BODY_MAX)
        .await
        .map_err(|_| bare(StatusCode::PAYLOAD_TOO_LARGE))?;
    let now = state.clock.now();
    if let Err(retry) = state
        .hook_limit
        .check(state.store.as_ref(), hook_id, now)
        .await
    {
        return Err(super::rate_limited(retry));
    }
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let unauthorized = || bare(StatusCode::UNAUTHORIZED);
    let ts: i64 = header("x-axl-timestamp")
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(unauthorized)?;
    if (now.unix_timestamp() - ts).abs() > HOOK_SKEW_SECS {
        return Err(unauthorized());
    }
    let signature = header("x-axl-signature").ok_or_else(unauthorized)?;
    if !crate::delivery::seal::verify(&secret, ts, &bytes, signature) {
        return Err(unauthorized());
    }
    let delivery_id = delivery_id(headers).map_err(IntoResponse::into_response)?;
    let body = parse_body(&bytes).map_err(IntoResponse::into_response)?;
    if body.project.is_some() {
        return Err(
            bad("project is not allowed on the webhook; its URL names the project").into_response(),
        );
    }
    if let Some(id) = &delivery_id {
        let seen = state
            .store
            .signal_seen(project, id)
            .await
            .map_err(|e| ApiError::internal(e).into_response())?;
        // The common replay is answered here without logging it; a concurrent one is caught
        // by the service's claim of the id and answered the same way.
        if seen {
            return Err(conflict().into_response());
        }
    }
    apply(
        state,
        body,
        project,
        SignalSource::Webhook,
        delivery_id,
        true,
    )
    .await
    .map_err(IntoResponse::into_response)
}

/// The largest task hook body accepted.
pub const TASK_HOOK_BODY_MAX: usize = 64 * 1024;

/// `POST /hooks/task/{hook_id}`: an event for the project's `work.triggers`, signed like the
/// delivery hook with the same hook id and secret. Checked in order: an unknown hook (or
/// webhooks off) is `404`; a body over 64 KB is `413`; over 60 a minute (its own bucket) is
/// `429`; missing or garbled headers, a timestamp more than 300 s off, a bad signature or no
/// `X-Axl-Delivery` is `401` (no body); a body that is not JSON is `400`; a delivery id
/// already seen is `409`. Then: no matching rule is `202 {"outcome":"ignored"}`, an event for a
/// key whose task is open is `200 {"outcome":"folded"}`, the project's hourly cap is `429`,
/// otherwise `202 {"outcome":"created","task":"axl-…"}`.
pub async fn task_webhook(
    State(state): State<AppState>,
    axum::extract::Path(hook_id): axum::extract::Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    match task_webhook_inner(&state, &hook_id, &headers, body).await {
        Ok(r) | Err(r) => r,
    }
}

#[allow(clippy::result_large_err)]
async fn task_webhook_inner(
    state: &AppState,
    hook_id: &str,
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Result<Response, Response> {
    use crate::service::triggers::{DELIVERY_FORGE, Outcome, TriggerService};
    let internal = |e: &dyn std::fmt::Display| ApiError::internal(e.to_string()).into_response();
    let (project, secret) = state
        .delivery
        .open_hook(hook_id)
        .await
        .map_err(|e| internal(&e))?
        .ok_or_else(|| bare(StatusCode::NOT_FOUND))?;
    let bytes = axum::body::to_bytes(body, TASK_HOOK_BODY_MAX)
        .await
        .map_err(|_| bare(StatusCode::PAYLOAD_TOO_LARGE))?;
    let now = state.clock.now();
    if let Err(retry) = state
        .hook_limit
        .check(state.store.as_ref(), &format!("task:{hook_id}"), now)
        .await
    {
        return Err(super::rate_limited(retry));
    }
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let unauthorized = || bare(StatusCode::UNAUTHORIZED);
    let ts: i64 = header("x-axl-timestamp")
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(unauthorized)?;
    if (now.unix_timestamp() - ts).abs() > HOOK_SKEW_SECS {
        return Err(unauthorized());
    }
    let signature = header("x-axl-signature").ok_or_else(unauthorized)?;
    if !crate::delivery::seal::verify(&secret, ts, &bytes, signature) {
        return Err(unauthorized());
    }
    let delivery_id = header(DELIVERY_HEADER)
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 200)
        .ok_or_else(unauthorized)?;
    // Parsed before the id is claimed, so a garbled body does not use the id up.
    let event: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| bad(format!("invalid event: {e}")).into_response())?;
    let host = project.to_string();
    if !state
        .store
        .claim_webhook_delivery(DELIVERY_FORGE, &host, delivery_id, now)
        .await
        .map_err(|e| internal(&e))?
    {
        return Err(conflict().into_response());
    }
    let project = state
        .store
        .get_project(project)
        .await
        .map_err(|e| internal(&e))?
        .ok_or_else(|| bare(StatusCode::NOT_FOUND))?;
    let triggers = TriggerService::new(
        state.store.clone(),
        state.clock.clone(),
        state.tasks.clone(),
        state.messages.clone(),
    );
    let outcome = triggers
        .webhook(&project, delivery_id, &event)
        .await
        .map_err(|e| internal(&e))?;
    // Finished only once the event is applied: a failed or capped one keeps its
    // `processing` claim, which a retry with the same id takes over after
    // `WEBHOOK_CLAIM_STALE`.
    if !matches!(outcome, Outcome::Capped) {
        state
            .store
            .finish_webhook_delivery(DELIVERY_FORGE, &host, delivery_id, now)
            .await
            .map_err(|e| internal(&e))?;
    }
    Ok(match outcome {
        Outcome::Ignored => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"outcome": "ignored"})),
        )
            .into_response(),
        Outcome::Folded(task) => (
            StatusCode::OK,
            Json(
                serde_json::json!({"outcome": "folded", "task": crate::domain::short_id(task.id)}),
            ),
        )
            .into_response(),
        Outcome::Created(task) => (
            StatusCode::ACCEPTED,
            Json(
                serde_json::json!({"outcome": "created", "task": crate::domain::short_id(task.id)}),
            ),
        )
            .into_response(),
        Outcome::Capped => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "this project's triggers created their 10 tasks this hour; try again later",
        )
        .into_response(),
    })
}
