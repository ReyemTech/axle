//! Generic delivery signals over HTTP: `POST /v1/delivery/report` for an agent token (behind
//! the `/v1` bearer auth) and the signed webhook `POST /hooks/delivery/{hook_id}`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use super::{ApiError, AppState};
use crate::delivery::signal::{ReportBody, ReportKind, SignalResult};
use crate::domain::{ProjectId, SignalSource};
use crate::service::delivery::DeliveryError;

/// The header naming a delivery, so a retried CI job is applied once.
pub const DELIVERY_HEADER: &str = "x-axl-delivery";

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

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

/// The report body, or a `400` naming what is wrong (an unknown field included).
pub(super) fn parse_body(bytes: &[u8]) -> Result<ReportBody, ApiError> {
    serde_json::from_slice(bytes).map_err(|e| bad(format!("invalid report: {e}")))
}

/// Validates `body` for `project` and applies it; a `202` with the result.
pub(super) async fn apply(
    state: &AppState,
    body: ReportBody,
    project: ProjectId,
    source: SignalSource,
    delivery_id: Option<String>,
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
    apply(&state, body, project.id, SignalSource::Cli, delivery_id).await
}

fn cap(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}
