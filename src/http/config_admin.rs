//! The owner's workspace config repo routes, for `axl config bind|status|sync`
//! (`docs/configuration.md`). Behind `admin::require_github_owner`, like the registry
//! routes: the bound repository is read through the forge.
//!
//! - `GET /v1/admin/config`: the binding, its sync state, the commit in force and how many
//!   changes wait for the owner;
//! - `POST /v1/admin/config/bind` `{"repo": "owner/repo", "branch"?, "trust_merges"?}`:
//!   bind (or re-bind) and sync once;
//! - `POST /v1/admin/config/sync`: read the bound branch's head now.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::AppState;
use crate::service::config_sync::{ConfigSyncError, ConfigSyncService};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/config", get(status))
        .route("/admin/config/bind", post(bind))
        .route("/admin/config/sync", post(sync))
        .layer(DefaultBodyLimit::max(4 * 1024))
}

#[derive(Deserialize)]
struct BindBody {
    repo: String,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    trust_merges: bool,
}

fn service(state: &AppState) -> ConfigSyncService {
    ConfigSyncService::new(
        state.store.clone(),
        state.clock.clone(),
        Arc::new(super::registry_admin::read_forge(state)),
    )
    .with_events(state.bus.clone())
}

fn answer<T: serde::Serialize>(r: Result<T, ConfigSyncError>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(ConfigSyncError::Store(e)) => super::ApiError::internal(e).into_response(),
        Err(e) => {
            let status = match &e {
                ConfigSyncError::NotBound => StatusCode::NOT_FOUND,
                ConfigSyncError::Forge(_) => StatusCode::BAD_GATEWAY,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            (
                status,
                Json(json!({ "error": e.class(), "detail": e.to_string() })),
            )
                .into_response()
        }
    }
}

async fn status(State(state): State<AppState>) -> Response {
    answer(service(&state).status().await)
}

async fn bind(State(state): State<AppState>, Json(b): Json<BindBody>) -> Response {
    answer(
        service(&state)
            .bind(&b.repo, b.branch.as_deref(), b.trust_merges)
            .await,
    )
}

async fn sync(State(state): State<AppState>) -> Response {
    answer(service(&state).sync().await)
}
