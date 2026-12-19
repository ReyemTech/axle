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
    PERIODS, ProcessMetricsError, ProcessMetricsQuery, ProcessMetricsReport, WaitStats,
    count_change_words, duration_words, report,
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
    tiles: Vec<Tile>,
    /// Pull requests by review rounds: 1, 2, 3, 4 and 5 or more.
    rounds_histogram: Chart,
    stage_bars: Chart,
}

/// One "At a glance" tile: a headline value, its change in words and, when the report keeps
/// a weekly series for it, a 12-week sparkline.
struct Tile {
    key: &'static str,
    label: String,
    value: String,
    change: String,
    trend: Option<Chart>,
}

/// A chart `static/charts.js` draws with uPlot from its `data-` attributes: the labels and
/// values as JSON arrays (`null` for no value), and the same in words for `aria-label`.
struct Chart {
    labels: String,
    values: String,
    /// `rate`, `duration` (seconds) or `count`: how charts.js formats a hovered value.
    unit: &'static str,
    text: String,
    /// Each label with its value in words, for a written-out list.
    points: Vec<(String, String)>,
}

impl Chart {
    /// `points` are `(label, value, value in words)`.
    fn new(title: &str, unit: &'static str, points: Vec<(String, Option<f64>, String)>) -> Self {
        let text = points
            .iter()
            .map(|(label, _, words)| format!("{label} {words}"))
            .collect::<Vec<_>>()
            .join(", ");
        let labels: Vec<&str> = points.iter().map(|(l, _, _)| l.as_str()).collect();
        let values: Vec<Option<f64>> = points.iter().map(|(_, v, _)| *v).collect();
        Chart {
            labels: serde_json::to_string(&labels).unwrap_or_default(),
            values: serde_json::to_string(&values).unwrap_or_default(),
            unit,
            text: format!("{title}: {text}."),
            points: points.into_iter().map(|(l, _, w)| (l, w)).collect(),
        }
    }

    /// The p50 of each week, as a duration chart.
    fn weekly_p50(title: &str, weeks: &[WaitStats]) -> Self {
        Chart::new(
            title,
            "duration",
            weeks
                .iter()
                .map(|w| {
                    (
                        w.start_label(),
                        w.p50_seconds.map(|s| s as f64),
                        wait_words(w.p50_seconds),
                    )
                })
                .collect(),
        )
    }
}

fn wait_words(seconds: Option<i64>) -> String {
    seconds.map_or_else(|| "No samples".to_string(), duration_words)
}

/// A p50's change from the previous period in words: `up 2h 0m (slower)`,
/// `down 5m 0s (faster)`, `no change`, or `no comparison` when either has no samples.
fn duration_change_words(current: Option<i64>, previous: Option<i64>) -> String {
    match (current, previous) {
        (Some(c), Some(p)) if c > p => format!("up {} (slower)", duration_words(c - p)),
        (Some(c), Some(p)) if c < p => format!("down {} (faster)", duration_words(p - c)),
        (Some(_), Some(_)) => "no change".to_string(),
        _ => "no comparison".to_string(),
    }
}

fn tiles(report: &ProcessMetricsReport, flake_share: Option<&str>) -> Vec<Tile> {
    let d = &report.delivery;
    let f = &d.followups;
    let mut tiles = vec![Tile {
        key: "followup-rate",
        label: "Linked follow-ups per 1,000 merges".into(),
        value: f.current.rate_words(),
        change: f.rate_change_words(),
        trend: Some(Chart::new(
            "Linked follow-ups per 1,000 merges, last 12 weeks",
            "rate",
            f.weeks
                .iter()
                .map(|w| {
                    let provisional = if w.provisional { " (provisional)" } else { "" };
                    let label = format!("{}{provisional}", w.start_label());
                    (label, w.rate_per_1000, w.rate_words())
                })
                .collect(),
        )),
    }];
    for w in &d.owner_waits {
        let label = format!("Owner wait p50: {}", w.label);
        tiles.push(Tile {
            key: w.kind.as_str(),
            value: wait_words(w.current.p50_seconds),
            change: duration_change_words(w.current.p50_seconds, w.previous.p50_seconds),
            trend: Some(Chart::weekly_p50(
                &format!("{label}, last 12 weeks"),
                &w.weeks,
            )),
            label,
        });
    }
    let p = &d.push_to_deploy;
    tiles.push(Tile {
        key: "push-to-deploy",
        label: "First push to deployed p50".into(),
        value: wait_words(p.current.p50_seconds),
        change: duration_change_words(p.current.p50_seconds, p.previous.p50_seconds),
        trend: Some(Chart::weekly_p50(
            "First push to deployed p50, last 12 weeks",
            &p.weeks,
        )),
    });
    // shortcut: the report keeps no previous period or weekly series for these three, so
    // their tiles have no change or sparkline; add them to the report to draw one.
    let days = report.days;
    tiles.extend([
        Tile {
            key: "review-rounds-p95",
            label: "Review rounds p95".into(),
            value: report
                .review_rounds_p95
                .map_or_else(|| "No samples".to_string(), |r| r.to_string()),
            change: format!("last {days} days; no weekly history"),
            trend: None,
        },
        Tile {
            key: "flake-rate",
            label: "Flake rate".into(),
            value: flake_share.unwrap_or("No samples").to_string(),
            change: format!("last {days} days; no weekly history"),
            trend: None,
        },
        Tile {
            key: "stalled",
            label: "Stalled now".into(),
            value: report.stalled_tasks.len().to_string(),
            change: "at the snapshot; no weekly history".into(),
            trend: None,
        },
    ]);
    tiles
}

/// Pull requests by their review rounds, in buckets 1, 2, 3, 4 and 5 or more.
fn rounds_histogram(report: &ProcessMetricsReport) -> Chart {
    let mut buckets = [0i64; 5];
    for row in &report.review_rounds {
        buckets[(row.rounds.clamp(1, 5) - 1) as usize] += 1;
    }
    Chart::new(
        "Pull requests by review rounds",
        "count",
        buckets
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let label = if i == 4 {
                    "5+".to_string()
                } else {
                    (i + 1).to_string()
                };
                let rounds = if i == 0 { "round" } else { "rounds" };
                (format!("{label} {rounds}"), Some(*n as f64), n.to_string())
            })
            .collect(),
    )
}

fn stage_bars(report: &ProcessMetricsReport) -> Chart {
    Chart::new(
        "Completed cycle time by stage, average",
        "duration",
        report
            .stages
            .iter()
            .map(|s| {
                (
                    s.label().to_string(),
                    s.completed.mean_seconds.map(|v| v as f64),
                    wait_words(s.completed.mean_seconds),
                )
            })
            .collect(),
    )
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

    /// A guardrail rule's row anchor, which the task page's Checks panel links to.
    fn rule_anchor(&self, id: &str) -> String {
        super::checks::rule_anchor(id)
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
        tiles: tiles(&report, flake_share.as_deref()),
        rounds_histogram: rounds_histogram(&report),
        stage_bars: stage_bars(&report),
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
