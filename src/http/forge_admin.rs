//! The owner's GitHub credential routes, for `axl github` (DE 6/8). They sit behind
//! `admin::require_github_owner` (a `github` or `move` owner grant, or the admin secret) and
//! act on this state's store, which is bound to its scope:
//!
//! - `GET /v1/admin/github`: what the server can do (API and web URLs, secret key, App);
//! - `GET /v1/admin/github/status`: per repo, the read and write credential, what it lacks,
//!   rate limit, webhook health, last observe; syncs App installations first;
//! - `GET /v1/admin/github/credentials`: the stored credentials, never their secrets;
//! - `POST /v1/admin/github/tokens`: check a token against every project repo and store it
//!   (`dry_run`: check only);
//! - `POST /v1/admin/github/app`: store the App's ID, private key and webhook secret, then
//!   read its installations;
//! - `POST /v1/admin/github/repos/sync`: list the installations' repositories and record
//!   them as projects (`service::forge_projects`);
//! - `POST /v1/admin/github/app/sync`: compare the App's settings on GitHub with Axle's
//!   manifest (`service::github_app_sync`); with `apply`, push webhook drift;
//! - `DELETE /v1/admin/github/credentials/{id}`: revoke one.
//!
//! No answer holds a token, key, webhook secret or sealed value. A credential stored while
//! the GitHub source is off (or a writing one while the server has no write provider)
//! answers `"restart": true`: it is used from the next start of the server.

use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::AppState;
use crate::delivery::github::app::OAuthClient;
use crate::delivery::github::credentials::{CredentialError, TokenPurpose};
use crate::service::forge_credentials::{
    ForgeCredentialError, ForgeCredentialService, error_class,
};
use crate::service::forge_status::{self, CredentialView};

/// How long a route waits for the App's installations before answering without them.
const SYNC_WAIT: Duration = Duration::from_secs(15);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/github", get(info))
        .route("/admin/github/status", get(status))
        .route("/admin/github/credentials", get(list))
        .route("/admin/github/credentials/{id}", delete(revoke))
        .route("/admin/github/tokens", post(store_token))
        .route("/admin/github/app", post(store_app))
        .route("/admin/github/app/sync", post(sync_app))
        .route("/admin/github/repos/sync", post(sync_repos))
        .layer(DefaultBodyLimit::max(64 * 1024))
}

/// `{"error": class, "detail": text}` with `status`.
fn fail(status: StatusCode, class: &str, detail: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": class, "detail": detail.into() })),
    )
        .into_response()
}

fn service_error(e: ForgeCredentialError) -> Response {
    let class = error_class(&e);
    let status = match &e {
        ForgeCredentialError::NoSecretKey | ForgeCredentialError::NoApp => StatusCode::CONFLICT,
        ForgeCredentialError::Rejected | ForgeCredentialError::AppKey(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        ForgeCredentialError::NoInstallation(_) => StatusCode::NOT_FOUND,
        ForgeCredentialError::Credential(c) => match c {
            CredentialError::AppAuth | CredentialError::AppKey => StatusCode::UNPROCESSABLE_ENTITY,
            CredentialError::Mint(_) | CredentialError::Unavailable => StatusCode::BAD_GATEWAY,
            _ => StatusCode::CONFLICT,
        },
        ForgeCredentialError::Store(_) => {
            return super::ApiError::internal(&e).into_response();
        }
    };
    let detail = match &e {
        ForgeCredentialError::NoSecretKey => {
            "storing a credential needs AXL_SECRET_KEY on the server".to_string()
        }
        _ => e.to_string(),
    };
    fail(status, class, detail)
}

/// The service, or 409 when no GitHub credential can exist on this server.
#[allow(clippy::result_large_err)]
fn service(state: &AppState) -> Result<ForgeCredentialService, Response> {
    match &state.credentials {
        Some(resolver) => Ok(ForgeCredentialService::new(
            state.store.clone(),
            state.clock.clone(),
            resolver.clone(),
        )),
        None => Err(fail(
            StatusCode::CONFLICT,
            "no_secret_key",
            "storing a credential needs AXL_SECRET_KEY on the server",
        )),
    }
}

/// A service over an empty resolver (no env token, App or key), for checking a token on a
/// server where no GitHub credential can be stored.
pub(crate) fn checker(state: &AppState) -> ForgeCredentialService {
    use crate::delivery::github::credentials::PurposeTokens;
    use crate::delivery::github::resolver::CredentialResolver;
    let resolver = CredentialResolver::new(
        state.store.clone(),
        state.clock.clone(),
        state.config.github.api_url.clone(),
        PurposeTokens {
            read: None,
            merge: None,
        },
        None,
        None,
        None,
    );
    ForgeCredentialService::new(
        state.store.clone(),
        state.clock.clone(),
        std::sync::Arc::new(resolver),
    )
}

/// Whether the GitHub source started on (else a first credential needs a restart).
fn source_on(state: &AppState) -> bool {
    state.github.is_some()
}

/// Whether a credential stored now is used only after a restart: the source is off, or it
/// writes and the server started without a write provider.
pub(crate) fn restart_needed(state: &AppState, writes: bool) -> bool {
    match &state.github {
        None => true,
        Some(g) => writes && g.merge.is_none(),
    }
}

async fn info(State(state): State<AppState>) -> Response {
    let mut info = forge_status::info(
        state.credentials.as_deref(),
        &state.config,
        source_on(&state),
    )
    .await;
    info.check_repos = match forge_status::project_repos(&*state.store).await {
        Ok(r) => r.len(),
        Err(e) => return super::ApiError::internal(e).into_response(),
    };
    Json(info).into_response()
}

/// Reads the App's installations, at most `SYNC_WAIT`; `None` without an App, on a failure
/// or a timeout (each logged).
async fn sync(svc: &ForgeCredentialService) -> Option<usize> {
    match tokio::time::timeout(SYNC_WAIT, svc.sync_installations()).await {
        Ok(Ok(r)) => Some(r.bound + r.refreshed),
        Ok(Err(ForgeCredentialError::NoApp)) => None,
        Ok(Err(e)) => {
            eprintln!("axl: GitHub App: sync: {}: {e}", error_class(&e));
            None
        }
        Err(_) => {
            eprintln!("axl: GitHub App: sync: timed out");
            None
        }
    }
}

async fn status(State(state): State<AppState>) -> Response {
    let Some(resolver) = state.credentials.clone() else {
        // No credential can exist: the status is the info, with nothing per repo resolved.
        let info = forge_status::info(None, &state.config, source_on(&state)).await;
        let repos = match forge_status::project_repos(&*state.store).await {
            Ok(r) => r,
            Err(e) => return super::ApiError::internal(e).into_response(),
        };
        return Json(forge_status::GithubStatus {
            info,
            credentials: Vec::new(),
            installations: Vec::new(),
            repos: repos
                .into_iter()
                .map(|repo| forge_status::RepoStatus {
                    repo,
                    read: Default::default(),
                    write: Default::default(),
                    rate_limit: None,
                    rate_limit_error: None,
                    webhook: None,
                    last_observed_at: None,
                })
                .collect(),
        })
        .into_response();
    };
    let svc = ForgeCredentialService::new(state.store.clone(), state.clock.clone(), resolver);
    if matches!(svc.resolver().app().await, Ok(Some(_))) {
        sync(&svc).await;
    }
    // This replica's buffered deliveries first, so its own latest ones show.
    if let Err(e) = state.webhook_health.flush(&*state.store).await {
        eprintln!("axl: webhook health: {e}");
    }
    match forge_status::status(&svc, &state.config, source_on(&state)).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => service_error(e),
    }
}

async fn list(State(state): State<AppState>) -> Response {
    let svc = match service(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match svc.list().await {
        Ok(rows) => {
            let views: Vec<CredentialView> = rows.iter().map(CredentialView::from).collect();
            Json(json!({ "credentials": views })).into_response()
        }
        Err(e) => service_error(e),
    }
}

async fn revoke(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Ok(id) = id.trim().parse::<Uuid>() else {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "a credential id is a UUID",
        );
    };
    let svc = match service(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match svc.revoke(id).await {
        Ok(true) => Json(json!({ "revoked": true })).into_response(),
        Ok(false) => fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "no current credential has that id",
        ),
        Err(e) => service_error(e),
    }
}

#[derive(Deserialize)]
struct TokenRequest {
    #[serde(default)]
    purpose: String,
    #[serde(default)]
    token: String,
    /// Check only; store nothing.
    #[serde(default)]
    dry_run: bool,
}

async fn store_token(State(state): State<AppState>, Json(req): Json<TokenRequest>) -> Response {
    let purpose = match req.purpose.trim() {
        "read" => TokenPurpose::Read,
        "merge" => TokenPurpose::Merge,
        _ => {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_purpose",
                "purpose is read or merge",
            );
        }
    };
    let token = req.token.trim().to_string();
    if token.is_empty() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "the token is empty",
        );
    }
    let svc = match (service(&state), req.dry_run) {
        (Ok(s), _) => s,
        // A check needs no stored credential: a resolver with nothing in it will do.
        (Err(_), true) => checker(&state),
        (Err(r), false) => return r,
    };
    if !req.dry_run && svc.resolver().secret_key().is_none() {
        return service_error(ForgeCredentialError::NoSecretKey);
    }
    let repos = match forge_status::project_repos(&*state.store).await {
        Ok(r) => r,
        Err(e) => return super::ApiError::internal(e).into_response(),
    };
    let token = SecretString::from(token);
    let check = match svc.check_pat(purpose, &token, &repos).await {
        Ok(c) => c,
        Err(e) => return service_error(e),
    };
    if req.dry_run {
        return Json(json!({ "check": check, "credential": null, "restart": false }))
            .into_response();
    }
    let restart = restart_needed(&state, purpose == TokenPurpose::Merge);
    let stored = svc
        .store_pat(
            purpose,
            token,
            "owner",
            Some(check.stored_json(state.clock.now())),
        )
        .await;
    match stored {
        Ok(info) => Json(json!({
            "check": check,
            "credential": CredentialView::from(&info),
            "restart": restart,
        }))
        .into_response(),
        Err(e) => service_error(e),
    }
}

#[derive(Deserialize)]
struct AppRequest {
    #[serde(default)]
    app_id: String,
    #[serde(default)]
    private_key: String,
    #[serde(default)]
    webhook_secret: Option<String>,
    /// The App's OAuth client (from the manifest conversion), for the install callback.
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
}

async fn store_app(State(state): State<AppState>, Json(req): Json<AppRequest>) -> Response {
    if req.app_id.trim().is_empty() || req.private_key.trim().is_empty() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_app",
            "app_id and private_key are required",
        );
    }
    let svc = match service(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let restart = restart_needed(&state, true);
    let webhook = req
        .webhook_secret
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // The OAuth client (the manifest conversion's), sealed with the App: the install
    // callback needs it to confirm who installed. Kept only when both parts are given.
    let oauth = OAuthClient::new(
        req.client_id.as_deref().unwrap_or_default(),
        req.client_secret.as_deref().unwrap_or_default(),
    );
    let oauth_stored = oauth.is_some();
    let info = match svc
        .store_app_with_oauth(req.app_id, &req.private_key, webhook, oauth, "owner")
        .await
    {
        Ok(info) => info,
        Err(e) => return service_error(e),
    };
    let installations = sync(&svc).await;
    Json(json!({
        "credential": CredentialView::from(&info),
        "installations": installations,
        "restart": restart,
        "env_app": svc.resolver().env_app(),
        "oauth_stored": oauth_stored,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ReposSyncRequest {
    /// One installation (its id); every installation bound to the scope when absent.
    #[serde(default)]
    installation: Option<String>,
}

/// How long `POST /v1/admin/github/repos/sync` waits for the listings.
const REPOS_SYNC_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// `POST /v1/admin/github/repos/sync`: lists the repositories of every installation bound to
/// the scope (or of `installation`) and records them as projects
/// (`service::forge_projects::reconcile_report`). Answers `{"accounts": [AccountReconcile]}`;
/// 404 `unknown_installation` when `installation` is not bound here, 409 `no_app` without
/// an App.
async fn sync_repos(State(state): State<AppState>, Json(req): Json<ReposSyncRequest>) -> Response {
    use crate::service::forge_projects::ForgeProjectService;
    let Some(resolver) = state.credentials.clone() else {
        return service_error(ForgeCredentialError::NoApp);
    };
    match resolver.app().await {
        Ok(Some(_)) => {}
        Ok(None) => return service_error(ForgeCredentialError::NoApp),
        Err(e) => return service_error(e.into()),
    }
    let svc = ForgeProjectService::new(state.store.clone(), state.clock.clone(), resolver)
        .with_events(state.bus.clone());
    let installation = req
        .installation
        .map(|i| i.trim().to_string())
        .filter(|i| !i.is_empty());
    match tokio::time::timeout(
        REPOS_SYNC_WAIT,
        svc.reconcile_report(installation.as_deref()),
    )
    .await
    {
        Ok(Ok(Some(accounts))) => Json(serde_json::json!({ "accounts": accounts })).into_response(),
        Ok(Ok(None)) => fail(
            StatusCode::NOT_FOUND,
            "unknown_installation",
            "no installation with that id is bound to this scope",
        ),
        Ok(Err(e)) => service_error(e),
        Err(_) => fail(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "GitHub did not answer in time",
        ),
    }
}

#[derive(Deserialize)]
struct SyncRequest {
    /// The webhook URL to compare with (and push); default the server's own
    /// (`AXL_PUBLIC_URL`), none without one.
    #[serde(default)]
    webhook_url: Option<String>,
    /// Push webhook drift (`PATCH /app/hook/config`); otherwise only compare.
    #[serde(default)]
    apply: bool,
}

/// `POST /v1/admin/github/app/sync`: the App's settings against the manifest
/// (`service::github_app_sync::AppSyncReport`). The result also updates the drift the
/// Needs you card shows. 409 `no_app` without an App.
async fn sync_app(State(state): State<AppState>, Json(req): Json<SyncRequest>) -> Response {
    use crate::service::github_app_sync::{CHECK_TIMEOUT, check, server_webhook_url};
    let Some(resolver) = state.credentials.clone() else {
        return service_error(ForgeCredentialError::NoApp);
    };
    let webhook_url = req
        .webhook_url
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .or_else(|| server_webhook_url(&state.config));
    let now = state.clock.now();
    let found = tokio::time::timeout(
        CHECK_TIMEOUT,
        check(&resolver, &*state.store, webhook_url, req.apply, now),
    )
    .await;
    match found {
        Ok(Ok(report)) => {
            state.app_drift.record(&report, now);
            Json(report).into_response()
        }
        Ok(Err(e)) => {
            if matches!(e, ForgeCredentialError::NoApp) {
                state.app_drift.clear();
            }
            service_error(e)
        }
        Err(_) => fail(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "GitHub did not answer in time",
        ),
    }
}
