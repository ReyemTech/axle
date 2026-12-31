//! `with_routes` and `with_auth`: each `RouteAuth`, the core's admission rules for
//! principals (scope, rate limit, CSRF, role), fail-closed sign-in, the default sign-in,
//! the server's layers on extension responses, and the core routes unchanged.

use super::*;
use std::sync::atomic::AtomicBool;

use axle::embed::{
    AuthError, Authenticator, Caller, ExtRoutes, Grant, Principal, Role, RouteAuth, RouteSpec,
    RouteState, ScopeDirectory, ScopeId,
};
use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

const SCOPE: &str = "0190f5a0-0000-7000-8000-000000000001";
const OTHER: &str = "0190f5a0-0000-7000-8000-000000000002";
const PUBLIC_URL: &str = "https://axle.example.com";

fn scope() -> ScopeId {
    SCOPE.parse().unwrap()
}

fn other() -> ScopeId {
    OTHER.parse().unwrap()
}

/// Echoes the caller: `subject|role|scope` (or the agent's token and scope).
async fn whoami(State(_ctx): State<RouteState>, Extension(caller): Extension<Caller>) -> String {
    match caller {
        Caller::Principal {
            subject,
            role,
            scope,
            ..
        } => format!("{subject}|{role}|{scope}"),
        Caller::Agent { scope, .. } => format!("agent|{scope}"),
        Caller::Anonymous => "anonymous".into(),
        _ => "other".into(),
    }
}

fn echo_routes() -> ExtRoutes {
    ExtRoutes::new()
        .get("/me", whoami)
        .post("/me", whoami)
        .delete("/me", whoami)
}

/// The fake host sign-in: `Authorization: Bearer <subject>` (Bearer) or a
/// `session=<subject>` cookie (Ambient, CSRF token `csrf-<subject>`). Subjects:
/// `viewer`, `human`, `owner` (that role in `SCOPE`), `elsewhere` (owner in `OTHER` only),
/// `both` (owner in both), `fails` (an `AuthError`), `panics`.
struct FakeHost;

fn grants_of(subject: &str) -> Vec<Grant> {
    match subject {
        "viewer" => vec![Grant::new(scope(), Role::Viewer)],
        "human" => vec![Grant::new(scope(), Role::Human)],
        "owner" => vec![Grant::new(scope(), Role::Owner)],
        "elsewhere" => vec![Grant::new(other(), Role::Owner)],
        "both" => vec![
            Grant::new(scope(), Role::Viewer),
            Grant::new(other(), Role::Owner),
        ],
        _ => Vec::new(),
    }
}

#[async_trait::async_trait]
impl Authenticator for FakeHost {
    async fn authenticate(&self, parts: &Parts) -> Result<Option<Principal>, AuthError> {
        let bearer = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        let cookie = parts
            .headers
            .get("cookie")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("session="));
        let subject = match (bearer, cookie) {
            (Some(s), _) | (None, Some(s)) => s,
            (None, None) => return Ok(None),
        };
        match subject {
            "fails" => return Err(AuthError::new("expired")),
            "panics" => panic!("the host's sign-in panicked"),
            _ => {}
        }
        Ok(Some(match bearer {
            Some(_) => Principal::bearer(subject, grants_of(subject)),
            None => Principal::ambient(subject, format!("csrf-{subject}"), grants_of(subject)),
        }))
    }
}

/// Scopes that can be switched off at run time.
struct Switch {
    on: AtomicBool,
}

impl ScopeDirectory for Switch {
    fn active(&self) -> Vec<ScopeId> {
        if self.on.load(Ordering::SeqCst) {
            vec![scope()]
        } else {
            Vec::new()
        }
    }
}

fn http_config() -> ServerConfig {
    config_with(&[("AXL_PUBLIC_URL", PUBLIC_URL)])
}

async fn host_builder() -> ServerBuilder {
    ServerBuilder::new(http_config(), store().await)
        .with_scope_id(scope())
        .with_auth(Arc::new(FakeHost))
}

fn spec(name: &'static str, prefix: &'static str, auth: RouteAuth) -> RouteSpec {
    RouteSpec::new(name, prefix, auth, echo_routes())
}

/// The fake host's routes: `/api` for viewers, `/api/admin` for owners.
async fn host_server() -> axle::embed::Server {
    host_builder()
        .await
        .with_routes(spec(
            "acme-api",
            "/api",
            RouteAuth::Principal {
                min_role: Role::Viewer,
            },
        ))
        .with_routes(spec(
            "acme-admin",
            "/api/admin",
            RouteAuth::Principal {
                min_role: Role::Owner,
            },
        ))
        .build()
        .unwrap()
}

struct Sent {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

async fn send(router: &axum::Router, req: Request<Body>) -> Sent {
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    Sent {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

fn req(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder().method(method).uri(path)
}

fn bearer(method: &str, path: &str, subject: &str) -> Request<Body> {
    req(method, path)
        .header("authorization", format!("Bearer {subject}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn bearer_principals_reach_their_routes_by_role() {
    let router = host_server().await.router();
    let me = send(&router, bearer("GET", "/api/me", "viewer")).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!(me.body, format!("viewer|viewer|{SCOPE}"));
    // A bearer credential needs no CSRF token on a POST.
    let post = send(&router, bearer("POST", "/api/me", "human")).await;
    assert_eq!(post.status, StatusCode::OK, "{}", post.body);
    assert_eq!(post.body, format!("human|human|{SCOPE}"));
    // Roles: a viewer and a human are refused the owners' routes, an owner is not.
    for subject in ["viewer", "human"] {
        let refused = send(&router, bearer("GET", "/api/admin/me", subject)).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{subject}");
        assert!(refused.body.contains("role_required"), "{}", refused.body);
    }
    let owner = send(&router, bearer("GET", "/api/admin/me", "owner")).await;
    assert_eq!(owner.status, StatusCode::OK, "{}", owner.body);
}

#[tokio::test]
async fn no_credential_an_auth_error_or_a_panic_is_401() {
    let router = host_server().await.router();
    let none = send(&router, req("GET", "/api/me").body(Body::empty()).unwrap()).await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);
    for subject in ["fails", "panics"] {
        let res = send(&router, bearer("GET", "/api/me", subject)).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{subject}");
    }
}

#[tokio::test]
async fn a_principal_acts_only_in_a_granted_served_active_scope() {
    let router = host_server().await.router();
    // Owner of a scope this server does not serve: the grant is dropped.
    let elsewhere = send(&router, bearer("GET", "/api/me", "elsewhere")).await;
    assert_eq!(
        elsewhere.status,
        StatusCode::FORBIDDEN,
        "{}",
        elsewhere.body
    );
    // Naming that scope in X-Axl-Scope does not bring it back.
    let named = send(
        &router,
        req("GET", "/api/me")
            .header("authorization", "Bearer both")
            .header("x-axl-scope", OTHER)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(named.status, StatusCode::FORBIDDEN, "{}", named.body);
    assert!(named.body.contains("scope_not_granted"), "{}", named.body);
    // With the other grant dropped, the served one is the only one, at its own role.
    let both = send(&router, bearer("GET", "/api/admin/me", "both")).await;
    assert_eq!(both.status, StatusCode::FORBIDDEN, "{}", both.body);
    assert!(both.body.contains("role_required"), "{}", both.body);

    // A scope the directory stops listing (disabled) admits nobody, at once.
    let switch = Arc::new(Switch {
        on: AtomicBool::new(true),
    });
    let router = host_builder()
        .await
        .with_scopes(switch.clone())
        .with_routes(spec(
            "acme-api",
            "/api",
            RouteAuth::Principal {
                min_role: Role::Viewer,
            },
        ))
        .build()
        .unwrap()
        .router();
    assert_eq!(
        send(&router, bearer("GET", "/api/me", "owner"))
            .await
            .status,
        StatusCode::OK
    );
    switch.on.store(false, Ordering::SeqCst);
    assert_eq!(
        send(&router, bearer("GET", "/api/me", "owner"))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}

fn ambient(method: &str, subject: &str) -> axum::http::request::Builder {
    req(method, "/api/me").header("cookie", format!("session={subject}"))
}

#[tokio::test]
async fn ambient_credentials_need_the_csrf_token_and_our_origin() {
    let router = host_server().await.router();
    // Reads need neither.
    let get = send(
        &router,
        ambient("GET", "owner").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(get.status, StatusCode::OK, "{}", get.body);
    for method in ["POST", "DELETE"] {
        let cases: Vec<(&str, Request<Body>, &str)> = vec![
            (
                "no token",
                ambient(method, "owner")
                    .header("origin", PUBLIC_URL)
                    .body(Body::empty())
                    .unwrap(),
                "csrf_required",
            ),
            (
                "wrong token",
                ambient(method, "owner")
                    .header("origin", PUBLIC_URL)
                    .header("x-csrf-token", "csrf-viewer")
                    .body(Body::empty())
                    .unwrap(),
                "csrf_required",
            ),
            (
                "foreign origin",
                ambient(method, "owner")
                    .header("origin", "https://evil.example")
                    .header("x-csrf-token", "csrf-owner")
                    .body(Body::empty())
                    .unwrap(),
                "origin_refused",
            ),
            (
                "no origin, cross-site fetch",
                ambient(method, "owner")
                    .header("sec-fetch-site", "cross-site")
                    .header("x-csrf-token", "csrf-owner")
                    .body(Body::empty())
                    .unwrap(),
                "origin_refused",
            ),
        ];
        for (case, request, error) in cases {
            let res = send(&router, request).await;
            assert_eq!(res.status, StatusCode::FORBIDDEN, "{method} {case}");
            assert!(res.body.contains(error), "{method} {case}: {}", res.body);
        }
        for origin in [PUBLIC_URL, "http://localhost:7420"] {
            let ok = send(
                &router,
                ambient(method, "owner")
                    .header("origin", origin)
                    .header("x-csrf-token", "csrf-owner")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(
                ok.status,
                StatusCode::OK,
                "{method} from {origin}: {}",
                ok.body
            );
        }
        let same_origin = send(
            &router,
            ambient(method, "owner")
                .header("sec-fetch-site", "same-origin")
                .header("x-csrf-token", "csrf-owner")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(same_origin.status, StatusCode::OK, "{method} same-origin");
    }
}

#[tokio::test]
async fn principals_are_rate_limited_per_subject() {
    let router = ServerBuilder::new(
        config_with(&[
            ("AXL_RATE_LIMIT_PER_SEC", "1"),
            ("AXL_RATE_LIMIT_BURST", "2"),
        ]),
        store().await,
    )
    .with_scope_id(scope())
    .with_auth(Arc::new(FakeHost))
    .with_routes(spec(
        "acme-api",
        "/api",
        RouteAuth::Principal {
            min_role: Role::Viewer,
        },
    ))
    .build()
    .unwrap()
    .router();
    for _ in 0..2 {
        assert_eq!(
            send(&router, bearer("GET", "/api/me", "viewer"))
                .await
                .status,
            StatusCode::OK
        );
    }
    let limited = send(&router, bearer("GET", "/api/me", "viewer")).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers.contains_key("retry-after"));
    // Another subject has its own bucket.
    assert_eq!(
        send(&router, bearer("GET", "/api/me", "owner"))
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn bearer_routes_take_agent_tokens_and_public_routes_take_anyone() {
    let config = http_config();
    let storage = axle::store::open_storage(&config.backend).await.unwrap();
    let server = ServerBuilder::for_only_scope(config, storage.as_ref())
        .await
        .unwrap()
        .with_routes(spec("acme-agents", "/agents", RouteAuth::Bearer))
        .with_routes(spec("acme-hooks", "/acme-hooks", RouteAuth::Public))
        .build()
        .unwrap();
    let ctx = server.context();
    let store = ctx.scopes()[0].store().clone();
    let auth = axle::service::auth::AuthService::new(store, ctx.clock().clone());
    let (_, token) = auth.create("test").await.unwrap();
    let router = server.router();

    let agent = send(&router, bearer("GET", "/agents/me", &token)).await;
    assert_eq!(agent.status, StatusCode::OK, "{}", agent.body);
    assert!(agent.body.starts_with("agent|"), "{}", agent.body);
    for presented in [None, Some("axl_not-a-token")] {
        let mut r = req("GET", "/agents/me");
        if let Some(t) = presented {
            r = r.header("authorization", format!("Bearer {t}"));
        }
        let res = send(&router, r.body(Body::empty()).unwrap()).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{presented:?}");
    }
    let public = send(
        &router,
        req("POST", "/acme-hooks/me").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(public.status, StatusCode::OK);
    assert_eq!(public.body, "anonymous");
}

#[tokio::test]
async fn extension_responses_carry_the_server_headers() {
    let router = host_server().await.router();
    let res = send(&router, bearer("GET", "/api/me", "viewer")).await;
    assert_eq!(
        res.headers.get("x-axl-server-version").unwrap(),
        axle::version::VERSION
    );
    assert!(res.headers.contains_key("x-axl-min-client"));
    // A refusal by the auth layer carries them too: the server's layers are outermost.
    let refused = send(&router, req("GET", "/api/me").body(Body::empty()).unwrap()).await;
    assert!(refused.headers.contains_key("x-axl-server-version"));
}

#[tokio::test]
async fn the_default_sign_in_maps_admin_agents_and_the_ui_session() {
    // No `with_auth`, no UI sign-in: the UI starts a session for an allowed host.
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        _ => None,
    })
    .unwrap();
    let storage = axle::store::open_storage(&config.backend).await.unwrap();
    let server = ServerBuilder::for_only_scope(config, storage.as_ref())
        .await
        .unwrap()
        .with_routes(spec(
            "acme-admin",
            "/api/admin",
            RouteAuth::Principal {
                min_role: Role::Owner,
            },
        ))
        .with_routes(spec(
            "acme-api",
            "/api",
            RouteAuth::Principal {
                min_role: Role::Viewer,
            },
        ))
        .build()
        .unwrap();
    let ctx = server.context();
    let auth =
        axle::service::auth::AuthService::new(ctx.scopes()[0].store().clone(), ctx.clock().clone());
    let (_, token) = auth.create("test").await.unwrap();
    let router = server.router();
    let served = ctx.scopes()[0].id().expect("the storage's scope");

    // An agent token is a viewer: in, but not an owner.
    let agent = send(&router, bearer("GET", "/api/me", &token)).await;
    assert_eq!(agent.status, StatusCode::OK, "{}", agent.body);
    assert!(
        agent.body.ends_with(&format!("|viewer|{served}")),
        "{}",
        agent.body
    );
    // By name too: for_only_scope knows the scope's.
    let by_name = send(
        &router,
        req("GET", "/api/me")
            .header("authorization", format!("Bearer {token}"))
            .header("x-axl-scope", "default")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(by_name.status, StatusCode::OK, "{}", by_name.body);
    let agent_admin = send(&router, bearer("GET", "/api/admin/me", &token)).await;
    assert_eq!(agent_admin.status, StatusCode::FORBIDDEN);

    // The UI's session is the owner, with its own CSRF token.
    let page = send(
        &router,
        req("GET", "/ui/")
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    let cookie = page
        .headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .find(|c| c.starts_with("axl_ui_") && !c.contains("_notice") && !c.contains("_scope"))
        .expect("a session cookie");
    let csrf = page
        .body
        .split("name=\"csrf-token\" content=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("a csrf meta tag")
        .to_string();
    let get = send(
        &router,
        req("GET", "/api/admin/me")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(get.status, StatusCode::OK, "{}", get.body);
    assert_eq!(get.body, format!("ui|owner|{served}"));
    let no_token = send(
        &router,
        req("POST", "/api/admin/me")
            .header("cookie", &cookie)
            .header("origin", "http://localhost:7420")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(no_token.status, StatusCode::FORBIDDEN);
    let with_token = send(
        &router,
        req("POST", "/api/admin/me")
            .header("cookie", &cookie)
            .header("origin", "http://localhost:7420")
            .header("x-csrf-token", &csrf)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(with_token.status, StatusCode::OK, "{}", with_token.body);
}

#[tokio::test]
async fn the_admin_secret_is_the_owner_by_default() {
    let router = ServerBuilder::new(config(), store().await)
        .with_scope_id(scope())
        .with_routes(spec(
            "acme-admin",
            "/api/admin",
            RouteAuth::Principal {
                min_role: Role::Owner,
            },
        ))
        .build()
        .unwrap()
        .router();
    let ok = send(
        &router,
        req("POST", "/api/admin/me")
            .header("x-axl-admin-secret", "test-secret-0123456789")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(ok.body, format!("admin|owner|{SCOPE}"));
    let wrong = send(
        &router,
        req("POST", "/api/admin/me")
            .header("x-axl-admin-secret", "nope")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn build_refuses_reserved_conflicting_and_invalid_routes() {
    let viewer = RouteAuth::Principal {
        min_role: Role::Viewer,
    };
    let cases: Vec<(ServerBuilder, &str)> = vec![
        (
            host_builder().await.with_routes(spec("a", "/v1", viewer)),
            "ReservedPath",
        ),
        (
            host_builder()
                .await
                .with_routes(spec("a", "/ui", RouteAuth::Public)),
            "ReservedPath",
        ),
        (
            host_builder()
                .await
                .with_routes(spec("a", "/v1x", viewer))
                .with_routes(RouteSpec::new("b", "/hooks", viewer, ExtRoutes::new())),
            "ReservedPath",
        ),
        (
            host_builder().await.with_routes(spec("a", "/", viewer)),
            "InvalidPath",
        ),
        (
            host_builder()
                .await
                .with_routes(spec("a", "/api/{id}", viewer)),
            "InvalidPath",
        ),
        (
            host_builder().await.with_routes(spec("a", "/api/", viewer)),
            "InvalidPath",
        ),
        (
            host_builder()
                .await
                .with_routes(spec("a", "/api", viewer))
                .with_routes(spec("b", "/api", RouteAuth::Public)),
            "RouteConflict",
        ),
        (
            host_builder().await.with_routes(RouteSpec::new(
                "a",
                "/api",
                viewer,
                ExtRoutes::new()
                    .get("/x/{id}", whoami)
                    .post("/x/{name}", whoami),
            )),
            "RouteConflict",
        ),
        (
            host_builder().await.with_routes(RouteSpec::new(
                "a",
                "/api",
                viewer,
                ExtRoutes::new().get("/x", whoami).get("/x", whoami),
            )),
            "RouteConflict",
        ),
        (
            host_builder()
                .await
                .with_routes(spec("a", "/api", viewer))
                .with_routes(spec("a", "/other", viewer)),
            "DuplicateName",
        ),
        (
            ServerBuilder::new(config(), store().await).with_routes(spec("a", "/api", viewer)),
            "ScopeRequired",
        ),
    ];
    for (builder, want) in cases {
        let err = builder.build().err().expect(want);
        assert!(format!("{err:?}").starts_with(want), "{want}: {err:?}");
    }
    // One path, two methods, two groups: allowed.
    host_builder()
        .await
        .with_routes(RouteSpec::new(
            "a",
            "/api",
            viewer,
            ExtRoutes::new().get("/x", whoami),
        ))
        .with_routes(RouteSpec::new(
            "b",
            "/api",
            RouteAuth::Public,
            ExtRoutes::new().post("/x", whoami),
        ))
        .build()
        .unwrap();
    // An empty group is accepted and serves nothing.
    let empty = host_builder()
        .await
        .with_routes(RouteSpec::new("a", "/api", viewer, ExtRoutes::new()))
        .build()
        .unwrap()
        .router();
    assert_eq!(
        send(&empty, bearer("GET", "/api", "owner")).await.status,
        StatusCode::NOT_FOUND
    );
    // Agent routes need it too: a token could not be admitted to an unnamed scope.
    let err = ServerBuilder::new(config(), store().await)
        .with_routes(spec("a", "/agents", RouteAuth::Bearer))
        .build()
        .err()
        .expect("ScopeRequired");
    assert!(format!("{err:?}").starts_with("ScopeRequired"), "{err:?}");
    // A public-only server needs no scope id.
    ServerBuilder::new(config(), store().await)
        .with_routes(spec("a", "/acme", RouteAuth::Public))
        .build()
        .unwrap();
}

#[tokio::test]
async fn the_core_routes_answer_as_before() {
    let builder = host_builder().await.with_routes(spec(
        "acme-api",
        "/api",
        RouteAuth::Principal {
            min_role: Role::Viewer,
        },
    ));
    let server = builder.build().unwrap();
    let with_ext = server.router();
    let ctx = server.context();
    let core = axle::http::router(axle::http::AppState::new(
        ctx.scopes()[0].store().clone(),
        ctx.clock().clone(),
        http_config(),
    ));
    let probes: Vec<(&str, &str, Option<&str>)> = vec![
        ("GET", "/healthz", None),
        ("GET", "/readyz", None),
        ("GET", "/v1/whoami", None),
        ("GET", "/v1/whoami", Some("Bearer viewer")),
        ("POST", "/mcp", None),
        ("GET", "/ui/login", None),
        ("GET", "/ui/", None),
        ("GET", "/install.sh", None),
        ("GET", "/v1/admin/info", None),
        ("POST", "/hooks/delivery/x", None),
        ("GET", "/nowhere", None),
    ];
    for (method, path, authz) in probes {
        let build = || {
            let mut r = req(method, path).header("host", "localhost");
            if let Some(a) = authz {
                r = r.header("authorization", a);
            }
            r.body(Body::empty()).unwrap()
        };
        let a = send(&core, build()).await.status;
        let b = send(&with_ext, build()).await.status;
        assert_eq!(a, b, "{method} {path}");
    }
}

#[tokio::test]
async fn a_worker_mounts_no_extension_route() {
    let router = ServerBuilder::new(config_with(&[("AXL_ROLE", "worker")]), store().await)
        .with_scope_id(scope())
        .with_auth(Arc::new(FakeHost))
        .with_routes(spec("acme-hooks", "/acme-hooks", RouteAuth::Public))
        .build()
        .unwrap()
        .router();
    let res = send(
        &router,
        req("GET", "/acme-hooks/me").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

/// Routes no forge delivery anywhere: enough to make the server multi-scope.
struct NoScopes;

#[async_trait::async_trait]
impl axle::embed::ForgeScopes for NoScopes {
    async fn for_installation(&self, _: &str, _: &str, _: &str) -> Vec<axle::http::AppState> {
        Vec::new()
    }
    async fn scope(&self, _: ScopeId) -> Option<axle::http::AppState> {
        None
    }
}

#[tokio::test]
async fn with_forge_scopes_app_installs_bind_only_through_a_signed_state() {
    const SECRET_KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
    let callback = "/v1/forge/github/install/callback?installation_id=7";
    let get = || {
        Request::builder()
            .uri(callback)
            .body(Body::empty())
            .unwrap()
    };
    // Several scopes: an install link without a signed state cannot pick one.
    let server = ServerBuilder::new(
        config_with(&[("AXL_SECRET_KEY", SECRET_KEY)]),
        store().await,
    )
    .with_scope_id(scope())
    .with_forge_scopes(Arc::new(NoScopes))
    .build()
    .unwrap();
    let res = server.router().oneshot(get()).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body =
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(body.contains("no signed state"), "{body}");

    // One scope: every installation is this scope's, so the callback does not ask for one.
    let server = ServerBuilder::new(
        config_with(&[("AXL_SECRET_KEY", SECRET_KEY)]),
        store().await,
    )
    .with_scope_id(scope())
    .build()
    .unwrap();
    let res = server.router().oneshot(get()).await.unwrap();
    let body =
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(!body.contains("no signed state"), "{body}");
}

// A delivery the server counted before shutdown is in the store once `serve` returns.
#[tokio::test]
async fn serve_writes_buffered_webhook_health_at_shutdown() {
    let store = store().await;
    let config = config_with(&[
        ("AXL_GITHUB_WEBHOOK_SECRET", "whsec_test"),
        (
            "AXL_SECRET_KEY",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]);
    let server = ServerBuilder::new(config, store.clone()).build().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/forge/github/webhook",
        listener.local_addr().unwrap()
    );
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(server.serve(listener, async {
        let _ = stopped.await;
    }));
    let mut status = None;
    for _ in 0..100 {
        if let Ok(res) = reqwest::Client::new()
            .post(&url)
            .header("x-github-event", "ping")
            .body("{}")
            .send()
            .await
        {
            status = Some(res.status());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status, Some(reqwest::StatusCode::UNAUTHORIZED));
    stop.send(()).unwrap();
    serving.await.unwrap().unwrap();
    let day = axle::store::webhook_day(time::OffsetDateTime::now_utc());
    let rows = store.webhook_health("github", day).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.bad_signature).sum::<i64>(),
        1,
        "{rows:?}"
    );
}
