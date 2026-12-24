//! Which scope a request runs in. A token carries a set of granted scopes; a request names
//! one in `X-Axl-Scope`, and the server accepts it only when the token grants that scope.
//! With a single grant the header may be left out.
//!
//! Tokens are server-level; the `token_grants` table says which scopes each may act in (every
//! token starts with the scope it was created in, the server's `default`, and `axl token
//! grant` adds more). [`granted_scopes`] is the one place that answers "what does this token
//! grant".

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, extract::Request};
use serde::Serialize;
use serde_json::json;

use super::{ApiError, AppState, AuthToken};
use crate::domain::{ScopeInfo, TokenId};

pub use crate::shared::protocol::{DEFAULT_SCOPE, SCOPE_HEADER};

/// A scope a token is granted: `{id, name}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GrantedScope {
    pub id: String,
    pub name: String,
}

/// The scope a request runs in, set by `require_token` once the check passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestScope(pub GrantedScope);

/// The active scopes `token` is granted (`token_grants`), by name.
pub async fn granted_scopes(
    state: &AppState,
    token: TokenId,
) -> Result<Vec<GrantedScope>, ApiError> {
    Ok(state
        .store
        .token_scopes(token)
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .map(|s| GrantedScope {
            id: s.id.to_string(),
            name: s.name,
        })
        .collect())
}

/// Why a request's scope was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRefusal {
    /// The header names a scope the token is not granted (or is not valid text).
    NotGranted {
        requested: String,
        granted: Vec<String>,
    },
    /// No header, and the token is granted more than one scope.
    Ambiguous { granted: Vec<String> },
}

impl ScopeRefusal {
    pub fn detail(&self) -> String {
        match self {
            Self::NotGranted { requested, granted } => format!(
                "this token is not granted scope {requested:?}; it is granted: {}",
                granted.join(", ")
            ),
            Self::Ambiguous { granted } => format!(
                "this token is granted several scopes ({}); name one in X-Axl-Scope",
                granted.join(", ")
            ),
        }
    }
}

impl IntoResponse for ScopeRefusal {
    fn into_response(self) -> Response {
        let error = match self {
            Self::NotGranted { .. } => "scope_not_granted",
            Self::Ambiguous { .. } => "scope_required",
        };
        (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": error, "detail": self.detail() })),
        )
            .into_response()
    }
}

/// The scope a request with these headers runs in, from `granted`: the one the header
/// names (by name or id), or the only grant when there is no header.
pub fn check_scope(
    headers: &HeaderMap,
    granted: &[GrantedScope],
) -> Result<GrantedScope, ScopeRefusal> {
    let names = || granted.iter().map(|g| g.name.clone()).collect::<Vec<_>>();
    let Some(raw) = headers.get(SCOPE_HEADER) else {
        return match granted {
            [only] => Ok(only.clone()),
            _ => Err(ScopeRefusal::Ambiguous { granted: names() }),
        };
    };
    let requested = raw.to_str().map(str::trim).unwrap_or_default();
    granted
        .iter()
        .find(|g| !requested.is_empty() && (g.name == requested || g.id == requested))
        .cloned()
        .ok_or_else(|| ScopeRefusal::NotGranted {
            requested: String::from_utf8_lossy(raw.as_bytes()).trim().to_string(),
            granted: names(),
        })
}

/// `GET /v1/scopes`: the scopes the caller's token is granted, `{"scopes": [{id, name}]}`.
pub async fn list(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
) -> Result<Response, ApiError> {
    let scopes = granted_scopes(&state, token).await?;
    Ok(Json(json!({ "scopes": scopes })).into_response())
}

/// Checks the request's scope against the token's active grants (read with the token by
/// `Store::check_token_scopes`): on success the request carries a `RequestScope` and this
/// is `None`; otherwise it is the refusal to send.
pub(crate) fn admit_granted(granted: Vec<ScopeInfo>, req: &mut Request) -> Option<Response> {
    let granted: Vec<GrantedScope> = granted
        .into_iter()
        .map(|s| GrantedScope {
            id: s.id.to_string(),
            name: s.name,
        })
        .collect();
    admit_scopes(&granted, req)
}

fn admit_scopes(granted: &[GrantedScope], req: &mut Request) -> Option<Response> {
    match check_scope(req.headers(), granted) {
        Ok(scope) => {
            req.extensions_mut().insert(RequestScope(scope));
            None
        }
        Err(refused) => Some(refused.into_response()),
    }
}

/// 403 `{"error":"scope_not_served"}`: the request was admitted to a scope this server
/// does not serve.
pub(crate) fn not_served() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "scope_not_served",
            "detail": "this server does not serve that scope",
        })),
    )
        .into_response()
}
