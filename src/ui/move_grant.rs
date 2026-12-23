//! Approving an `axl move` owner grant at `/ui/move-grant`: the same type-the-code flow as
//! connecting a machine, but what it hands out is a one-hour grant to export or import
//! every record on this server (`crate::http::admin`), not an agent token.

use super::components::{Nav, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use uuid::Uuid;

use super::SessionCtx;
use super::task_page::Stamp;
use super::views::{UiError, UiResult};
use crate::http::AppState;

pub struct GrantRequestCard {
    pub id: String,
    /// An `axl host rename` request rather than `axl move`.
    pub rename: bool,
    /// An `axl db backup` request.
    pub backup: bool,
    /// An `axl github …` request.
    pub github: bool,
    /// An `axl effects` request.
    pub effects: bool,
    pub host: String,
    pub ip: Option<String>,
    pub requested: Stamp,
    pub left: i64,
    pub left_text: String,
}

#[derive(Template)]
#[template(path = "move_grant.html")]
struct MoveGrantPage {
    shell: Shell,
    error: Option<String>,
    request: Option<GrantRequestCard>,
    outcome: Option<bool>,
    stale: bool,
}

#[derive(Default)]
struct View {
    error: Option<String>,
    request: Option<GrantRequestCard>,
    outcome: Option<bool>,
    stale: bool,
}

async fn render(
    state: &AppState,
    session: SessionCtx,
    status: StatusCode,
    view: View,
) -> UiResult<Response> {
    let page = MoveGrantPage {
        shell: Shell::load(state, &session, Nav::Connect).await?,
        error: view.error,
        request: view.request,
        outcome: view.outcome,
        stale: view.stale,
    };
    let mut res = super::views::html(&page)?;
    *res.status_mut() = status;
    Ok(res)
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> UiResult<Response> {
    render(&state, session, StatusCode::OK, View::default()).await
}

#[derive(Deserialize)]
pub struct LookupForm {
    #[serde(default)]
    user_code: String,
}

pub async fn lookup(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Form(form): Form<LookupForm>,
) -> UiResult<Response> {
    let now = state.clock.now();
    let Some(card) = state.admin_grants.lookup(&form.user_code, now).await? else {
        let view = View {
            error: Some(
                "No pending request with that code. Check the code axl move, axl db backup, \
                 axl host rename or axl github shows, and that it has not expired."
                    .to_string(),
            ),
            ..View::default()
        };
        return render(&state, session, StatusCode::NOT_FOUND, view).await;
    };
    let left = (card.expires_at - now).whole_seconds().max(0);
    let view = View {
        request: Some(GrantRequestCard {
            id: card.id.to_string(),
            rename: card.purpose == crate::http::admin::GrantPurpose::HostRename,
            backup: card.purpose == crate::http::admin::GrantPurpose::Backup,
            github: card.purpose == crate::http::admin::GrantPurpose::Github,
            effects: card.purpose == crate::http::admin::GrantPurpose::Effects,
            host: card.host,
            ip: card.ip,
            requested: Stamp::new(now, card.created_at),
            left,
            left_text: format!("expires in {}:{:02}", left / 60, left % 60),
        }),
        ..View::default()
    };
    render(&state, session, StatusCode::OK, view).await
}

async fn decide(
    state: AppState,
    session: SessionCtx,
    id: String,
    approve: bool,
) -> UiResult<Response> {
    let id: Uuid = id
        .parse()
        .map_err(|_| UiError::NotFound("No such request."))?;
    let done = state
        .admin_grants
        .decide(id, approve, state.clock.now())
        .await?;
    let view = if done {
        View {
            outcome: Some(approve),
            ..View::default()
        }
    } else {
        View {
            stale: true,
            ..View::default()
        }
    };
    render(&state, session, StatusCode::OK, view).await
}

pub async fn approve(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    decide(state, session, id, true).await
}

pub async fn deny(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    decide(state, session, id, false).await
}
