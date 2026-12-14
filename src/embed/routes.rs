//! Extension HTTP routes (`ServerBuilder::with_routes`).
//!
//! The server owns the middleware: version headers, request timing and compression wrap
//! every extension route (outermost first), then the route's `RouteAuth` layer, then the
//! layers the extension added with `ExtRoutes::layer`. An extension cannot remove or
//! reorder the server's layers.

use std::convert::Infallible;
use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::handler::Handler;
use axum::http::Method;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{MethodFilter, MethodRouter, Route};
use tower_layer::Layer;
use tower_service::Service;

use super::auth::{self, Authenticator, PrincipalGate, PublicGate, Role};
use super::builder::BuildError;
use super::context::ServerContext;
use crate::domain::ScopeId;
use crate::http::AppState;
use crate::http::rate_limit::RateLimiter;

/// The state extension handlers get (`State<RouteState>`): the server's context.
pub type RouteState = ServerContext;

/// Path prefixes the core serves; no extension route may sit at or under one.
pub const RESERVED_PREFIXES: [&str; 9] = [
    "/v1",
    "/mcp",
    "/ui",
    "/hooks",
    "/healthz",
    "/readyz",
    "/install.sh",
    "/metrics",
    "/favicon.ico",
];

/// Who may call a group of extension routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAuth {
    /// An agent bearer token, as `/v1`: the token check, `X-Axl-Scope` admission and the
    /// per-token rate limit. Handlers get `Caller::Agent`.
    Bearer,
    /// A principal from `with_auth` (or, without it, the default sign-in): scope
    /// admission, the per-subject rate limit, CSRF for ambient credentials, then
    /// `min_role`. Handlers get `Caller::Principal`.
    Principal { min_role: Role },
    /// No credential: the handler verifies its own (a signed webhook). Per-client-IP rate
    /// limit. Handlers get `Caller::Anonymous`.
    Public,
}

type LayerFn = Arc<dyn Fn(Router<RouteState>) -> Router<RouteState> + Send + Sync>;

/// An extension's routes. Each `(method, path)` is recorded, so `build()` refuses a
/// duplicate or a reserved path before axum would panic on it.
#[derive(Clone, Default)]
pub struct ExtRoutes {
    routes: Vec<(Method, String, MethodRouter<RouteState>)>,
    layers: Vec<LayerFn>,
}

impl ExtRoutes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Serves `method` requests for `path` (relative to the spec's prefix; `/` is the
    /// prefix itself) with `handler`. axum's path syntax: `/{id}`, `/{*rest}`.
    pub fn route<H, T>(mut self, method: Method, path: &str, handler: H) -> Self
    where
        H: Handler<T, RouteState>,
        T: 'static,
    {
        let filter = MethodFilter::try_from(method.clone()).unwrap_or(MethodFilter::GET);
        self.routes
            .push((method, path.to_string(), axum::routing::on(filter, handler)));
        self
    }

    pub fn get<H: Handler<T, RouteState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.route(Method::GET, path, handler)
    }

    pub fn post<H: Handler<T, RouteState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.route(Method::POST, path, handler)
    }

    pub fn put<H: Handler<T, RouteState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.route(Method::PUT, path, handler)
    }

    pub fn patch<H: Handler<T, RouteState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.route(Method::PATCH, path, handler)
    }

    pub fn delete<H: Handler<T, RouteState>, T: 'static>(self, path: &str, handler: H) -> Self {
        self.route(Method::DELETE, path, handler)
    }

    /// Wraps these routes (only these: a request no route matches never runs it) in
    /// `layer`, inside the server's layers and the `RouteAuth` check.
    pub fn layer<L>(mut self, layer: L) -> Self
    where
        L: Layer<Route> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        self.layers
            .push(Arc::new(move |router| router.route_layer(layer.clone())));
        self
    }

    /// Every `(method, path)` registered, paths relative to the prefix.
    pub fn paths(&self) -> Vec<(Method, String)> {
        self.routes
            .iter()
            .map(|(m, p, _)| (m.clone(), p.clone()))
            .collect()
    }
}

/// A group of extension routes under one prefix, behind one `RouteAuth`.
#[derive(Clone)]
pub struct RouteSpec {
    /// Unique among route specs; names the group in a `BuildError`.
    pub name: &'static str,
    /// A static path such as `/api` (no parameters, no trailing `/`), outside every
    /// reserved prefix.
    pub prefix: &'static str,
    pub auth: RouteAuth,
    pub routes: ExtRoutes,
}

impl RouteSpec {
    pub fn new(
        name: &'static str,
        prefix: &'static str,
        auth: RouteAuth,
        routes: ExtRoutes,
    ) -> Self {
        Self {
            name,
            prefix,
            auth,
            routes,
        }
    }
}

/// `prefix` + `path`, the path a route is served at.
fn full_path(prefix: &str, path: &str) -> String {
    if path == "/" {
        prefix.to_string()
    } else {
        format!("{prefix}{path}")
    }
}

/// `path` with every parameter's name dropped: two paths of one shape conflict in axum.
fn shape(path: &str) -> String {
    path.split('/')
        .map(|seg| {
            if seg.starts_with("{*") {
                "{*}"
            } else if seg.starts_with('{') {
                "{}"
            } else {
                seg
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn reserved(path: &str) -> bool {
    RESERVED_PREFIXES.iter().any(|r| {
        path == *r
            || path
                .strip_prefix(r)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn invalid(path: String, reason: &'static str) -> BuildError {
    BuildError::InvalidPath { path, reason }
}

/// Checks every spec: unique names, valid static prefixes outside the reserved ones, and no
/// two routes on one method and path shape. Last, mounts them all on a scratch router, so
/// any conflict axum would find is a `BuildError` here, not a panic later.
pub(crate) fn validate(specs: &[RouteSpec]) -> Result<(), BuildError> {
    let mut names = std::collections::HashSet::new();
    // (method, shape) -> (path, spec name); shape -> path.
    let mut taken: Vec<(Method, String, String, &'static str)> = Vec::new();
    for spec in specs {
        if !super::builder::valid_name(spec.name) {
            return Err(BuildError::InvalidName {
                kind: "routes",
                name: spec.name.to_string(),
            });
        }
        if !names.insert(spec.name) {
            return Err(BuildError::DuplicateName {
                kind: "routes",
                name: spec.name.to_string(),
            });
        }
        let prefix = spec.prefix;
        let static_segments = prefix.strip_prefix('/').is_some_and(|rest| {
            !rest.is_empty()
                && rest.split('/').all(|seg| {
                    !seg.is_empty()
                        && seg
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
                })
        });
        if !static_segments {
            return Err(invalid(
                prefix.to_string(),
                "a prefix is a static path such as /api, with no parameters and no trailing /",
            ));
        }
        if reserved(prefix) {
            return Err(BuildError::ReservedPath {
                path: prefix.to_string(),
            });
        }
        for (method, path, _) in &spec.routes.routes {
            if MethodFilter::try_from(method.clone()).is_err() {
                return Err(invalid(path.clone(), "unsupported HTTP method"));
            }
            if !path.starts_with('/') || (path.len() > 1 && path.ends_with('/')) {
                return Err(invalid(
                    path.clone(),
                    "a route path starts with / and has no trailing /",
                ));
            }
            let full = full_path(prefix, path);
            if reserved(&full) {
                return Err(BuildError::ReservedPath { path: full });
            }
            let full_shape = shape(&full);
            for (m, other_shape, other_path, other_spec) in &taken {
                let clash = *other_shape == full_shape && (*other_path != full || m == method);
                if clash {
                    return Err(BuildError::RouteConflict {
                        method: method.to_string(),
                        path: full,
                        with: format!("{m} {other_path} ({other_spec})"),
                    });
                }
            }
            taken.push((method.clone(), full_shape, full, spec.name));
        }
    }
    let paths: Vec<(Method, String)> = specs
        .iter()
        .flat_map(|spec| {
            spec.routes
                .routes
                .iter()
                .map(|(m, p, _)| (m.clone(), full_path(spec.prefix, p)))
        })
        .collect();
    let dry_run = std::panic::catch_unwind(move || {
        let mut router: Router<()> = Router::new();
        for (method, path) in paths {
            let filter = MethodFilter::try_from(method).unwrap_or(MethodFilter::GET);
            router = router.route(&path, axum::routing::on(filter, || async {}));
        }
    });
    dry_run.map_err(|panic| {
        let why = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "axum refused the routes".into());
        BuildError::RouteConflict {
            method: String::new(),
            path: String::new(),
            with: why,
        }
    })
}

/// What the route layers share across `Server::router` calls.
#[derive(Clone)]
pub(crate) struct Mount {
    pub(crate) specs: Vec<RouteSpec>,
    /// The host's authenticators; `None`: the default sign-in.
    pub(crate) authenticators: Option<Arc<[Arc<dyn Authenticator>]>>,
    pub(crate) principal_limit: Arc<RateLimiter<(String, ScopeId)>>,
    pub(crate) public_limit: Arc<RateLimiter<std::net::IpAddr>>,
    pub(crate) names: Arc<Vec<(ScopeId, String)>>,
}

impl Mount {
    pub(crate) fn new(
        specs: Vec<RouteSpec>,
        authenticators: Option<Vec<Arc<dyn Authenticator>>>,
        config: &crate::config::ServerConfig,
        names: Vec<(ScopeId, String)>,
    ) -> Self {
        Self {
            specs,
            authenticators: authenticators.map(Into::into),
            principal_limit: Arc::new(RateLimiter::new(
                config.rate_limit_per_sec,
                config.rate_limit_burst,
            )),
            public_limit: Arc::new(RateLimiter::new(
                config.rate_limit_per_sec,
                config.rate_limit_burst,
            )),
            names: Arc::new(names),
        }
    }

    /// Every spec's routes behind its auth layer, as one router for `http::router_with`.
    pub(crate) fn router(&self, state: &AppState, server: ServerContext) -> Router {
        let mut out = Router::new();
        for spec in &self.specs {
            // An empty group serves nothing (and axum refuses a layer on no routes).
            if spec.routes.routes.is_empty() {
                continue;
            }
            let mut routes: Router<RouteState> = Router::new();
            for (_, path, method_router) in &spec.routes.routes {
                routes = routes.route(&full_path(spec.prefix, path), method_router.clone());
            }
            for layer in &spec.routes.layers {
                routes = layer(routes);
            }
            let routes: Router = routes.with_state(server.clone());
            let routes = match spec.auth {
                RouteAuth::Bearer => routes
                    .route_layer(middleware::from_fn_with_state(
                        server.clone(),
                        auth::agent_caller,
                    ))
                    .route_layer(middleware::from_fn_with_state(
                        state.clone(),
                        crate::http::require_token,
                    )),
                RouteAuth::Principal { min_role } => {
                    let authenticators = match (&self.authenticators, state.scope_id) {
                        (Some(a), _) => a.clone(),
                        (None, Some(scope)) => auth::defaults(state, scope).into(),
                        // `build()` refuses principal routes without a scope id.
                        (None, None) => Vec::new().into(),
                    };
                    routes.route_layer(middleware::from_fn_with_state(
                        PrincipalGate {
                            server: server.clone(),
                            authenticators,
                            limit: self.principal_limit.clone(),
                            names: self.names.clone(),
                            min_role,
                        },
                        auth::principal_gate,
                    ))
                }
                RouteAuth::Public => routes.route_layer(middleware::from_fn_with_state(
                    PublicGate {
                        state: state.clone(),
                        limit: self.public_limit.clone(),
                    },
                    auth::public_gate,
                )),
            };
            out = out.merge(routes);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{full_path, reserved, shape};

    #[test]
    fn paths_and_shapes() {
        assert_eq!(full_path("/api", "/"), "/api");
        assert_eq!(full_path("/api", "/x/{id}"), "/api/x/{id}");
        assert_eq!(shape("/api/{id}/{*rest}"), "/api/{}/{*}");
        assert!(reserved("/v1"));
        assert!(reserved("/v1/x"));
        assert!(!reserved("/v1x"));
        assert!(reserved("/favicon.ico"));
    }
}
