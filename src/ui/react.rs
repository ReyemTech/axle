//! The React UI (`ui/`, `docs/superpowers/specs/2027-01-02-react-web-ui-design.md`): the
//! server-rendered shell for the pages it has taken over, and the operator API mounted a
//! second time under `/ui/api`, behind the UI session.
//!
//! - **Shell.** A migrated URL (`/ui/usage`) answers [`ReactShell`]: the session's CSRF
//!   token in `<meta name="csrf-token">`, the owner's theme and the viewer's density on
//!   `<html>` (as the classic pages set them, so nothing flashes) and the hashed bundle. No
//!   inline script, so `PAGE_CSP` holds. `AXL_UI_REACT=off`, or `?classic=1` for one
//!   request, serves the classic page instead.
//! - **`/ui/api/v1/operator/*`.** The same route table as `/v1/operator`, reached with the
//!   session cookie only (a bearer token is not read here): the session acts as the owner.
//!   Every request but GET and HEAD needs `X-CSRF-Token` equal to the session's token and a
//!   same-origin `Origin` (`embed::auth::origin_ok`), else a 403. The event stream rechecks
//!   the session and ends once it is gone (logout).

use askama::Template;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use super::SessionCtx;
use super::assets::REACT_BUILT;
use super::views::UiResult;
use crate::domain::{OperatorRole, TokenId};
use crate::http::operator::{Operator, UiSession};
use crate::http::scope::{DEFAULT_SCOPE, GrantedScope, RequestScope};
use crate::http::{ApiError, AppState};

/// The page layout of a React page (`templates/components/react_shell.html`).
#[derive(Template)]
#[template(path = "components/react_shell.html")]
struct ReactShell<'a> {
    title: &'a str,
    csrf: &'a str,
    /// The scope the page starts in: the URL's `?project=`, else the remembered project scope
    /// (the classic top bar's cookie); empty: All projects.
    scope: String,
    /// Whether the UI has a sign-in, so the top bar offers Log out.
    logout: bool,
    /// `data-theme`: `light` or `dark`; `None` follows the system.
    theme: Option<&'static str>,
    /// `data-density`: `compact` or `comfortable`.
    density: &'static str,
    built: bool,
    /// The same URL with `?classic=1`, for the stub's link.
    classic: String,
}

/// Whether this request gets the React page rather than the classic one: `AXL_UI_REACT` on
/// and no `classic=1` in the query.
pub fn wants_react(state: &AppState, query: Option<&str>) -> bool {
    let classic = query.is_some_and(|q| {
        serde_urlencoded::from_str::<Vec<(String, String)>>(q)
            .unwrap_or_default()
            .iter()
            .any(|(k, v)| k == "classic" && v == "1")
    });
    state.config.ui_react && !classic
}

/// The React page for `path` (`title` in the tab), or `None` when the request gets the
/// classic page ([`wants_react`]). A boosted htmx navigation from a classic page is sent
/// on as a full load (`HX-Redirect`): the React shell is a whole document.
pub async fn page(
    state: &AppState,
    session: &SessionCtx,
    headers: &HeaderMap,
    path: &str,
    query: Option<&str>,
    title: &str,
) -> Option<UiResult<Response>> {
    if !wants_react(state, query) {
        return None;
    }
    let url = match query.filter(|q| !q.is_empty()) {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    if headers.contains_key("hx-request") {
        let mut res = StatusCode::OK.into_response();
        if let Ok(v) = HeaderValue::from_str(&url) {
            res.headers_mut().insert("hx-redirect", v);
        }
        return Some(Ok(res));
    }
    let scope = match url_scope(state, session, query).await {
        Ok(scope) => scope,
        Err(e) => return Some(Err(e)),
    };
    Some(shell(state, session, headers, title, &url, scope).await)
}

/// The scope a React page starts in (`<meta name="axl-scope">`, a project id or empty for
/// All projects): the URL's `?project=` when it names one, as the classic page reads it (an
/// id or key; blank is All projects; an unknown one is a 404), else the remembered scope.
async fn url_scope(
    state: &AppState,
    session: &SessionCtx,
    query: Option<&str>,
) -> UiResult<String> {
    let url = query.and_then(|q| {
        serde_urlencoded::from_str::<Vec<(String, String)>>(q)
            .unwrap_or_default()
            .into_iter()
            .find(|(k, _)| k == "project")
            .map(|(_, v)| v)
    });
    let project = super::nav::scoped_project(state, session, url).await?;
    let q = super::views::BoardQuery {
        project,
        expand: None,
        priority: None,
    };
    Ok(super::views::board_filter(&*state.store, &q)
        .await?
        .map(|p| p.id.to_string())
        .unwrap_or_default())
}

async fn shell(
    state: &AppState,
    session: &SessionCtx,
    headers: &HeaderMap,
    title: &str,
    url: &str,
    scope: String,
) -> UiResult<Response> {
    let theme = crate::service::settings::effective_or_defaults(&*state.store, None)
        .await
        .theme();
    let compact = super::views::compact(state, headers).await;
    let classic = format!(
        "{url}{}classic=1",
        if url.contains('?') { '&' } else { '?' }
    );
    let page = ReactShell {
        title,
        csrf: &session.csrf,
        scope,
        logout: session.logout,
        theme: matches!(theme, "light" | "dark").then_some(theme),
        density: if compact { "compact" } else { "comfortable" },
        built: REACT_BUILT,
        classic,
    };
    super::views::html(&page)
}

/// `GET /ui/dev/gallery`: the React component gallery, with `AXL_UI_GALLERY=1` only.
async fn gallery(
    State(state): State<AppState>,
    axum::Extension(session): axum::Extension<SessionCtx>,
    headers: HeaderMap,
) -> UiResult<Response> {
    if !state.config.ui_gallery {
        return Ok(super::views::error_page(
            StatusCode::NOT_FOUND,
            "The component gallery is off (AXL_UI_GALLERY).",
        ));
    }
    shell(
        &state,
        &session,
        &headers,
        "Component gallery",
        "/ui/dev/gallery",
        session.scope.map(|id| id.to_string()).unwrap_or_default(),
    )
    .await
}

/// The React UI's signed-in routes: the gallery and the operator table under `/ui/api/v1`.
/// `ui::routes` puts them behind `require_session`.
pub(super) fn routes(state: AppState) -> Router<AppState> {
    let api = Router::new()
        .nest("/ui/api/v1", crate::http::operator::routes(state.clone()))
        .route_layer(middleware::from_fn_with_state(state, as_owner));
    Router::new()
        .route("/ui/dev/gallery", get(gallery))
        .merge(api)
}

/// The token id an `/ui/api` request's [`Operator`] carries: none of a real token's.
/// shortcut: the nil id stands for every UI session (the dispatch ledger keys by token and
/// request id, and request ids are random); give sessions their own ids when two signed-in
/// owners need separate ledgers.
pub const UI_SESSION_TOKEN: uuid::Uuid = uuid::Uuid::nil();

/// `/ui/api`: the session (set by `require_session`) acts as the owner. A write also needs
/// `X-CSRF-Token` (the header, not a form field) and a same-origin `Origin`.
async fn as_owner(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(session) = req.extensions().get::<SessionCtx>().cloned() else {
        return ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        let csrf = req
            .headers()
            .get(crate::embed::CSRF_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|sent| super::constant_time_eq(sent, &session.csrf));
        if !csrf {
            return ApiError::new(StatusCode::FORBIDDEN, "csrf_required").into_response();
        }
        if !crate::embed::auth::origin_ok(&state.config, req.headers()) {
            return ApiError::new(StatusCode::FORBIDDEN, "origin_refused").into_response();
        }
    }
    // The scope this state's store serves: the UI's own, as for every classic page. Its id
    // is the one a bearer request in it carries, so event ids match across the two mounts.
    let id = state.store.scope_id();
    let name = match state.scope_id {
        Some(embedded) => embedded.to_string(),
        None => DEFAULT_SCOPE.to_string(),
    };
    req.extensions_mut().insert(RequestScope(GrantedScope {
        id: id.to_string(),
        name,
    }));
    req.extensions_mut().insert(Operator {
        token: TokenId::from(UI_SESSION_TOKEN),
        role: Some(OperatorRole::Owner),
        label: "web UI".to_string(),
    });
    req.extensions_mut().insert(UiSession(session.id));
    // A bearer token is never read here: the cookie is the only credential.
    req.headers_mut().remove(header::AUTHORIZATION);
    next.run(req).await
}
