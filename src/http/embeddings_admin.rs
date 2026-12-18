//! The owner's findings embeddings key (`service::embeddings`), behind `admin::require_owner`:
//!
//! - `PUT /v1/admin/findings/embeddings/{provider}/key`: seal and store it (`openai`:
//!   `{"api_key"}`; `bedrock`: `{"access_key_id", "secret_access_key"}`);
//! - `DELETE /v1/admin/findings/embeddings/{provider}/key`: revoke it.
//!
//! No answer holds the key.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, AppState};
use crate::service::embeddings::{self, KeyInput, ProviderKind};

#[derive(Deserialize)]
pub struct KeyRequest {
    api_key: Option<String>,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
}

fn provider(p: &str) -> Result<ProviderKind, ApiError> {
    ProviderKind::parse(p)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "provider must be openai or bedrock"))
}

pub async fn put_key(
    State(state): State<AppState>,
    Path(p): Path<String>,
    Json(req): Json<KeyRequest>,
) -> Response {
    let kind = match provider(&p) {
        Ok(k) => k,
        Err(r) => return r.into_response(),
    };
    let key = match req {
        KeyRequest {
            api_key: Some(k), ..
        } => KeyInput::ApiKey(k),
        KeyRequest {
            access_key_id: Some(access_key_id),
            secret_access_key: Some(secret_access_key),
            ..
        } => KeyInput::AwsKeys {
            access_key_id,
            secret_access_key,
        },
        _ => {
            return ApiError::new(
                StatusCode::BAD_REQUEST,
                "give api_key, or access_key_id and secret_access_key",
            )
            .into_response();
        }
    };
    match embeddings::store_key(
        &*state.store,
        state.config.secret_key.as_ref(),
        kind,
        key,
        state.clock.now(),
    )
    .await
    {
        Ok(()) => Json(json!({ "stored": true, "provider": kind.as_str() })).into_response(),
        Err(e @ embeddings::KeyError::NoSecretKey) => {
            ApiError::new(StatusCode::CONFLICT, e.to_string()).into_response()
        }
        Err(e @ embeddings::KeyError::Invalid(_)) => {
            ApiError::new(StatusCode::BAD_REQUEST, e.to_string()).into_response()
        }
        Err(embeddings::KeyError::Store(e)) => ApiError::internal(e).into_response(),
    }
}

pub async fn delete_key(State(state): State<AppState>, Path(p): Path<String>) -> Response {
    let kind = match provider(&p) {
        Ok(k) => k,
        Err(r) => return r.into_response(),
    };
    match embeddings::revoke_key(&*state.store, kind, state.clock.now()).await {
        Ok(revoked) => {
            Json(json!({ "revoked": revoked, "provider": kind.as_str() })).into_response()
        }
        Err(e) => ApiError::internal(e).into_response(),
    }
}
