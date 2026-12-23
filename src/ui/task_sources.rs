//! Project-scoped GitHub Issue intake configuration.

use axum::Extension;
use axum::extract::{Form, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::projects::project_of;
use super::views::{UiError, UiResult};
use crate::delivery::engine::github::github_host;
use crate::delivery::github::client::{GhError, GithubClient};
use crate::delivery::github::credentials::{GithubCredentials, TokenPurpose};
use crate::delivery::links::RepoRef;
use crate::domain::Project;
use crate::http::AppState;
use crate::store::TaskSourceConfig;

#[derive(Deserialize)]
pub struct SourceForm {
    #[serde(default)]
    repo: String,
    mode: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    project_node_id: String,
    #[serde(default)]
    status_field: String,
    #[serde(default)]
    todo_value: String,
    enabled: Option<String>,
}

/// A refused save: the form as sent, the field to mark, and the reason in words.
pub struct SourceRefused {
    form: SourceForm,
    field: &'static str,
    error: String,
}

type Refusal = (&'static str, String);

/// The project's own repository (`owner/name`) when its key names one on the configured
/// GitHub host; `None` for a local project or another forge.
fn default_repo(state: &AppState, p: &Project) -> Option<String> {
    let host = github_host(&state.config.github.api_url);
    p.key
        .split('/')
        .next()
        .filter(|h| h.eq_ignore_ascii_case(&host))?;
    super::options::repo_of(p)
}

pub async fn save(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Form(form): Form<SourceForm>,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    let host = github_host(&state.config.github.api_url);
    let (trigger, external_project_id, config_json) = match check(&state, &project, &form).await? {
        Ok(saved) => saved,
        Err((field, error)) => {
            let refused = SourceRefused { form, field, error };
            let mut res = super::projects::render_detail(
                &state,
                &session,
                &project,
                None,
                &Default::default(),
                Some(&refused),
            )
            .await?;
            *res.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
            return Ok(res);
        }
    };
    let enabled = form.enabled.as_deref() == Some("on");
    // This form does not choose the standing job: saving keeps the one already bound.
    let standing_job_id = state
        .store
        .get_task_source_config(project.id, "github", &host)
        .await?
        .and_then(|c| c.standing_job_id);
    state
        .store
        .set_task_source_config(&TaskSourceConfig {
            project_id: project.id,
            source: "github".into(),
            host,
            external_project_id,
            enabled,
            trigger,
            config_json,
            updated_at: state.clock.now(),
            standing_job_id,
        })
        .await?;
    Ok(Redirect::to(&format!("/ui/projects/{id}#sources")).into_response())
}

/// Validates the form and, when it enables the source, checks GitHub access: the saved
/// `(trigger, external_project_id, config_json)`, or the field to mark and why. An unknown
/// mode (only a hand-made request sends one) is a plain `Invalid`.
async fn check(
    state: &AppState,
    project: &Project,
    form: &SourceForm,
) -> UiResult<Result<(String, String, String), Refusal>> {
    let typed = form.repo.trim();
    let repo = if typed.is_empty() {
        default_repo(state, project)
    } else {
        Some(typed.to_string())
    };
    let Some(repo) = repo.as_deref().and_then(RepoRef::parse) else {
        return Ok(Err(("repo", "Enter the repository as owner/name.".into())));
    };
    let saved = match form.mode.as_str() {
        "label" => {
            let label = form.label.trim();
            if label.is_empty() {
                return Ok(Err(("label", "Enter an intake label.".into())));
            }
            (
                format!("label:{label}"),
                String::new(),
                serde_json::json!({"repo":repo.to_string()}).to_string(),
            )
        }
        "project_status" => {
            let node = form.project_node_id.trim();
            let field = form.status_field.trim();
            let todo = form.todo_value.trim();
            let missing = [
                (
                    node,
                    "project_node_id",
                    "Enter the Projects v2 project node ID.",
                ),
                (field, "status_field", "Enter the status field."),
                (todo, "todo_value", "Enter the Todo value."),
            ];
            if let Some((_, name, error)) = missing.into_iter().find(|(v, ..)| v.is_empty()) {
                return Ok(Err((name, error.into())));
            }
            (
                "project_status".to_string(),
                node.to_string(),
                serde_json::json!({"repo":repo.to_string(),"status_field":field,"todo_value":todo})
                    .to_string(),
            )
        }
        "any" => (
            "any".to_string(),
            String::new(),
            serde_json::json!({"repo":repo.to_string()}).to_string(),
        ),
        _ => return Err(UiError::Invalid("Choose a supported intake mode.".into())),
    };
    if form.enabled.as_deref() == Some("on") {
        let Some(client) = state.merger.as_ref() else {
            return Ok(Err((
                "repo",
                "Connect a GitHub write credential before enabling issue intake.".into(),
            )));
        };
        if let Err(refused) = probe(state, client, &repo).await {
            return Ok(Err(("repo", refused)));
        }
        if saved.0 == "project_status" {
            let config: serde_json::Value = serde_json::from_str(&saved.2).unwrap_or_default();
            if let Err(e) = client
                .list_project_issues(
                    &repo,
                    &saved.1,
                    config["status_field"].as_str().unwrap_or_default(),
                    config["todo_value"].as_str().unwrap_or_default(),
                )
                .await
            {
                return Ok(Err((
                    "project_node_id",
                    format!("GitHub cannot read this Projects v2 status ({e})."),
                )));
            }
        }
    }
    Ok(Ok(saved))
}

/// Issues read with the read credential, then Issues write with the write credential: by
/// the installation's stored grant for an App, by the token's role otherwise. Each failure
/// is reported in its own words.
async fn probe(state: &AppState, client: &GithubClient, repo: &RepoRef) -> Result<(), String> {
    match client.probe_issue_access(repo).await {
        Ok(()) => {}
        Err(GhError::NotFound) => {
            return Err(format!(
                "GitHub cannot read Issues in {repo} (no access, or Issues are off)."
            ));
        }
        Err(e) => return Err(format!("{repo}: {e}.")),
    }
    let grants = match &state.credentials {
        Some(c) => c.app_grants(repo, TokenPurpose::Merge).await,
        None => Ok(None),
    };
    match grants {
        Err(e) => Err(format!("{repo}: {e}.")),
        Ok(Some((account, granted))) => {
            if granted["issues"].as_str() == Some("write") {
                Ok(())
            } else {
                Err(format!(
                    "The GitHub App's installation on {account} does not grant Issues: write for {repo}. Accept it on GitHub; see GitHub in Settings."
                ))
            }
        }
        Ok(None) => match client.probe_issue_write_access(repo).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                let who = match &state.credentials {
                    Some(c) => c.source_for(repo, TokenPurpose::Merge).await.ok().flatten(),
                    None => None,
                }
                .map_or_else(|| "The write token".to_string(), |s| s.short());
                Err(format!(
                    "{who} has less than triage access to {repo}, so it cannot comment on or close issues."
                ))
            }
            Err(e) => Err(format!("{repo}: {e}.")),
        },
    }
}

pub struct SourceView {
    pub repo: String,
    /// The repository a blank field saves (the project's own), or the generic hint.
    pub repo_placeholder: String,
    pub label: String,
    pub project_node_id: String,
    pub status_field: String,
    pub todo_value: String,
    pub enabled: bool,
    pub trigger: String,
    pub pending: i64,
    pub last_error: Option<String>,
    pub retry_at: Option<String>,
    /// A refused save's reason, shown on the form.
    pub error: Option<String>,
    /// The form field the refusal is about (`repo`, `label`, …); empty when none.
    pub invalid: &'static str,
}

/// The form: the stored config (the project's repository when none is saved), or what a
/// refused save sent, with its reason.
pub async fn view(
    state: &AppState,
    project: &Project,
    refused: Option<&SourceRefused>,
) -> Result<SourceView, crate::store::StoreError> {
    let host = github_host(&state.config.github.api_url);
    let config = state
        .store
        .get_task_source_config(project.id, "github", &host)
        .await?;
    let health = state
        .store
        .task_source_effect_health(project.id, "github", &host)
        .await?;
    let retry_at = health.retry_at.map(|at| {
        at.format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default()
    });
    let own = default_repo(state, project);
    let mut v = SourceView {
        repo: own.clone().unwrap_or_default(),
        repo_placeholder: own.unwrap_or_else(|| "owner/repository".into()),
        label: "axle".into(),
        project_node_id: String::new(),
        status_field: "Status".into(),
        todo_value: "Todo".into(),
        enabled: false,
        trigger: "label".into(),
        pending: health.pending,
        last_error: health.last_error,
        retry_at,
        error: None,
        invalid: "",
    };
    if let Some(config) = config {
        let raw: serde_json::Value = serde_json::from_str(&config.config_json).unwrap_or_default();
        if let Some(repo) = raw["repo"].as_str().filter(|r| !r.is_empty()) {
            v.repo = repo.into();
        }
        v.label = config
            .trigger
            .strip_prefix("label:")
            .unwrap_or("axle")
            .into();
        v.project_node_id = config.external_project_id;
        v.status_field = raw["status_field"].as_str().unwrap_or("Status").into();
        v.todo_value = raw["todo_value"].as_str().unwrap_or("Todo").into();
        v.enabled = config.enabled;
        v.trigger = match config.trigger.as_str() {
            t @ ("project_status" | "any") => t,
            _ => "label",
        }
        .into();
    }
    if let Some(r) = refused {
        let f = &r.form;
        v.repo = f.repo.clone();
        v.label = f.label.clone();
        v.project_node_id = f.project_node_id.clone();
        v.status_field = f.status_field.clone();
        v.todo_value = f.todo_value.clone();
        v.enabled = f.enabled.as_deref() == Some("on");
        v.trigger = f.mode.clone();
        v.error = Some(r.error.clone());
        v.invalid = r.field;
    }
    Ok(v)
}
