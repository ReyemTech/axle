//! Sign-in for extension routes (`ServerBuilder::with_auth`): the host authenticates its
//! users, the core admits them. For every `RouteAuth::Principal` request the core runs, in
//! this order and whatever the host's `Authenticator` answered: scope admission over the
//! principal's grants, the per-`(subject, scope)` rate limit, CSRF for ambient
//! credentials, then the route's role.

use std::net::IpAddr;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::FutureExt;

use super::context::ServerContext;
use crate::config::ServerConfig;
use crate::domain::{Actor, ScopeId, TokenId};
use crate::http::rate_limit::RateLimiter;
use crate::http::scope::{GrantedScope, RequestScope, check_scope};
use crate::http::{ApiError, AppState, AuthToken};

/// The request header an ambient credential's CSRF token travels in.
pub const CSRF_HEADER: &str = "x-csrf-token";

/// Verifies the host's credential on a request and maps its user to grants.
#[async_trait::async_trait]
pub trait Authenticator: Send + Sync {
    /// `Ok(None)`: no credential of this authenticator on the request (the next one is
    /// asked; after the last, 401). `Err` is a 401 and stops the chain; so is a panic.
    async fn authenticate(&self, parts: &Parts) -> Result<Option<Principal>, AuthError>;
}

/// Why an `Authenticator` refused a request it recognised (an expired or forged
/// credential). The request is a 401; the message goes to the server log only.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct AuthError(pub String);

impl AuthError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// A user the host verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// The host's stable user id: logged, rate-limited by, and handed to handlers.
    pub subject: String,
    pub credential: Credential,
    /// The scopes this user may act in, each with a role. A grant for a scope this server
    /// does not serve, or one its `ScopeDirectory` does not list as active, is dropped.
    pub grants: Vec<Grant>,
}

impl Principal {
    /// A user who sent an explicit credential (an `Authorization` header).
    pub fn bearer(subject: impl Into<String>, grants: Vec<Grant>) -> Self {
        Self {
            subject: subject.into(),
            credential: Credential::Bearer,
            grants,
        }
    }

    /// A user whose browser sent the credential on its own (a cookie); `csrf` is the token
    /// the host issued for that session.
    pub fn ambient(
        subject: impl Into<String>,
        csrf: impl Into<String>,
        grants: Vec<Grant>,
    ) -> Self {
        Self {
            subject: subject.into(),
            credential: Credential::Ambient { csrf: csrf.into() },
            grants,
        }
    }
}

/// How the credential reached the server, which decides whether CSRF applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// Sent explicitly by the client (an `Authorization` header): no CSRF check.
    Bearer,
    /// Sent by the browser on its own (a cookie). The server always checks every request
    /// but GET and HEAD: `X-CSRF-Token` must equal `csrf`, and `Origin` (or, without one,
    /// `Sec-Fetch-Site: same-origin`) must be `AXL_PUBLIC_URL`'s origin or an allowed host.
    /// An empty `csrf` refuses every such request.
    Ambient { csrf: String },
}

/// One scope a principal may act in, and as what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    pub scope: ScopeId,
    pub role: Role,
}

impl Grant {
    pub fn new(scope: ScopeId, role: Role) -> Self {
        Self { scope, role }
    }
}

/// What a principal may do in a scope; each role includes the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Role {
    Viewer,
    Human,
    Owner,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Human => "human",
            Role::Owner => "owner",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who called an extension route, set by the route's auth layer (`Extension<Caller>`).
/// Handlers never see the raw credential.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Caller {
    /// `RouteAuth::Bearer`: an agent token, admitted to `scope`.
    Agent { token: TokenId, scope: ScopeId },
    /// `RouteAuth::Principal`: a principal admitted to `scope` with `role`.
    Principal {
        subject: String,
        scope: ScopeId,
        role: Role,
    },
    /// `RouteAuth::Public`: no credential.
    Anonymous,
}

impl Caller {
    /// The scope the request was admitted to; `None` for a public route.
    pub fn scope(&self) -> Option<ScopeId> {
        match self {
            Caller::Agent { scope, .. } | Caller::Principal { scope, .. } => Some(*scope),
            Caller::Anonymous => None,
        }
    }

    /// The principal's subject; `None` for an agent or a public request.
    pub fn subject(&self) -> Option<&str> {
        match self {
            Caller::Principal { subject, .. } => Some(subject),
            _ => None,
        }
    }

    /// The principal's role in its scope; `None` for an agent or a public request.
    pub fn role(&self) -> Option<Role> {
        match self {
            Caller::Principal { role, .. } => Some(*role),
            _ => None,
        }
    }

    /// Whom history credits: a principal acts as `Actor::Human` in its scope (record
    /// `subject` in the event's note). `None` for an agent token (it names no session) or
    /// a public request.
    pub fn actor(&self) -> Option<Actor> {
        matches!(self, Caller::Principal { .. }).then_some(Actor::Human)
    }

    /// The services of the scope the request was admitted to.
    pub fn scope_context(&self, server: &ServerContext) -> Option<super::ScopeContext> {
        server.scope(self.scope()?)
    }
}

// ---------------------------------------------------------------- the default sign-in

/// What a `Principal` route accepts without `with_auth`, so `axl serve` keeps its rules:
/// the admin secret or an `axl move` owner grant (Owner), an agent token (Viewer, in the
/// scopes it is granted), and the UI's cookie session (Ambient, with its CSRF token, Owner).
pub(crate) fn defaults(state: &AppState, scope: ScopeId) -> Vec<Arc<dyn Authenticator>> {
    vec![
        Arc::new(AdminAuth {
            state: state.clone(),
            scope,
        }),
        Arc::new(AgentTokenAuth {
            state: state.clone(),
        }),
        Arc::new(UiSessionAuth {
            state: state.clone(),
            scope,
        }),
    ]
}

fn bearer_value(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::http::bearer)
}

struct AdminAuth {
    state: AppState,
    scope: ScopeId,
}

#[async_trait::async_trait]
impl Authenticator for AdminAuth {
    async fn authenticate(&self, parts: &Parts) -> Result<Option<Principal>, AuthError> {
        let secret_ok = match (
            self.state.config.ui_auth.secret(),
            parts
                .headers
                .get(crate::http::admin::SECRET_HEADER)
                .and_then(|v| v.to_str().ok()),
        ) {
            (Some(want), Some(got)) => crate::ui::constant_time_eq(want.trim(), got.trim()),
            _ => false,
        };
        let grant_ok = match bearer_value(parts) {
            Some(t) if !secret_ok => {
                self.state
                    .admin_grants
                    .verify_for(
                        t,
                        self.state.clock.now(),
                        &[crate::http::admin::GrantPurpose::Move],
                    )
                    .await
            }
            _ => false,
        };
        Ok((secret_ok || grant_ok)
            .then(|| Principal::bearer("admin", vec![Grant::new(self.scope, Role::Owner)])))
    }
}

struct AgentTokenAuth {
    state: AppState,
}

#[async_trait::async_trait]
impl Authenticator for AgentTokenAuth {
    async fn authenticate(&self, parts: &Parts) -> Result<Option<Principal>, AuthError> {
        let Some(token) = bearer_value(parts) else {
            return Ok(None);
        };
        let verified = self
            .state
            .auth
            .verify_scoped(token, self.state.clock.now())
            .await
            .map_err(|e| AuthError::new(format!("verifying an agent token: {e}")))?;
        // Node tokens act only on the node routes; operator tokens, for now, only on
        // `/v1/operator/*`.
        use crate::domain::TokenKind;
        let verified =
            verified.filter(|v| !matches!(v.kind, TokenKind::Node | TokenKind::Operator));
        Ok(verified.map(|v| {
            let id = v.id;
            let grants = v
                .scopes
                .into_iter()
                .map(|s| Grant::new(s.id, Role::Viewer))
                .collect();
            Principal::bearer(format!("token:{id}"), grants)
        }))
    }
}

struct UiSessionAuth {
    state: AppState,
    scope: ScopeId,
}

#[async_trait::async_trait]
impl Authenticator for UiSessionAuth {
    async fn authenticate(&self, parts: &Parts) -> Result<Option<Principal>, AuthError> {
        let session = crate::ui::live_session(&self.state, &parts.headers)
            .await
            .map_err(|e| AuthError::new(format!("reading the UI session: {e}")))?;
        Ok(session.map(|session| {
            Principal::ambient(
                "ui",
                session.csrf,
                vec![Grant::new(self.scope, Role::Owner)],
            )
        }))
    }
}

// ---------------------------------------------------------------- the route layers

/// The `RouteAuth::Principal` layer's state.
#[derive(Clone)]
pub(crate) struct PrincipalGate {
    pub(crate) server: ServerContext,
    pub(crate) authenticators: Arc<[Arc<dyn Authenticator>]>,
    pub(crate) limit: Arc<RateLimiter<(String, ScopeId)>>,
    /// Names for `X-Axl-Scope`, by scope (a scope without one is named by its id).
    pub(crate) names: Arc<Vec<(ScopeId, String)>>,
    pub(crate) min_role: Role,
}

fn error(status: StatusCode, code: &str, detail: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({ "error": code, "detail": detail })),
    )
        .into_response()
}

fn unauthorized() -> Response {
    ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized").into_response()
}

/// The first principal an authenticator recognises. An error or a panic is `Err` (a
/// 401), never a pass.
async fn authenticate(
    authenticators: &[Arc<dyn Authenticator>],
    parts: &Parts,
) -> Result<Option<Principal>, ()> {
    for auth in authenticators {
        match AssertUnwindSafe(auth.authenticate(parts))
            .catch_unwind()
            .await
        {
            Ok(Ok(Some(principal))) => return Ok(Some(principal)),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => {
                eprintln!("axl: sign-in refused on {}: {e}", parts.uri.path());
                return Err(());
            }
            Err(_) => {
                eprintln!("axl: an authenticator panicked on {}", parts.uri.path());
                return Err(());
            }
        }
    }
    Ok(None)
}

pub(crate) async fn principal_gate(
    State(gate): State<PrincipalGate>,
    req: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    let principal = match authenticate(&gate.authenticators, &parts).await {
        Ok(Some(p)) => p,
        Ok(None) | Err(()) => return unauthorized(),
    };
    // 1. Scope admission: only grants for a scope this server holds and lists as active.
    let active = gate.server.directory().active();
    let mut admissible: Vec<(GrantedScope, Role)> = Vec::new();
    for grant in &principal.grants {
        if !active.contains(&grant.scope) || gate.server.scope(grant.scope).is_none() {
            continue;
        }
        let id = grant.scope.to_string();
        match admissible.iter_mut().find(|(g, _)| g.id == id) {
            Some((_, role)) => *role = (*role).max(grant.role),
            None => {
                let name = gate
                    .names
                    .iter()
                    .find(|(s, _)| *s == grant.scope)
                    .map_or_else(|| id.clone(), |(_, n)| n.clone());
                admissible.push((GrantedScope { id, name }, grant.role));
            }
        }
    }
    let granted: Vec<GrantedScope> = admissible.iter().map(|(g, _)| g.clone()).collect();
    let scope = match check_scope(&parts.headers, &granted) {
        Ok(scope) => scope,
        Err(refused) => return refused.into_response(),
    };
    let role = admissible
        .iter()
        .find(|(g, _)| g.id == scope.id)
        .map(|(_, r)| *r)
        .expect("check_scope returns one of the granted scopes");
    let Ok(scope_id) = scope.id.parse::<ScopeId>() else {
        return unauthorized();
    };
    // 2. Rate limit per (subject, scope).
    let now = gate.server.clock().now();
    if let Err(retry_after) = gate.limit.check((principal.subject.clone(), scope_id), now) {
        return crate::http::rate_limited(retry_after);
    }
    // 3. CSRF for ambient credentials on every request that may change something.
    if let Credential::Ambient { csrf } = &principal.credential
        && !matches!(parts.method, Method::GET | Method::HEAD)
    {
        let token_ok = !csrf.is_empty()
            && parts
                .headers
                .get(CSRF_HEADER)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|sent| crate::ui::constant_time_eq(sent, csrf));
        if !token_ok {
            return error(
                StatusCode::FORBIDDEN,
                "csrf_required",
                "send this session's CSRF token in X-CSRF-Token",
            );
        }
        if !origin_ok(gate.server.config(), &parts.headers) {
            return error(
                StatusCode::FORBIDDEN,
                "origin_refused",
                "this request's Origin is not this server's (AXL_PUBLIC_URL or AXL_ALLOWED_HOSTS)",
            );
        }
    }
    // 4. Role.
    if role < gate.min_role {
        return error(
            StatusCode::FORBIDDEN,
            "role_required",
            &format!(
                "this route needs the {} role; you are {role}",
                gate.min_role
            ),
        );
    }
    parts.extensions.insert(RequestScope(scope));
    parts.extensions.insert(Caller::Principal {
        subject: principal.subject,
        scope: scope_id,
        role,
    });
    next.run(Request::from_parts(parts, body)).await
}

/// Whether a request carrying an ambient credential comes from this server's own pages:
/// its `Origin` is `AXL_PUBLIC_URL`'s origin or an http(s) origin on an allowed host
/// (`AXL_ALLOWED_HOSTS`, plus loopback and the bind address); without an `Origin`,
/// `Sec-Fetch-Site: same-origin`. Neither: refused.
pub(crate) fn origin_ok(config: &ServerConfig, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return headers
            .get("sec-fetch-site")
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"same-origin"));
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let origin = origin.trim();
    if config
        .public_url
        .as_deref()
        .and_then(origin_of)
        .is_some_and(|public| public.eq_ignore_ascii_case(origin))
    {
        return true;
    }
    let lower = origin.to_ascii_lowercase();
    let Some(authority) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    else {
        return false;
    };
    !authority.is_empty()
        && !authority.contains(['/', '@', '?', '#'])
        && config.host_allowed(authority)
}

/// `scheme://authority` of an http(s) URL.
fn origin_of(url: &str) -> Option<&str> {
    let rest_at = url.find("://")? + 3;
    let end = url[rest_at..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| rest_at + i);
    Some(&url[..end])
}

/// The `RouteAuth::Bearer` layer, inside `require_token`: turns its extensions into a
/// `Caller`. A token admitted to a scope this server does not serve (or does not list as
/// active) is refused, as a principal's grant would be, so `Caller::scope_context` always
/// resolves in the handler.
pub(crate) async fn agent_caller(
    State(server): State<ServerContext>,
    mut req: Request,
    next: Next,
) -> Response {
    let token = req.extensions().get::<AuthToken>().map(|t| t.0);
    let scope = req
        .extensions()
        .get::<RequestScope>()
        .and_then(|s| s.0.id.parse::<ScopeId>().ok());
    let (Some(token), Some(scope)) = (token, scope) else {
        return unauthorized();
    };
    if !server.directory().active().contains(&scope) || server.scope(scope).is_none() {
        return error(
            StatusCode::FORBIDDEN,
            "scope_not_served",
            "this server does not serve that scope",
        );
    }
    req.extensions_mut().insert(Caller::Agent { token, scope });
    next.run(req).await
}

/// The `RouteAuth::Public` layer's state: a per-client-IP limit.
#[derive(Clone)]
pub(crate) struct PublicGate {
    pub(crate) state: AppState,
    pub(crate) limit: Arc<RateLimiter<IpAddr>>,
}

pub(crate) async fn public_gate(
    State(gate): State<PublicGate>,
    mut req: Request,
    next: Next,
) -> Response {
    let ip = crate::http::enroll::client_ip(
        req.headers(),
        req.extensions(),
        gate.state.config.trusted_proxy_header.as_deref(),
    );
    if let Err(retry_after) = gate.limit.check(ip, gate.state.clock.now()) {
        return crate::http::rate_limited(retry_after);
    }
    req.extensions_mut().insert(Caller::Anonymous);
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::origin_of;

    #[test]
    fn origin_of_strips_the_path() {
        assert_eq!(
            origin_of("https://axle.example.com/base/"),
            Some("https://axle.example.com")
        );
        assert_eq!(
            origin_of("http://10.0.0.7:7420"),
            Some("http://10.0.0.7:7420")
        );
        assert_eq!(origin_of("axle.example.com"), None);
    }
}
