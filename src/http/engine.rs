//! `/v1/engine/*`: the delivery engine's capabilities over HTTP, each a thin handler over
//! `service::engine_api`. The routes use `RouteAuth::Principal`, so `with_auth` signs their
//! callers in; without it the default sign-in applies (an agent token reads, the admin
//! secret or the UI session writes).
//!
//! | Route | Role |
//! |---|---|
//! | `GET /v1/engine/health?window=` | Viewer |
//! | `GET /v1/engine/activity?repo=&pr=&rule=&outcome=&task=&source=&cursor=&limit=` | Viewer |
//! | `GET /v1/engine/shadow?rule=&repo=&verdict=&cursor=&limit=` | Viewer |
//! | `GET /v1/engine/rules?project=` | Viewer |
//! | `PUT /v1/engine/rules/{rule}` `{owner, project?}` | Owner |
//! | `POST /v1/engine/actions` `{kind, repo, pr, head_sha, params}` + `Idempotency-Key` | Human |

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;

use super::AppState;
use crate::embed::{Caller, ExtRoutes, Role, RouteAuth, RouteSpec, ServerContext};
use crate::service::engine_api::{
    self, ActivityQuery, EngineApi, EngineApiError, ManualAction, ShadowQuery,
};
use crate::service::engine_health::HealthWindow;

/// The header `POST /v1/engine/actions` takes its idempotency key from.
pub const IDEMPOTENCY_HEADER: &str = "idempotency-key";

impl AppState {
    /// This scope's engine capabilities (`service::engine_api`).
    pub fn engine_api(&self) -> EngineApi {
        EngineApi {
            store: self.store.clone(),
            clock: self.clock.clone(),
            config: self.config.clone(),
            has_github: self.github.is_some(),
            runtime: self.engine.clone(),
            rules: self.engine_rules.clone(),
            handlers: {
                // Axle's own manual kinds, unless an embedder registered the same kind.
                let mut handlers = (*self.action_handlers).clone();
                let _ = handlers.register(std::sync::Arc::new(
                    crate::delivery::engine::checklist::PrChecklistItemHandler::new(
                        self.store.clone(),
                        self.clock.clone(),
                        self.bus.clone(),
                    ),
                ));
                std::sync::Arc::new(handlers)
            },
            bus: self.bus.clone(),
        }
    }
}

/// The core's `/v1/engine` route groups, one per role, mounted with the extension routes.
pub(crate) fn route_specs() -> Vec<RouteSpec> {
    vec![
        RouteSpec::new(
            "core-engine-read",
            "/v1/engine",
            RouteAuth::Principal {
                min_role: Role::Viewer,
            },
            ExtRoutes::new()
                .get("/health", health)
                .get("/activity", activity)
                .get("/shadow", shadow)
                .get("/rules", rules)
                .get("/wake/explain", wake_explain),
        ),
        RouteSpec::new(
            "core-engine-owner",
            "/v1/engine",
            RouteAuth::Principal {
                min_role: Role::Owner,
            },
            ExtRoutes::new().put("/rules/{rule}", set_rule),
        ),
        RouteSpec::new(
            "core-engine-human",
            "/v1/engine",
            RouteAuth::Principal {
                min_role: Role::Human,
            },
            ExtRoutes::new().post("/actions", act),
        ),
    ]
}

#[derive(Debug, Deserialize)]
struct WakeExplainQuery {
    task: Option<crate::domain::TaskId>,
    session: Option<crate::domain::SessionId>,
    limit: Option<u32>,
}

async fn wake_explain(
    State(server): State<ServerContext>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<WakeExplainQuery>,
) -> Response {
    let Some(scope) = caller.scope_context(&server) else {
        return not_served();
    };
    if q.task.is_none() && q.session.is_none() {
        return fail(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Provide task or session.",
        );
    }
    let rows = match scope
        .wake()
        .explain(q.task, q.session, q.limit.unwrap_or(50).clamp(1, 100))
        .await
    {
        Ok(rows) => rows,
        Err(e) => return super::ApiError::internal(e).into_response(),
    };
    let rows = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "trigger": row.trigger.as_str(),
                "task": row.task_id,
                "session": row.session_id,
                "outcome": row.outcome.as_str(),
                "reason": row.detail,
                "at": row.at.format(&time::format_description::well_known::Rfc3339).ok(),
            })
        })
        .collect::<Vec<_>>();
    Json(json!({ "rows": rows })).into_response()
}

fn fail(status: StatusCode, code: &str, detail: &str) -> Response {
    (status, Json(json!({ "error": code, "detail": detail }))).into_response()
}

impl IntoResponse for EngineApiError {
    fn into_response(self) -> Response {
        match self {
            Self::BadRequest(why) => fail(StatusCode::BAD_REQUEST, "bad_request", why),
            Self::Invalid(why) => fail(StatusCode::UNPROCESSABLE_ENTITY, "invalid", &why),
            Self::NotFound { code, detail } => fail(StatusCode::NOT_FOUND, code, &detail),
            Self::Conflict { code, detail } => fail(StatusCode::CONFLICT, code, &detail),
            Self::Store(e) => super::ApiError::internal(e).into_response(),
        }
    }
}

/// The admitted scope's engine; the auth layer only admits a scope this server serves.
fn api(server: &ServerContext, caller: &Caller) -> Option<EngineApi> {
    caller.scope_context(server).map(|s| s.engine())
}

fn not_served() -> Response {
    fail(StatusCode::FORBIDDEN, "scope_not_served", "no such scope")
}

#[derive(Debug, Default, Deserialize)]
struct HealthQuery {
    window: Option<String>,
}

async fn health(
    State(server): State<ServerContext>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<HealthQuery>,
) -> Response {
    let Some(api) = api(&server, &caller) else {
        return not_served();
    };
    let window = match q.window.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        None => HealthWindow::default(),
        Some(w) => match HealthWindow::parse(w) {
            Some(w) => w,
            None => {
                return EngineApiError::BadRequest("Window must be 1h, 24h or 7d.").into_response();
            }
        },
    };
    Json(engine_api::health_json(&api.health(window).await)).into_response()
}

async fn activity(
    State(server): State<ServerContext>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<ActivityQuery>,
) -> Response {
    let Some(api) = api(&server, &caller) else {
        return not_served();
    };
    match api.activity(&q).await {
        Ok(page) => Json(json!({
            "rows": page.rows.iter().map(engine_api::action_json).collect::<Vec<_>>(),
            "next_cursor": page.next_cursor,
        }))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn shadow(
    State(server): State<ServerContext>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<ShadowQuery>,
) -> Response {
    let Some(api) = api(&server, &caller) else {
        return not_served();
    };
    match api.shadow(&q).await {
        Ok(page) => Json(json!({
            "rows": page.rows.iter().map(engine_api::diff_json).collect::<Vec<_>>(),
            "next_cursor": page.next_cursor,
        }))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct RulesQuery {
    project: Option<String>,
}

async fn rules(
    State(server): State<ServerContext>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<RulesQuery>,
) -> Response {
    let Some(api) = api(&server, &caller) else {
        return not_served();
    };
    match api.rules(q.project.as_deref()).await {
        Ok(rules) => Json(json!({ "rules": rules })).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SetRule {
    owner: String,
    project: Option<String>,
}

async fn set_rule(
    State(server): State<ServerContext>,
    Extension(caller): Extension<Caller>,
    Path(rule): Path<String>,
    body: Result<Json<SetRule>, JsonRejection>,
) -> Response {
    let Some(api) = api(&server, &caller) else {
        return not_served();
    };
    let Ok(Json(body)) = body else {
        return EngineApiError::BadRequest("Send {\"owner\": \"engine\" or \"shadow\"}.")
            .into_response();
    };
    match api
        .set_rule_owner(&rule, body.owner.trim(), body.project.as_deref())
        .await
    {
        Ok(changed) => Json(json!({
            "rule": rule,
            "owner": body.owner.trim(),
            "project": body.project,
            "changed": changed,
        }))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn act(
    State(server): State<ServerContext>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    body: Result<Json<ManualAction>, JsonRejection>,
) -> Response {
    let Some(api) = api(&server, &caller) else {
        return not_served();
    };
    let Some(key) = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    else {
        return fail(
            StatusCode::BAD_REQUEST,
            "idempotency_key_required",
            "send an Idempotency-Key header",
        );
    };
    let Ok(Json(action)) = body else {
        return EngineApiError::BadRequest(
            "Send {\"kind\", \"repo\", \"pr\", \"head_sha\", \"params\"}.",
        )
        .into_response();
    };
    let subject = caller.subject().unwrap_or("unknown").to_string();
    match api.act(key, action, &subject).await {
        Ok(result) => Json(result).into_response(),
        Err(e) => e.into_response(),
    }
}
