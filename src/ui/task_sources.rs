//! Project-scoped GitHub Issue intake configuration.

use axum::Extension;
use axum::extract::{Form, Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::projects::project_of;
use super::views::{UiError, UiResult};
use crate::delivery::engine::github::github_host;
use crate::delivery::links::RepoRef;
use crate::http::AppState;
use crate::store::TaskSourceConfig;

#[derive(Deserialize)]
pub struct SourceForm {
    repo: String,
    mode: String,
    label: String,
    project_node_id: String,
    status_field: String,
    todo_value: String,
    enabled: Option<String>,
}

pub async fn save(
    State(state): State<AppState>,
    Extension(_session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Form(form): Form<SourceForm>,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    let host = github_host(&state.config.github.api_url);
    let repo = RepoRef::parse(&form.repo)
        .ok_or_else(|| UiError::Invalid("Enter owner/repository.".into()))?;
    let (trigger, external_project_id, config_json) = match form.mode.as_str() {
        "label" => {
            let label = form.label.trim();
            if label.is_empty() {
                return Err(UiError::Invalid("Enter an intake label.".into()));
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
            if node.is_empty() || field.is_empty() || todo.is_empty() {
                return Err(UiError::Invalid(
                    "Enter a project, status field, and Todo value.".into(),
                ));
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
    let enabled = form.enabled.as_deref() == Some("on");
    if enabled {
        let client = state.merger.as_ref().ok_or_else(|| {
            UiError::Invalid(
                "Connect a GitHub write credential before enabling issue intake.".into(),
            )
        })?;
        client.probe_issue_access(&repo).await.map_err(|_| {
            UiError::Invalid("GitHub cannot read Issues in this repository.".into())
        })?;
        client.probe_issue_write_access(&repo).await.map_err(|_| {
            UiError::Invalid("The connected GitHub credential needs Issues: write access.".into())
        })?;
        if trigger == "project_status" {
            let config: serde_json::Value = serde_json::from_str(&config_json).unwrap_or_default();
            client
                .list_project_issues(
                    &repo,
                    &external_project_id,
                    config["status_field"].as_str().unwrap_or_default(),
                    config["todo_value"].as_str().unwrap_or_default(),
                )
                .await
                .map_err(|_| {
                    UiError::Invalid("GitHub cannot read this Projects v2 status.".into())
                })?;
        }
    }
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

pub struct SourceView {
    pub repo: String,
    pub label: String,
    pub project_node_id: String,
    pub status_field: String,
    pub todo_value: String,
    pub enabled: bool,
    pub trigger: String,
    pub pending: i64,
    pub last_error: Option<String>,
    pub retry_at: Option<String>,
}

pub async fn view(
    state: &AppState,
    project: crate::domain::ProjectId,
) -> Result<SourceView, crate::store::StoreError> {
    let host = github_host(&state.config.github.api_url);
    let config = state
        .store
        .get_task_source_config(project, "github", &host)
        .await?;
    let health = state
        .store
        .task_source_effect_health(project, "github", &host)
        .await?;
    let retry_at = health.retry_at.map(|at| {
        at.format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default()
    });
    let Some(config) = config else {
        return Ok(SourceView {
            repo: String::new(),
            label: "axle".into(),
            project_node_id: String::new(),
            status_field: "Status".into(),
            todo_value: "Todo".into(),
            enabled: false,
            trigger: "label".into(),
            pending: health.pending,
            last_error: health.last_error,
            retry_at,
        });
    };
    let raw: serde_json::Value = serde_json::from_str(&config.config_json).unwrap_or_default();
    Ok(SourceView {
        repo: raw["repo"].as_str().unwrap_or_default().into(),
        label: config
            .trigger
            .strip_prefix("label:")
            .unwrap_or("axle")
            .into(),
        project_node_id: config.external_project_id,
        status_field: raw["status_field"].as_str().unwrap_or("Status").into(),
        todo_value: raw["todo_value"].as_str().unwrap_or("Todo").into(),
        enabled: config.enabled,
        trigger: match config.trigger.as_str() {
            t @ ("project_status" | "any") => t,
            _ => "label",
        }
        .into(),
        pending: health.pending,
        last_error: health.last_error,
        retry_at,
    })
}
