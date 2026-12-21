//! The owner's extension registry routes, for `axl registry` (`docs/extensions.md`). They
//! sit behind `admin::require_github_owner` (a `github` or `move` owner grant, or the admin
//! secret): a registry is a GitHub repository the server reads.
//!
//! - `GET /v1/admin/registry`: the subscribed registries and their entries;
//! - `POST /v1/admin/registry` `{"repo": "owner/repo[@rev]"}`: subscribe (or read again and
//!   turn back on);
//! - `POST /v1/admin/registry/refresh|disable|remove` `{"repo": "owner/repo"}`.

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
        .layer(DefaultBodyLimit::max(4 * 1024))
}

#[derive(Deserialize)]
struct RepoBody {
    repo: String,
}

/// The service over a forge with the scope's read credential, or none: a public registry
/// is read anonymously.
fn service(state: &AppState) -> RegistryService {
    let read: Arc<dyn GithubCredentials> = match &state.github {
        Some(g) => g.read.clone(),
        None => Arc::new(StaticToken(None)),
    };
    let forge = GithubForge::new(
        state.config.github.api_url.clone(),
        read,
        state.clock.clone(),
        GithubForgeOptions {
            concurrency: 2,
            budget_percent: None,
        },
    );
    RegistryService::new(state.store.clone(), state.clock.clone(), Arc::new(forge))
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
