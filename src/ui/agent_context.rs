//! Read-only context composition and previews, with edits routed through Settings.

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{UiResult, html};
use crate::domain::ProjectId;
use crate::http::AppState;
use crate::service::skills::{self, Dropped, KIND_SKILL, KIND_SOURCE};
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
    csrf: String,
    /// The project whose switches the page shows; `None` for the workspace defaults.
    project_id: Option<String>,
    sources: Vec<SourceRow>,
    skills: Vec<SkillRow>,
    disabled_skills: Vec<String>,
    dropped: Vec<Dropped>,
    skill_errors: Vec<String>,
}

struct SourceRow {
    repo: String,
    commit: String,
    applies: &'static str,
    disabled: bool,
    locked: bool,
}

struct SkillRow {
    name: String,
    description: String,
    source: String,
    locked: bool,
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
    let served = state.session_skills(project.as_ref()).await?;
    let composed = context::compose_with(&effective, &served).instructions;
    let locks = skills::workspace_locks(&*state.store).await?;
    let disables = match &project {
        Some(p) => state.store.source_disables(p.id.as_uuid()).await?,
        None => vec![],
    };
    let sources = state
        .store
        .list_sources()
        .await?
        .into_iter()
        .filter(|s| skills::servable(s))
        .filter_map(|s| {
            let layer = skills::layer(&s, project.as_ref())?;
            Some(SourceRow {
                commit: skills::commit_of(&s).chars().take(7).collect(),
                applies: if layer == "project" {
                    "This project"
                } else {
                    "All projects"
                },
                disabled: disables
                    .iter()
                    .any(|d| d.kind == KIND_SOURCE && d.target == s.repo),
                locked: skills::locked(&locks, &s.repo),
                repo: s.repo,
            })
        })
        .collect();
    let disabled_skills = disables
        .iter()
        .filter(|d| d.kind == KIND_SKILL)
        .map(|d| d.target.clone())
        .collect();
    let skill_rows = served
        .skills
        .iter()
        .map(|x| SkillRow {
            name: x.name.clone(),
            description: crate::shared::untrusted::fragment(
                &x.description,
                skills::DESCRIPTION_CHARS,
            ),
            source: x.source.clone(),
            locked: x.locked,
        })
        .collect();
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
        csrf: session.csrf.clone(),
        project_id: project.as_ref().map(|p| p.id.to_string()),
        sources,
        skills: skill_rows,
        disabled_skills,
        dropped: served.dropped,
        skill_errors: served.errors,
    };
    html(&page)
}

#[derive(Deserialize)]
pub struct SwitchForm {
    pub project: String,
    pub kind: String,
    pub target: String,
    /// `off` turns it off for the project; anything else turns it back on.
    pub state: String,
}

/// Turns a source or a skill off for one project, or back on. A disable of a source the
/// workspace repo locks is stored but ignored, and the page shows why.
pub async fn switch(
    State(state): State<AppState>,
    Form(form): Form<SwitchForm>,
) -> UiResult<Response> {
    let id = form
        .project
        .parse::<ProjectId>()
        .map_err(|_| super::views::UiError::NotFound("No such project."))?;
    let project = state
        .store
        .get_project(id)
        .await?
        .ok_or(super::views::UiError::NotFound("No such project."))?;
    let target = form.target.trim();
    if ![KIND_SOURCE, KIND_SKILL].contains(&form.kind.as_str())
        || target.is_empty()
        || target.len() > 200
    {
        return Err(super::views::UiError::Invalid(
            "Name a source repository or a skill.".into(),
        ));
    }
    state
        .store
        .set_source_disable(
            project.id.as_uuid(),
            &form.kind,
            target,
            form.state == "off",
            state.clock.now(),
        )
        .await?;
    Ok(Redirect::to(&format!(
        "/ui/settings/context?scope={}#context-skills",
        project.id
    ))
    .into_response())
}
