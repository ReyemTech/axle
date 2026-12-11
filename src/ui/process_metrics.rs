use super::components::{Nav, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::{Query, State};
use axum::response::Response;

use super::SessionCtx;
use super::views::{UiError, UiResult, html};
use crate::domain::{Project, ProjectId};
use crate::http::AppState;
use crate::service::process_metrics::{
    PERIODS, ProcessMetricsError, ProcessMetricsQuery, ProcessMetricsReport, report,
};

#[derive(Template)]
#[template(path = "process_metrics.html")]
struct MetricsPage {
    shell: Shell,
    report: ProcessMetricsReport,
    projects: Vec<Project>,
    periods: [u8; 3],
    flake_share: Option<String>,
}

impl MetricsPage {
    fn selected(&self, id: &ProjectId) -> bool {
        self.report.project_id == Some(*id)
    }

    fn project_name(&self, id: &ProjectId) -> &str {
        self.projects
            .iter()
            .find(|project| project.id == *id)
            .map_or("", |project| project.display_name.as_str())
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
    Query(query): Query<ProcessMetricsQuery>,
) -> UiResult<Response> {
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

    html(&MetricsPage {
        shell: Shell::load(&state, &session, Nav::Metrics).await?,
        report,
        projects,
        periods: PERIODS,
        flake_share,
    })
}
