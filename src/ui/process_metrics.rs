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
use crate::store::{ProcessCiCause, ProcessReviewRounds};

#[derive(Template)]
#[template(path = "process_metrics.html")]
struct MetricsPage {
    shell: Shell,
    report: ProcessMetricsReport,
    projects: Vec<Project>,
    project_picker: ProjectPicker,
    periods: [u8; 3],
    flake_share: Option<String>,
    /// The `project` the page was asked for (blank is All projects), kept in its own links.
    project_param: Option<String>,
    /// How many review-round and failing-check rows to show: [`TOP`], or all of them.
    rounds_shown: usize,
    checks_shown: usize,
}

/// Rows the Review rounds and CI failures tables show until `?rounds=all` / `?checks=all`.
const TOP: usize = 10;

/// The page's own query, besides the report filters: `rounds=all` and `checks=all`.
#[derive(serde::Deserialize)]
pub(super) struct ShowAll {
    rounds: Option<String>,
    checks: Option<String>,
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
        crate::service::process_metrics::duration_words(*seconds)
    }

    /// This page with the same project and period, showing all review rounds and failing
    /// checks or only the top [`TOP`], ending at `anchor`.
    fn href(&self, rounds_all: bool, checks_all: bool, anchor: &str) -> String {
        let days = self.report.days.to_string();
        let mut pairs = vec![("days", days.as_str())];
        if let Some(project) = &self.project_param {
            pairs.insert(0, ("project", project.as_str()));
        }
        if rounds_all {
            pairs.push(("rounds", "all"));
        }
        if checks_all {
            pairs.push(("checks", "all"));
        }
        let query = serde_urlencoded::to_string(&pairs).unwrap_or_default();
        format!("/ui/metrics?{query}#{anchor}")
    }

    fn review_rounds(&self) -> &[ProcessReviewRounds] {
        &self.report.review_rounds[..self.rounds_shown]
    }

    fn ci_causes(&self) -> &[ProcessCiCause] {
        &self.report.ci_causes[..self.checks_shown]
    }

    fn rounds_all(&self) -> bool {
        self.rounds_shown > TOP
    }

    fn checks_all(&self) -> bool {
        self.checks_shown > TOP
    }
}

pub(super) async fn metrics_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(mut query): Query<ProcessMetricsQuery>,
    Query(show): Query<ShowAll>,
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
    let shown = |all: Option<String>, len: usize| {
        if all.as_deref() == Some("all") {
            len
        } else {
            len.min(TOP)
        }
    };
    html(&MetricsPage {
        rounds_shown: shown(show.rounds, report.review_rounds.len()),
        checks_shown: shown(show.checks, report.ci_causes.len()),
        shell,
        report,
        projects,
        project_picker,
        periods: PERIODS,
        flake_share,
        project_param: query.project,
    })
}
