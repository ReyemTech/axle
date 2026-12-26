//! `/v1/fleet/*` (plan `2026-12-21-fleets-2-run-queue-and-node.md` §4): the node routes
//! (stream, heartbeat, claim; a node token) and a run's routes (phase, log, finish,
//! git-token; that run's own token, with `X-Axl-Run-Epoch`). `admit` decides which token
//! kind may call which path, for every route behind `require_token`.

use std::convert::Infallible;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use super::{ApiError, AppState, AuthToken};
use crate::domain::{FleetRunId, TokenKind};
use crate::events::Event;
use crate::service::fleet::{FleetError, FleetService};
use crate::shared::fleet as wire;
use crate::store::{FleetNode, FleetRun};

/// The node routes: only a node token may call them.
const NODE_ROUTES: [&str; 3] = ["/v1/fleet/stream", "/v1/fleet/heartbeat", "/v1/fleet/claim"];

/// Whether a token of `kind` may call `path` (the request's full path): an agent token
/// everything but `/v1/fleet/*` and `/v1/operator/*`; a node token only the node routes; a
/// run token what an agent may, plus `/v1/fleet/runs/*` (each run route then checks the run
/// is its own); an operator token only `/v1/operator/*` and `/v1/token/revoke` (never
/// `/mcp`). Anything else is 403 `wrong_token_kind`.
pub fn admit(kind: TokenKind, path: &str) -> bool {
    let under = |prefix: &str| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let (fleet, operator) = (under("/v1/fleet"), under("/v1/operator"));
    match kind {
        TokenKind::Agent => !fleet && !operator,
        TokenKind::Node => NODE_ROUTES.contains(&path),
        TokenKind::Run => !operator && (!fleet || path.starts_with("/v1/fleet/runs/")),
        TokenKind::Operator => operator || path == "/v1/token/revoke",
    }
}

/// The fleet service for this request's scope.
pub fn service(state: &AppState) -> FleetService {
    FleetService::new(
        state.store.clone(),
        state.clock.clone(),
        state.bus.clone(),
        state.tasks.clone(),
        state.credentials.clone(),
        state.config.secret_key.clone(),
    )
    .with_lifecycle(state.lifecycle.clone())
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/fleet/stream", get(stream))
        .route("/fleet/heartbeat", post(heartbeat))
        .route("/fleet/claim", post(claim))
        .route("/fleet/runs/{id}/phase", post(phase))
        .route(
            "/fleet/runs/{id}/log",
            post(log).layer(DefaultBodyLimit::max(wire::LOG_BODY_MAX)),
        )
        .route("/fleet/runs/{id}/finish", post(finish))
        .route("/fleet/runs/{id}/git-token", post(git_token))
        .route("/fleet/runs/{id}/bundle", post(bundle))
        .route(
            "/fleet/runs/{id}/credential/status",
            post(run_credential_status),
        )
        .route("/fleet/runs/{id}/credential", post(run_credential))
}

fn error(e: FleetError) -> Response {
    match e {
        FleetError::RunLost => (
            StatusCode::CONFLICT,
            Json(json!({ "error": wire::RUN_LOST })),
        )
            .into_response(),
        FleetError::NoApp(reason) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "no_app", "detail": reason })),
        )
            .into_response(),
        FleetError::NoRun => ApiError::new(StatusCode::NOT_FOUND, "no such run").into_response(),
        FleetError::NoTask => ApiError::new(StatusCode::NOT_FOUND, "no such task").into_response(),
        FleetError::Refused(why) => ApiError::new(StatusCode::BAD_REQUEST, why).into_response(),
        e @ (FleetError::Store(_) | FleetError::Auth(_)) => ApiError::internal(e).into_response(),
    }
}

/// The caller's node; 403 for a node token whose node is gone.
async fn node(state: &AppState, token: crate::domain::TokenId) -> Result<FleetNode, Box<Response>> {
    match service(state).node_of(token).await {
        Ok(Some(n)) => Ok(n),
        Ok(None) => Err(Box::new(
            ApiError::new(StatusCode::FORBIDDEN, "wrong_token_kind").into_response(),
        )),
        Err(e) => Err(Box::new(error(e))),
    }
}

/// The run `id` when the caller's token is its run token, with the epoch the request says.
async fn run(
    state: &AppState,
    token: crate::domain::TokenId,
    id: FleetRunId,
    headers: &HeaderMap,
) -> Result<(FleetRun, i64), Box<Response>> {
    let run = service(state)
        .run_of(token, id)
        .await
        .map_err(|e| Box::new(error(e)))?;
    let epoch = headers
        .get(wire::EPOCH_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<i64>().ok())
        .ok_or_else(|| {
            Box::new(
                ApiError::new(StatusCode::BAD_REQUEST, "X-Axl-Run-Epoch is required")
                    .into_response(),
            )
        })?;
    Ok((run, epoch))
}

/// `GET /v1/fleet/stream`: hints for this node (`run_queued`, `run_cancel`, `node_drain`),
/// as SSE with a 15 s keep-alive. Nothing is replayed: the node also polls.
async fn stream(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
) -> Response {
    let me = match node(&state, token).await {
        Ok(n) => n.id,
        Err(res) => return *res,
    };
    let rx = state.bus.subscribe();
    let shutdown = state.shutdown.clone();
    let stream =
        futures_util::stream::unfold((rx, shutdown), move |(mut rx, shutdown)| async move {
            loop {
                let received = tokio::select! {
                    r = rx.recv() => r,
                    () = shutdown.wait() => return None,
                };
                match received {
                    Ok(Event::FleetHint {
                        fleet_hint,
                        node,
                        run,
                        task,
                        drain,
                    }) if node.is_none_or(|n| n == me) => {
                        let hint = wire::StreamHint {
                            kind: fleet_hint.clone(),
                            run: run.map(|r| r.as_uuid()),
                            task: task.map(|t| t.as_uuid()),
                            drain,
                        };
                        let data = serde_json::to_string(&hint).unwrap_or_default();
                        let sse = SseEvent::default().event(fleet_hint).data(data);
                        return Some((Ok::<_, Infallible>(sse), (rx, shutdown)));
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return None,
                }
            }
        });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
        .into_response()
}

async fn heartbeat(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(hb): Json<wire::Heartbeat>,
) -> Response {
    let n = match node(&state, token).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    match service(&state).heartbeat(&n, hb).await {
        Ok(reply) => Json(reply).into_response(),
        Err(e) => error(e),
    }
}

/// `POST /v1/fleet/claim`: 200 with the run, or 204 when there is nothing to take.
async fn claim(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Json(req): Json<wire::ClaimRequest>,
) -> Response {
    let n = match node(&state, token).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    match service(&state).claim(&n, &req).await {
        Ok(Some(claimed)) => Json(claimed).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(e),
    }
}

async fn phase(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Path(id): Path<FleetRunId>,
    headers: HeaderMap,
    Json(report): Json<wire::PhaseReport>,
) -> Response {
    let (r, epoch) = match run(&state, token, id, &headers).await {
        Ok(r) => r,
        Err(res) => return *res,
    };
    match service(&state).phase(&r, epoch, &report).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(e),
    }
}

async fn log(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Path(id): Path<FleetRunId>,
    headers: HeaderMap,
    Json(upload): Json<wire::LogUpload>,
) -> Response {
    let (r, epoch) = match run(&state, token, id, &headers).await {
        Ok(r) => r,
        Err(res) => return *res,
    };
    match service(&state).log(&r, epoch, &upload).await {
        Ok(reply) => Json(reply).into_response(),
        Err(e) => error(e),
    }
}

async fn finish(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Path(id): Path<FleetRunId>,
    headers: HeaderMap,
    Json(report): Json<wire::FinishReport>,
) -> Response {
    let (r, epoch) = match run(&state, token, id, &headers).await {
        Ok(r) => r,
        Err(res) => return *res,
    };
    match service(&state).finish(&r, epoch, report).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(e),
    }
}

/// `POST /v1/fleet/runs/{id}/git-token`: a short-lived App token for the run's repository,
/// or 409 `no_app` with the reason (the node then uses the machine's own credentials).
async fn git_token(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Path(id): Path<FleetRunId>,
    headers: HeaderMap,
) -> Response {
    let (r, epoch) = match run(&state, token, id, &headers).await {
        Ok(r) => r,
        Err(res) => return *res,
    };
    if r.lease_epoch != epoch || !r.status.is_live() {
        return error(FleetError::RunLost);
    }
    match service(&state).git_token(&r).await {
        Ok(t) => Json(t).into_response(),
        Err(e) => error(e),
    }
}

/// How long the bundle waits for sources still being read (the node's requests time out at
/// 20 s).
const BUNDLE_READ_WAIT: std::time::Duration = std::time::Duration::from_secs(12);

/// `POST /v1/fleet/runs/{id}/bundle`: the run project's composed instructions, its served
/// skills as files and the plugins it installs itself (docs/fleets.md, "Skills and plugins on
/// a run").
async fn bundle(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Path(id): Path<FleetRunId>,
    headers: HeaderMap,
) -> Response {
    let (r, epoch) = match run(&state, token, id, &headers).await {
        Ok(r) => r,
        Err(res) => return *res,
    };
    if r.lease_epoch != epoch || !r.status.is_live() {
        return error(FleetError::RunLost);
    }
    let built = async {
        let project = state.store.get_project(r.project_id).await?;
        let effective =
            crate::service::settings::effective(&*state.store, project.as_ref().map(|p| p.id))
                .await?;
        // A source whose commit is not cached yet (after a restart) is read in the background:
        // wait for it, bounded below the node's request timeout, as the run asks only once.
        let deadline = tokio::time::Instant::now() + BUNDLE_READ_WAIT;
        let served = loop {
            let s = state.session_skills(project.as_ref()).await?;
            let cold = s
                .dropped
                .iter()
                .any(|d| d.reason.starts_with(crate::service::skills::NOT_READ_YET));
            if !cold || tokio::time::Instant::now() >= deadline {
                break s;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        };
        let pending = served
            .dropped
            .iter()
            .filter(|d| d.reason.starts_with(crate::service::skills::NOT_READ_YET))
            .map(|d| d.source.clone())
            .collect();
        let c = crate::service::context::compose_with(&effective, &served, None);
        let skills = served
            .skills
            .iter()
            // The same check the MCP Skills extension makes: a lowercase name, no path that
            // leaves the skill's folder.
            .filter(|x| crate::mcp::skills::skill(x).is_some())
            .map(|x| wire::BundleSkill {
                name: x.name.clone(),
                files: crate::mcp::skills::local_files(x),
            })
            .collect();
        let plugins =
            crate::service::plugin_asks::auto_installs(&*state.store, project.as_ref()).await?;
        Ok::<_, crate::store::StoreError>(wire::RunBundle {
            instructions: c.instructions,
            bundle_rev: c.bundle_rev,
            skills,
            plugins,
            pending,
        })
    };
    match built.await {
        Ok(b) => Json(b).into_response(),
        Err(e) => ApiError::internal(e).into_response(),
    }
}

async fn run_credential(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Path(id): Path<FleetRunId>,
    headers: HeaderMap,
) -> Response {
    let (r, epoch) = match run(&state, token, id, &headers).await {
        Ok(r) => r,
        Err(res) => return *res,
    };
    let Some(node) = r.node_id else {
        return ApiError::new(StatusCode::CONFLICT, "run_lost").into_response();
    };
    match service(&state).fetch_run_api_key(&r, node, epoch).await {
        Ok(Some(credential)) => {
            let mut response = Json(wire::RunCredential {
                provider: credential.provider.clone(),
                env: credential.env.clone(),
                files: credential
                    .files
                    .iter()
                    .map(|file| wire::RunCredentialFile {
                        env_name: file.env_name.clone(),
                        file_name: file.file_name.clone(),
                        contents: file.contents.clone(),
                    })
                    .collect(),
            })
            .into_response();
            response.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store"),
            );
            response
        }
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => ApiError::internal(e).into_response(),
    }
}

async fn run_credential_status(
    State(state): State<AppState>,
    Extension(AuthToken(token)): Extension<AuthToken>,
    Path(id): Path<FleetRunId>,
    headers: HeaderMap,
) -> Response {
    let (r, epoch) = match run(&state, token, id, &headers).await {
        Ok(r) => r,
        Err(res) => return *res,
    };
    if r.lease_epoch != epoch || !r.status.is_live() {
        return error(FleetError::RunLost);
    }
    let Some(node) = r.node_id else {
        return ApiError::new(StatusCode::CONFLICT, "run_lost").into_response();
    };
    match service(&state).run_api_key_available(&r, node).await {
        Ok(true) => StatusCode::OK.into_response(),
        Ok(false) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => ApiError::internal(e).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_kinds_reach_their_routes_only() {
        use TokenKind::*;
        for (kind, path, ok) in [
            (Agent, "/mcp", true),
            (Agent, "/v1/register", true),
            (Agent, "/v1/fleet/claim", false),
            (Agent, "/v1/fleet/runs/x/log", false),
            (Node, "/mcp", false),
            (Node, "/v1/register", false),
            (Node, "/v1/fleet/claim", true),
            (Node, "/v1/fleet/heartbeat", true),
            (Node, "/v1/fleet/stream", true),
            (Node, "/v1/fleet/runs/x/log", false),
            (Run, "/mcp", true),
            (Run, "/v1/register", true),
            (Run, "/v1/fleet/runs/x/finish", true),
            (Run, "/v1/fleet/claim", false),
            (Run, "/v1/fleet/heartbeat", false),
            (Agent, "/v1/operator/me", false),
            (Node, "/v1/operator/me", false),
            (Run, "/v1/operator/me", false),
            (Operator, "/v1/operator/me", true),
            (Operator, "/v1/operator", true),
            (Operator, "/v1/token/revoke", true),
            (Operator, "/v1/operatorx", false),
            (Operator, "/mcp", false),
            (Operator, "/v1/tasks", false),
            (Operator, "/v1/register", false),
            (Operator, "/v1/fleet/claim", false),
        ] {
            assert_eq!(admit(kind, path), ok, "{kind} on {path}");
        }
    }
}
