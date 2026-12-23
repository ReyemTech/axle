//! Unauthenticated enrollment endpoints (spec §2): redeem a one-time code, or run the device
//! login. They sit outside bearer auth and are limited per client IP instead. Responses never
//! carry anything but the token itself, and always `Cache-Control: no-store`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::extract::State;
use axum::extract::connect_info::ConnectInfo;
use axum::http::{Extensions, HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, AppState};
use crate::service::enroll::PollReply;

/// Requests per minute per client IP, across `/enroll` and `/login/*`.
pub const ENROLL_PER_MINUTE: u32 = 10;

const INVALID_CODE: &str = "invalid or expired code";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/enroll", post(enroll))
        .route("/login/start", post(login_start))
        .route("/login/poll", post(login_poll))
        .layer(middleware::map_response(no_store))
}

/// Marks a response as uncacheable.
pub async fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// The client IP the per-IP limits are keyed by. With `trusted` set (the header a proxy
/// fills in), its right-most non-empty comma-separated entry, the one the nearest proxy
/// appended; a client cannot forge that one. It must parse as an IP address, otherwise (or
/// when the header is absent) the socket peer is used, so a caller cannot mint arbitrary keys.
/// `0.0.0.0` when the server was not started with connection info (tests).
pub fn client_ip(headers: &HeaderMap, extensions: &Extensions, trusted: Option<&str>) -> IpAddr {
    trusted
        .and_then(|name| headers.get(name))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').map(str::trim).find(|e| !e.is_empty()))
        .and_then(|e| e.parse().ok())
        .or_else(|| {
            extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip())
        })
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// Takes one request from the caller's per-IP bucket; the 429 response when it is empty.
async fn limit(
    state: &AppState,
    headers: &HeaderMap,
    extensions: &Extensions,
) -> Result<IpAddr, Box<Response>> {
    let ip = client_ip(
        headers,
        extensions,
        state.config.trusted_proxy_header.as_deref(),
    );
    match state
        .enroll_limit
        .check(state.store.as_ref(), &ip.to_string(), state.clock.now())
        .await
    {
        Ok(()) => Ok(ip),
        Err(retry_after) => Err(Box::new(super::rate_limited(retry_after))),
    }
}

/// The address to hand the client, or the 503 naming `AXL_PUBLIC_URL`.
fn advertised(state: &AppState, headers: &HeaderMap) -> Result<String, Box<Response>> {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    state.config.advertised_url(host).map_err(|e| {
        Box::new(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response())
    })
}

fn bad_request(error: &str) -> Response {
    ApiError::new(StatusCode::BAD_REQUEST, error).into_response()
}

/// The clash check (`docs/superpowers/specs/2026-11-29-machine-names-design.md`): `None`
/// when `host` is free for this machine, else the response refusing it (409
/// `{"error":"host_taken","detail":…}`). A caller
/// that already has a token (a re-login on the same machine) may send it as a bearer
/// token: that token's own use of the name does not count.
async fn host_refusal(
    state: &AppState,
    headers: &HeaderMap,
    host: &str,
) -> Result<Option<crate::domain::TokenId>, Box<Response>> {
    use crate::service::hosts::HostError;
    // An empty name (an older client) is left to the bridge's `unknown`, as before.
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(super::bearer);
    let except = match presented {
        Some(t) => match state.auth.verify(t, state.clock.now()).await {
            Ok(id) => id,
            Err(e) => return Err(Box::new(ApiError::internal(e).into_response())),
        },
        None => None,
    };
    let host = crate::bridge::sanitize_label(host);
    if host == crate::mcp::UNKNOWN {
        return Ok(except);
    }
    match state.hosts.check(&host, except).await {
        Ok(()) => Ok(except),
        Err(HostError::Taken(why)) => Err(Box::new(
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": "host_taken", "detail": why })),
            )
                .into_response(),
        )),
        Err(e) => Err(Box::new(ApiError::internal(e).into_response())),
    }
}

/// The live token a re-login presented, if any (`None` too when it cannot be checked).
async fn presented_token(state: &AppState, headers: &HeaderMap) -> Option<crate::domain::TokenId> {
    let t = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(super::bearer)?;
    state.auth.verify(t, state.clock.now()).await.ok().flatten()
}

/// A re-login handed out `token`: the token it presented is now the same machine's old one.
async fn note_replaced(state: &AppState, old: Option<crate::domain::TokenId>, token: &str) {
    if let Some(old) = old
        && let Err(e) = state.hosts.replaced(old, token).await
    {
        eprintln!("axl: could not record the replaced token: {e}");
    }
}

/// Whether a request's `purpose` is `operator`: a phone or client acting as the human
/// (`/v1/operator/*`). Its name is a device's, not a machine's, so the clash check and the
/// re-login bookkeeping do not apply.
fn is_operator(purpose: Option<&str>) -> bool {
    purpose == Some("operator")
}

#[derive(Deserialize)]
struct EnrollRequest {
    #[serde(default)]
    code: String,
    #[serde(default)]
    host: String,
    /// `node` for `axl node enroll`: only a node code is redeemed, and the reply names the
    /// node. A node's name is not a machine name, so the clash check does not apply.
    /// `operator` for a paired phone: only a pairing code is redeemed, for a `device` token.
    #[serde(default)]
    purpose: Option<String>,
}

async fn enroll(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(req): Json<EnrollRequest>,
) -> Response {
    let ip = match limit(&state, &headers, &extensions).await {
        Ok(ip) => ip,
        Err(res) => return *res,
    };
    // Before the store: a code is never consumed without being able to say where to connect.
    let server_url = match advertised(&state, &headers) {
        Ok(url) => url,
        Err(res) => return *res,
    };
    if req.purpose.as_deref() == Some("node") {
        return match state
            .enroll
            .exchange_for(
                &req.code,
                &req.host,
                Some(&ip.to_string()),
                crate::domain::EnrollmentPurpose::Node,
            )
            .await
        {
            Ok(Some((token, node))) => Json(json!({
                "token": token,
                "server_url": server_url,
                "node_id": node,
            }))
            .into_response(),
            Ok(None) => bad_request(INVALID_CODE),
            Err(e) => ApiError::internal(e).into_response(),
        };
    }
    if is_operator(req.purpose.as_deref()) {
        return match state
            .enroll
            .exchange_for(
                &req.code,
                &req.host,
                Some(&ip.to_string()),
                crate::domain::EnrollmentPurpose::Operator,
            )
            .await
        {
            Ok(Some((token, _))) => {
                Json(json!({ "token": token, "server_url": server_url })).into_response()
            }
            Ok(None) => bad_request(INVALID_CODE),
            Err(e) => ApiError::internal(e).into_response(),
        };
    }
    // Nor for a name another machine already uses: the code stays valid for another try.
    let replaces = match host_refusal(&state, &headers, &req.host).await {
        Ok(t) => t,
        Err(res) => return *res,
    };
    match state
        .enroll
        .exchange(&req.code, &req.host, Some(&ip.to_string()))
        .await
    {
        Ok(Some(token)) => {
            note_replaced(&state, replaces, &token).await;
            Json(json!({ "token": token, "server_url": server_url })).into_response()
        }
        Ok(None) => bad_request(INVALID_CODE),
        Err(e) => ApiError::internal(e).into_response(),
    }
}

#[derive(Deserialize)]
struct StartRequest {
    #[serde(default)]
    host: String,
    /// `operator`: the login mints an operator token (the approval picks its role).
    #[serde(default)]
    purpose: Option<String>,
}

/// The enrollment purpose a device login names: `operator`, else an agent machine's.
fn device_purpose(purpose: Option<&str>) -> crate::domain::EnrollmentPurpose {
    if is_operator(purpose) {
        crate::domain::EnrollmentPurpose::Operator
    } else {
        crate::domain::EnrollmentPurpose::Agent
    }
}

async fn login_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(req): Json<StartRequest>,
) -> Response {
    let ip = match limit(&state, &headers, &extensions).await {
        Ok(ip) => ip,
        Err(res) => return *res,
    };
    let server_url = match advertised(&state, &headers) {
        Ok(url) => url,
        Err(res) => return *res,
    };
    let purpose = device_purpose(req.purpose.as_deref());
    if purpose == crate::domain::EnrollmentPurpose::Agent
        && let Err(res) = host_refusal(&state, &headers, &req.host).await
    {
        return *res;
    }
    match state
        .enroll
        .start_device_for(&req.host, Some(&ip.to_string()), purpose)
        .await
    {
        Ok(start) => Json(json!({
            "device_code": start.device_code,
            "user_code": start.user_code,
            "verify_url": format!("{server_url}/ui/connect"),
            "interval": start.interval,
            "expires_in": start.expires_in,
        }))
        .into_response(),
        Err(e) => ApiError::internal(e).into_response(),
    }
}

#[derive(Deserialize)]
struct PollRequest {
    #[serde(default)]
    device_code: String,
    /// The `purpose` the login started with.
    #[serde(default)]
    purpose: Option<String>,
}

async fn login_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(req): Json<PollRequest>,
) -> Response {
    if let Err(res) = limit(&state, &headers, &extensions).await {
        return *res;
    }
    let server_url = match advertised(&state, &headers) {
        Ok(url) => url,
        Err(res) => return *res,
    };
    let purpose = device_purpose(req.purpose.as_deref());
    match state.enroll.poll_for(&req.device_code, purpose).await {
        Ok(PollReply::Token { token, .. }) => {
            // A re-login presents its old token on the poll that collects the new one.
            if purpose == crate::domain::EnrollmentPurpose::Agent {
                let old = presented_token(&state, &headers).await;
                note_replaced(&state, old, &token).await;
            }
            Json(json!({ "token": token, "server_url": server_url })).into_response()
        }
        Ok(PollReply::Pending) => bad_request("authorization_pending"),
        Ok(PollReply::SlowDown) => bad_request("slow_down"),
        Ok(PollReply::Denied) => bad_request("denied"),
        Ok(PollReply::Expired) => bad_request("expired"),
        Err(e) => ApiError::internal(e).into_response(),
    }
}
