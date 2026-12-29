//! **Merge** on a Needs you "Ready to merge" card (`POST /ui/needs/merge`) and **Cancel** of
//! the run on the task page (`POST /ui/tasks/{id}/merge/cancel`), both CSRF-checked POSTs
//! over `service::delivery::owner_merge`, as the operator API's routes are.

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::views::{UiError, UiResult, html};
use crate::domain::TaskId;
use crate::http::AppState;
use crate::service::delivery::owner_merge::{MergeStatus, OwnerMergeError};

#[derive(Deserialize)]
pub struct MergeForm {
    /// The card's task (the stack's bottom PR's).
    #[serde(default)]
    task: String,
    #[serde(default)]
    fingerprint: String,
    /// `true` once the owner confirmed a high-risk run in the dialog.
    #[serde(default)]
    approve: String,
    #[serde(default)]
    back: String,
}

/// What a press shows in place of its card (with htmx): the run under way, with Cancel.
#[derive(Template)]
#[template(path = "_merge_progress.html")]
struct Progress {
    status: MergeStatus,
    csrf: String,
}

/// An owner-merge refusal as the UI answers it.
pub fn refusal(e: OwnerMergeError) -> UiError {
    match e {
        OwnerMergeError::CardChanged => UiError::Conflict(
            "That stack changed since the page showed it; look at it again.".into(),
        ),
        OwnerMergeError::InProgress => {
            UiError::Conflict("A merge you asked for is already under way.".into())
        }
        OwnerMergeError::NoStack => UiError::NotFound("No stack to merge for this task."),
        OwnerMergeError::Delivery(e) => UiError::Internal(e.to_string()),
        e => UiError::Conflict(format!("{}.", capitalise(&e.to_string()))),
    }
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Nudges the delivery engine for the stack's repository, so the merge starts soon.
async fn nudge(state: &AppState, status: &MergeStatus) -> UiResult<()> {
    if state.engine_handle.is_some()
        && let Some(repo) = status
            .prs
            .first()
            .and_then(|p| crate::delivery::links::RepoRef::parse(&p.repo))
    {
        let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
        state
            .bus
            .nudge_engine(&host, &repo, crate::store::WorkOrigin::Manual)
            .await?;
    }
    Ok(())
}

/// **Merge** on a ready-to-merge card: merges the stack's ready run while it is the one the
/// card showed (409 otherwise). With htmx the card is answered by the run's progress.
pub async fn merge(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Form(form): Form<MergeForm>,
) -> UiResult<Response> {
    let id: TaskId = form
        .task
        .parse()
        .map_err(|_| UiError::NotFound("No such task."))?;
    let intent = uuid::Uuid::now_v7().to_string();
    let status = state
        .delivery
        .start_owner_merge(
            state.merger.as_deref(),
            id,
            &form.fingerprint,
            form.approve == "true",
            &intent,
            None,
        )
        .await
        .map_err(refusal)?;
    nudge(&state, &status).await?;
    state.ui.pulse.invalidate();
    if headers.contains_key("hx-request") {
        return html(&Progress {
            status,
            csrf: session.csrf,
        });
    }
    Ok(super::actions::back_to_needs(&form.back))
}

/// **Cancel** on the task page's "merging k of n": withdraws the run's requests.
pub async fn cancel(
    State(state): State<AppState>,
    Extension(_session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    state
        .delivery
        .cancel_owner_merge(state.merger.as_deref(), id)
        .await
        .map_err(refusal)?;
    state.ui.pulse.invalidate();
    Ok(Redirect::to(&format!("/ui/tasks/{id}#owner-merge")).into_response())
}
