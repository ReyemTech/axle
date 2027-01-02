//! The GitHub App's settings drift in the UI: **Check again** (`POST /ui/github-app/check`)
//! runs the server's check now. The checklists the Needs you cards and the Engine page's
//! Health tab list are `service::github_app_checklist`.

use axum::Form;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::http::AppState;

pub use crate::service::github_app_checklist::{
    AppChecklist, Audience, ChecklistGroup, ChecklistRow, app_checklist, audience,
    audience_checklist, bound_installations, installation_checklist,
};

#[derive(Deserialize)]
pub struct CheckForm {
    #[serde(default)]
    back: String,
}

/// `POST /ui/github-app/check`: **Check again**. Runs the server's check of the App
/// (`check_and_record`) at most once per `MANUAL_EVERY` server-wide; it never opens a page.
/// With htmx, answers 204 with `HX-Trigger: axl:refresh`, so the Needs you region around the
/// card renders again (an in-sync App's card goes away); without, a 303 back.
pub async fn check_again(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<CheckForm>,
) -> Response {
    let now = state.clock.now();
    if let Some(resolver) = &state.credentials
        && state.app_drift.try_manual(now)
    {
        crate::service::github_app_sync::check_and_record(
            resolver,
            &*state.store,
            &*state.clock,
            &state.app_drift,
        )
        .await;
    }
    if headers.contains_key("hx-request") {
        let mut res = StatusCode::NO_CONTENT.into_response();
        res.headers_mut()
            .insert("hx-trigger", HeaderValue::from_static("axl:refresh"));
        return res;
    }
    super::actions::back_to_needs(&form.back)
}
