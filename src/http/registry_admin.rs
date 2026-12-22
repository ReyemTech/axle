//! The owner's extension registry routes, for `axl registry` (`docs/extensions.md`). They
//! sit behind `admin::require_github_owner` (a `github` or `move` owner grant, or the admin
//! secret): a registry is a GitHub repository the server reads.
//!
//! - `GET /v1/admin/registry`: the subscribed registries and their entries;
//! - `POST /v1/admin/registry` `{"repo": "owner/repo[@rev]"}`: subscribe (or read again and
//!   turn back on);
//! - `POST /v1/admin/registry/refresh|disable|remove` `{"repo": "owner/repo"}`;
//! - `POST /v1/admin/registry/secret` `{"repo": "owner/repo"}`: a new signing secret for its
//!   remote calls, shown once.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::AppState;
use crate::delivery::engine::github::{GithubForge, GithubForgeOptions};
use crate::delivery::github::credentials::{GithubCredentials, StaticToken};
use crate::service::registry::{RegistryError, RegistryService};

/// Who the audit names for an owner request.
const ACTOR: &str = "owner";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/registry", get(list).post(add))
        .route("/admin/registry/refresh", post(refresh))
        .route("/admin/registry/disable", post(disable))
        .route("/admin/registry/remove", post(remove))
        .route("/admin/registry/secret", post(secret))
        .route("/admin/registry/approval", post(approve))
        .route("/admin/registry/extension-state", post(extension_state))
        .route("/admin/registry/audit", get(audit))
        .layer(DefaultBodyLimit::max(4 * 1024))
}

#[derive(Deserialize)]
struct RepoBody {
    repo: String,
}

#[derive(Deserialize)]
struct ApprovalBody {
    project_id: uuid::Uuid,
    registry_id: uuid::Uuid,
    name: String,
    version: String,
    mode: Option<String>,
    checksum: Option<String>,
}
#[derive(Deserialize)]
struct ExtensionStateBody {
    project_id: uuid::Uuid,
    registry_id: uuid::Uuid,
    name: String,
    version: String,
    state: String,
}

/// A forge with the scope's read credential, or none: a public repository is read
/// anonymously.
pub fn read_forge(state: &AppState) -> GithubForge {
    let read: Arc<dyn GithubCredentials> = match &state.github {
        Some(g) => g.read.clone(),
        None => Arc::new(StaticToken(None)),
    };
    GithubForge::new(
        state.config.github.api_url.clone(),
        read,
        state.clock.clone(),
        GithubForgeOptions {
            concurrency: 2,
            budget_percent: None,
        },
    )
}

/// The service over the read forge.
pub(crate) fn service(state: &AppState) -> RegistryService {
    RegistryService::new(
        state.store.clone(),
        state.clock.clone(),
        Arc::new(read_forge(state)),
        state.tasks.clone(),
        state.bus.clone(),
    )
}

fn answer<T: serde::Serialize>(r: Result<T, RegistryError>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(RegistryError::Store(e)) => super::ApiError::internal(e).into_response(),
        Err(e) => {
            let status = match &e {
                RegistryError::NotFound(_) => StatusCode::NOT_FOUND,
                RegistryError::Forge(_) => StatusCode::BAD_GATEWAY,
                RegistryError::ChecksumChanged(_) | RegistryError::Superseded => {
                    StatusCode::CONFLICT
                }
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

async fn list(State(state): State<AppState>) -> Response {
    answer(service(&state).list().await)
}

async fn add(State(state): State<AppState>, Json(b): Json<RepoBody>) -> Response {
    answer(service(&state).add(&b.repo, ACTOR).await)
}

async fn refresh(State(state): State<AppState>, Json(b): Json<RepoBody>) -> Response {
    answer(service(&state).refresh(&b.repo, ACTOR).await)
}

async fn disable(State(state): State<AppState>, Json(b): Json<RepoBody>) -> Response {
    answer(service(&state).disable(&b.repo, ACTOR).await)
}

async fn remove(State(state): State<AppState>, Json(b): Json<RepoBody>) -> Response {
    answer(service(&state).remove(&b.repo, ACTOR).await)
}

async fn secret(State(state): State<AppState>, Json(b): Json<RepoBody>) -> Response {
    let Some(key) = state.config.secret_key.as_ref() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "no_secret_key",
                "detail": "set AXL_SECRET_KEY to sign remote extension calls"
            })),
        )
            .into_response();
    };
    answer(service(&state).rotate_secret(&b.repo, key, ACTOR).await)
}

async fn approve(State(state): State<AppState>, Json(b): Json<ApprovalBody>) -> Response {
    let service = service(&state);
    let listed = match service.list().await {
        Ok(v) => v,
        Err(e) => return answer::<()>(Err(e)),
    };
    let entry = listed.iter().find(|r| r.id == b.registry_id).and_then(|r| {
        r.entries
            .iter()
            .find(|e| e.name == b.name && e.version == b.version)
    });
    let Some(entry) = entry else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"entry_not_found"})),
        )
            .into_response();
    };
    if entry.is_pack() && b.checksum.as_deref() != Some(&entry.checksum) {
        return answer::<()>(Err(RegistryError::BadSpec(
            "A pack approval requires the reviewed checksum.".into(),
        )));
    }
    answer(
        service
            .approve(
                b.project_id,
                b.registry_id,
                entry,
                b.mode.as_deref().unwrap_or("shadow"),
                ACTOR,
            )
            .await
            .map(|_| ()),
    )
}

async fn extension_state(
    State(state): State<AppState>,
    Json(b): Json<ExtensionStateBody>,
) -> Response {
    if !["enabled", "disabled"].contains(&b.state.as_str()) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error":"bad_state"})),
        )
            .into_response();
    }
    answer(
        service(&state)
            .set_extension_state(
                b.project_id,
                b.registry_id,
                &b.name,
                &b.version,
                &b.state,
                ACTOR,
            )
            .await
            .map(|_| ()),
    )
}

async fn audit(State(state): State<AppState>) -> Response {
    answer(service(&state).list_audit(200).await)
}
