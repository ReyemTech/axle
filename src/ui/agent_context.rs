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
    claude_hook_preview: String,
    codex_hook_preview: String,
    codex_system_message: String,
    server_instructions: &'static str,
    composed_chars: usize,
    claude_hook_chars: usize,
    codex_hook_chars: usize,
    server_chars: usize,
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(query): Query<ContextQuery>,
) -> UiResult<Response> {
    let requested = match query.scope.as_deref() {
        Some(raw) if !raw.is_empty() && raw != "user" => Some(
            raw.parse::<ProjectId>()
                .map_err(|_| super::views::UiError::NotFound("No such project."))?,
        ),
        Some(_) => None,
        None => session.scope,
    };
    let project = match requested {
        Some(id) => state.store.get_project(id).await?,
        None => None,
    };
    if query
        .scope
        .as_deref()
        .is_some_and(|raw| !raw.is_empty() && raw != "user")
        && project.is_none()
    {
        return Err(super::views::UiError::NotFound("No such project."));
    }
    let scope = project
        .as_ref()
        .map_or_else(|| "user".to_string(), |p| p.id.to_string());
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
    let context = context::Context {
        instructions: composed.clone(),
        bundle_rev: context::rev(&composed),
    };
    let codex_prompt = effective
        .get("harness.codex.opening_prompt")
        .and_then(|s| s.project.as_ref().or(s.user.as_ref()))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let (claude_hook_preview, _) =
        crate::hook::preview_session_start(&context, crate::hook::Harness::ClaudeCode, None);
    let (codex_hook_preview, codex_system_message) =
        crate::hook::preview_session_start(&context, crate::hook::Harness::Codex, codex_prompt);
    let codex_system_message = codex_system_message.unwrap_or_default();
    let server_instructions = crate::mcp::INSTRUCTIONS;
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
        claude_hook_chars: claude_hook_preview.chars().count(),
        codex_hook_chars: codex_hook_preview.chars().count() + codex_system_message.chars().count(),
        server_chars: server_instructions.chars().count(),
        composed,
        claude_hook_preview,
        codex_hook_preview,
        codex_system_message,
        server_instructions,
    };
    html(&page)
}
