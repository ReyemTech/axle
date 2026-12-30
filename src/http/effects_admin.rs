//! Owner-only inspection and manual retry for durable background effects.
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use super::{AppState, admin::Owner};
use crate::service::effects::EffectsService;
use crate::store::{ExtensionAuditWrite, QueuedEffect};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/effects", get(list))
        .route("/admin/effects/{id}/retry", post(retry))
}

#[derive(Serialize)]
struct EffectItem {
    id: String,
    kind: String,
    key: String,
    state: String,
    attempts: i64,
    max_attempts: i64,
    next_attempt_at: String,
    last_error_class: Option<String>,
    /// Whether `POST .../retry` would requeue it: dead and not a refused kind.
    retryable: bool,
    /// Why a dead row cannot be retried (`store::retry_refusal`).
    retry_refusal: Option<String>,
}

impl From<QueuedEffect> for EffectItem {
    fn from(effect: QueuedEffect) -> Self {
        let dead = effect.state == "dead";
        let refusal = crate::store::retry_refusal(&effect.kind, &effect.effect_key)
            .filter(|_| dead)
            .map(str::to_string);
        Self {
            retryable: dead && refusal.is_none(),
            retry_refusal: refusal,
            id: effect.id.to_string(),
            kind: effect.kind,
            key: effect.effect_key,
            state: effect.state,
            attempts: effect.attempts,
            max_attempts: effect.max_attempts,
            next_attempt_at: effect.next_attempt_at.to_string(),
            last_error_class: effect.last_error_class,
        }
    }
}

async fn list(State(state): State<AppState>, Extension(_owner): Extension<Owner>) -> Response {
    match EffectsService::new(state.store.clone())
        .list_stuck(state.clock.now(), 100)
        .await
    {
        Ok(rows) => {
            Json(json!({ "effects": rows.into_iter().map(EffectItem::from).collect::<Vec<_>>() }))
                .into_response()
        }
        Err(error) => super::ApiError::internal(error).into_response(),
    }
}

async fn retry(
    State(state): State<AppState>,
    Extension(_owner): Extension<Owner>,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return super::ApiError::new(StatusCode::NOT_FOUND, "no such effect").into_response();
    };
    let now = state.clock.now();
    match state
        .store
        .retry_dead_effect_audited(
            id,
            now,
            &ExtensionAuditWrite {
                id: Uuid::now_v7(),
                project_id: None,
                registry_id: None,
                extension_name: None,
                action: "effect_retry".into(),
                outcome: Some("requeued".into()),
                actor: Some("owner".into()),
                created_at: now,
            },
        )
        .await
    {
        Ok(true) => Json(json!({ "requeued": true })).into_response(),
        Ok(false) => super::ApiError::new(
            StatusCode::CONFLICT,
            "effect is not dead, or its kind cannot be retried",
        )
        .into_response(),
        Err(error) => super::ApiError::internal(error).into_response(),
    }
}
