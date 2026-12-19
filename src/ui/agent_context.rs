//! Read-only context composition and previews, with edits routed through Settings.

use askama::Template;
use axum::Extension;
use axum::extract::{Query, State};
use axum::response::Response;
use serde::Deserialize;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{UiResult, html};
use crate::domain::ProjectId;
use crate::http::AppState;
use crate::service::{context, settings};

const HOOK_BUDGET: usize = 10_000;

#[derive(Deserialize, Default)]
pub struct ContextQuery {
    pub scope: Option<String>,
}

#[derive(Template)]
#[template(path = "agent_context.html")]
struct Page {
    shell: Shell,
    scope: String,
    name: String,
    owner: String,
    project: String,
    composed: String,
    hook_preview: String,
    server_instructions: &'static str,
    composed_chars: usize,
    hook_chars: usize,
    server_chars: usize,
    has_hook: bool,
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(query): Query<ContextQuery>,
) -> UiResult<Response> {
    let (scope, project) = match query
        .scope
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "user")
    {
        None => ("user".to_string(), None),
        Some(raw) => {
            let id: ProjectId = raw
                .parse()
                .map_err(|_| super::views::UiError::NotFound("No such project."))?;
            let project = state
                .store
                .get_project(id)
                .await?
                .ok_or(super::views::UiError::NotFound("No such project."))?;
            (project.id.to_string(), Some(project))
        }
    };
    let effective = settings::effective(&*state.store, project.as_ref().map(|p| p.id)).await?;
    let layer = |project: bool| {
        effective
            .get(context::KEY)
            .and_then(|s| {
                let value = if project {
                    s.project.as_ref()
                } else {
                    s.user.as_ref()
                }?;
                value.as_str().map(str::to_owned)
            })
            .unwrap_or_default()
    };
    let owner = layer(false);
    let project_text = layer(true);
    let composed = context::compose(&effective).instructions;
    let hook_preview = crate::hook::instructions::preview_block(
        &context::Context {
            instructions: composed.clone(),
            bundle_rev: context::rev(&composed),
        },
        HOOK_BUDGET,
    )
    .unwrap_or_default();
    let server_instructions = crate::mcp::INSTRUCTIONS;
    let has_hook = !composed.is_empty();
    let name = project
        .as_ref()
        .map(|p| p.display_name.clone())
        .unwrap_or_else(|| "Workspace defaults".to_string());
    let page = Page {
        shell: Shell::load(&state, &session, Nav::Settings).await?,
        scope,
        name,
        owner,
        project: project_text,
        composed_chars: composed.chars().count(),
        hook_chars: hook_preview.chars().count(),
        server_chars: server_instructions.chars().count(),
        composed,
        hook_preview,
        server_instructions,
        has_hook,
    };
    html(&page)
}
