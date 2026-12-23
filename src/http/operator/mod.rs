//! `/v1/operator/*` (`docs/superpowers/specs/2026-12-23-public-operator-api-design.md`): the
//! API a paired phone or another operator client uses to act as the human. Only an operator
//! token reaches it (`fleet::admit`), and an operator token reaches nothing else but
//! `/v1/token/revoke`. Bearer only: there is no CSRF check because no cookie is read, so a
//! browser's UI session never authenticates here.
//!
//! Each route names the least [`OperatorRole`] it takes ([`require_operator`]); a token below it is
//! a 403 `{"error":"insufficient_role"}`. A route that writes runs its service call under
//! [`crate::service::autonomy::AutonomyService::changing`], as the UI's POSTs do.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::json;

use super::scope::RequestScope;
use super::{ApiError, AppState};
use crate::domain::{OperatorRole, TokenId};

/// The operator behind a request, set by `require_token` for an operator token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    pub token: TokenId,
    /// `None` only for a row written without one; it passes no role check.
    pub role: Option<OperatorRole>,
    pub label: String,
}

/// Each route takes at least the role its layer names (`require_operator`).
pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/operator/me",
        get(me).route_layer(middleware::from_fn_with_state(
            OperatorRole::Teammate,
            require_operator,
        )),
    )
}

/// Refuses a request whose operator is below `min`: 403 `wrong_token_kind` without an
/// operator (not reached past `fleet::admit`), 403 `insufficient_role` below `min`.
async fn require_operator(State(min): State<OperatorRole>, req: Request, next: Next) -> Response {
    let Some(op) = req.extensions().get::<Operator>() else {
        return ApiError::new(StatusCode::FORBIDDEN, "wrong_token_kind").into_response();
    };
    if !allows(op.role, min) {
        return ApiError::new(StatusCode::FORBIDDEN, "insufficient_role").into_response();
    }
    next.run(req).await
}

/// Whether `role` may call a route that takes at least `min`.
fn allows(role: Option<OperatorRole>, min: OperatorRole) -> bool {
    role.is_some_and(|r| r >= min)
}

/// Who this token is: its id, label and role, and the scope the request runs in.
async fn me(
    State(_state): State<AppState>,
    Extension(op): Extension<Operator>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
) -> Response {
    Json(json!({
        "token_id": op.token,
        "label": op.label,
        "role": op.role,
        "scope": { "id": scope.id, "name": scope.name },
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_order_least_first() {
        use OperatorRole::*;
        assert!(allows(Some(Owner), Device));
        assert!(allows(Some(Device), Device));
        assert!(allows(Some(Device), Teammate));
        assert!(!allows(Some(Teammate), Device));
        assert!(!allows(Some(Device), Owner));
        assert!(!allows(None, Teammate));
    }
}
