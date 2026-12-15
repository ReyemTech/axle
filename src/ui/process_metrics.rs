use super::components::{Nav, ProjectPicker, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::{Query, State};
use axum::response::Response;

use super::SessionCtx;
use super::views::{UiError, UiResult, html};
use crate::domain::{Project, ProjectId};
use crate::http::AppState;
use crate::service::process_metrics::{
    PERIODS, ProcessMetricsError, ProcessMetricsQuery, ProcessMetricsReport, count_change_words,
    report,
};

#[derive(Template)]
#[template(path = "process_metrics.html")]
struct MetricsPage {
    shell: Shell,
    report: ProcessMetricsReport,
    projects: Vec<Project>,
    project_picker: ProjectPicker,
    periods: [u8; 3],
    flake_share: Option<String>,
}

impl MetricsPage {
    fn project_name(&self, id: &ProjectId) -> &str {
        self.projects
            .iter()
            .find(|project| project.id == *id)
            .map_or("", |project| project.display_name.as_str())
    }

    fn count_change(&self, current: &i64, previous: &i64) -> String {
        count_change_words(*current, *previous)
    }

    /// A wait as the page shows it: `3h 5m`, or `No samples`.
    fn wait(&self, seconds: &Option<i64>) -> String {
        seconds.map_or_else(|| "No samples".to_string(), |s| self.age(&s))
    }

    fn age(&self, seconds: &i64) -> String {
        match *seconds {
            86_400.. => format!("{}d {}h", seconds / 86_400, seconds / 3_600 % 24),
            3_600.. => format!("{}h {}m", seconds / 3_600, seconds / 60 % 60),
            60.. => format!("{}m {}s", seconds / 60, seconds % 60),
            _ => format!("{seconds}s"),
        }
    }
}

pub(super) async fn metrics_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(mut query): Query<ProcessMetricsQuery>,
) -> UiResult<Response> {
    query.project = super::nav::scoped_project(&state, &session, query.project.take()).await?;
    let report = report(&*state.store, &query, state.clock.now())
        .await
        .map_err(|error| match error {
            ProcessMetricsError::Days => UiError::BadRequest("Days must be 7, 30, or 90."),
            ProcessMetricsError::Project => UiError::NotFound("Unknown project."),
            ProcessMetricsError::Store(error) => error.into(),
        })?;
    let projects = state.store.list_projects().await?;
    let flake_share = report
        .flake_rate
        .map(|rate| format!("{:.1}%", rate * 100.0));

    let shell = Shell::load(&state, &session, Nav::Metrics).await?;
    let recent = super::views::recent_projects(&state, &shell, projects.iter()).await?;
    let project_picker = projects
        .iter()
        .filter(|p| p.listed() || report.project_id == Some(p.id))
        .fold(
            ProjectPicker::new("metrics-project", "project", "Project")
                .with_all("All projects")
                .recent(recent),
            |picker, p| {
                picker.option(
                    p.id,
                    Some(&p.key),
                    &p.display_name,
                    report.project_id == Some(p.id),
                )
            },
        );
    html(&MetricsPage {
        shell,
        report,
        projects,
        project_picker,
        periods: PERIODS,
        flake_share,
    })
}
