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
    count_change_words, day_label, duration_words, report,
};
use crate::service::velocity::{
    FeatureTime, STEP_BUCKETS, Spread, VelocityReport, velocity_report,
};
use crate::store::{DeliveryMergeFilter, ProcessCiCause, ProcessReviewRounds};
use time::{Duration, OffsetDateTime};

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
    velocity: VelocityReport,
    /// Velocity and feature flow, in page order.
    throughput_types: Chart,
    throughput_lines: Chart,
    lead_time: Chart,
    pr_size: Chart,
    feature_cycle: Chart,
    feature_time: Chart,
    feature_steps: Chart,
    wip: Chart,
    queue: Chart,
    releases: Chart,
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

/// One series of a chart: its name, the colour token it is drawn in and its values.
#[derive(serde::Serialize)]
struct Series {
    name: String,
    /// A series colour (DESIGN.md, The Series Keep Their Words Rule): `chart-1`..`chart-6`,
    /// `sig-red` (blocked, failed), `sig-green` (merged), `muted` (other) or `text` (chore).
    color: &'static str,
    values: Vec<Option<f64>>,
    #[serde(skip)]
    words: Vec<String>,
}

/// What each category is drawn in, the same on every chart.
mod colour {
    pub const ONE: &str = "chart-1";
    pub const P50: &str = "chart-1";
    pub const P90: &str = "chart-6";
    pub const WORK: &str = "chart-1";
    pub const REVIEW: &str = "chart-2";
    pub const PLAN: &str = "chart-3";
    pub const BLOCKED_ON_YOU: &str = "chart-4";
    pub const DELIVERING: &str = "chart-5";
    pub const READY: &str = "chart-6";
    pub const BLOCKED: &str = "sig-red";
    pub const FAILED: &str = "sig-red";
    pub const MERGED: &str = "sig-green";
    pub const OTHER: &str = "muted";
    pub const CHORE: &str = "text";
    pub const ADDED: &str = "chart-5";
    pub const DELETED: &str = "chart-4";
    /// Merge types: feat, fix, perf, refactor, docs, test, chore, revert, other.
    pub const TYPES: [&str; 9] = [
        "chart-1", "chart-2", "chart-3", "chart-4", "chart-5", "chart-6", CHORE, "sig-red", OTHER,
    ];
}

/// A value in words: `3h 5m`, `12`, `4.5`, or `No samples`.
fn value_words(unit: &str, v: Option<f64>) -> String {
    match v {
        None => "No samples".to_string(),
        Some(v) if unit == "duration" => duration_words(v as i64),
        Some(v) if unit == "rate" => format!("{v:.1}"),
        Some(v) => format!("{}", v.round() as i64),
    }
}

/// A chart `static/charts.js` draws with uPlot from its `data-` attributes: the labels and
/// values as JSON arrays (`null` for no value), and the same in words for `aria-label`. A
/// chart of several series carries them as `data-series`, with a legend and a table.
struct Chart {
    /// `spark`, `bars`, `stack` (stacked bars) or `lines`.
    kind: &'static str,
    /// The legend's id stem.
    id: &'static str,
    /// The numbers table's class, `<id>-weeks`.
    table_class: String,
    title: String,
    labels: String,
    label_list: Vec<String>,
    /// The first series' values and colour (one-series charts).
    values: String,
    color: &'static str,
    series: Vec<Series>,
    series_json: String,
    /// `rate`, `duration` (seconds) or `count`: how charts.js formats a hovered value.
    unit: &'static str,
    text: String,
    /// Each label with its value in words, for a written-out list.
    points: Vec<(String, String)>,
}

impl Chart {
    /// `points` are `(label, value, value in words)`.
    fn new(title: &str, unit: &'static str, points: Vec<(String, Option<f64>, String)>) -> Self {
        let (labels, rest): (Vec<String>, Vec<(Option<f64>, String)>) =
            points.into_iter().map(|(l, v, w)| (l, (v, w))).unzip();
        let (values, words) = rest.into_iter().unzip();
        Chart::build(
            "bars",
            "",
            title,
            unit,
            labels,
            vec![Series {
                name: title.to_string(),
                color: colour::ONE,
                values,
                words,
            }],
        )
    }

    /// A chart of `series`, each `(name, colour, values)` over `labels`.
    fn series(
        kind: &'static str,
        id: &'static str,
        title: &str,
        unit: &'static str,
        labels: Vec<String>,
        series: Vec<(&str, &'static str, Vec<Option<f64>>)>,
    ) -> Self {
        let series = series
            .into_iter()
            .map(|(name, color, values)| Series {
                name: name.to_string(),
                color,
                words: values.iter().map(|v| value_words(unit, *v)).collect(),
                values,
            })
            .collect();
        Chart::build(kind, id, title, unit, labels, series)
    }

    fn build(
        kind: &'static str,
        id: &'static str,
        title: &str,
        unit: &'static str,
        labels: Vec<String>,
        series: Vec<Series>,
    ) -> Self {
        let said = |s: &Series| {
            labels
                .iter()
                .zip(&s.words)
                .map(|(l, w)| format!("{l} {w}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let text = match series.as_slice() {
            [one] => format!("{title}: {}.", said(one)),
            many => format!(
                "{title}: {}.",
                many.iter()
                    .map(|s| format!("{}: {}", s.name, said(s)))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let first = &series[0];
        Chart {
            kind,
            id,
            table_class: format!("{id}-weeks"),
            title: title.to_string(),
            labels: serde_json::to_string(&labels).unwrap_or_default(),
            values: serde_json::to_string(&first.values).unwrap_or_default(),
            color: first.color,
            points: labels.iter().cloned().zip(first.words.clone()).collect(),
            series_json: serde_json::to_string(&series).unwrap_or_default(),
            label_list: labels,
            series,
            unit,
            text,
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

fn tiles(
    report: &ProcessMetricsReport,
    velocity: &VelocityReport,
    flake_share: Option<&str>,
    until: OffsetDateTime,
) -> Vec<Tile> {
    let d = &report.delivery;
    let f = &d.followups;
    let trend_weeks = period_labels(until, Duration::weeks(1), velocity.merged_trend.len());
    let mut tiles = vec![
        Tile {
            key: "merged-prs",
            label: "Merged PRs".into(),
            value: velocity.merged.to_string(),
            change: count_change_words(velocity.merged, velocity.previous_merged),
            trend: Some(Chart::new(
                "Merged PRs per week, last 12 weeks",
                "count",
                trend_weeks
                    .iter()
                    .zip(&velocity.merged_trend)
                    .map(|(l, n)| (l.clone(), Some(*n as f64), n.to_string()))
                    .collect(),
            )),
        },
        Tile {
            key: "feature-cycle",
            label: "Feature cycle time p50".into(),
            value: wait_words(velocity.cycle_seconds.p50),
            change: duration_change_words(
                velocity.cycle_seconds.p50,
                velocity.previous_cycle_seconds.p50,
            ),
            trend: Some(Chart::new(
                "Feature cycle time p50, last 12 weeks",
                "duration",
                trend_weeks
                    .iter()
                    .zip(&velocity.cycle_trend)
                    .map(|(l, p50)| (l.clone(), p50.map(|s| s as f64), wait_words(*p50)))
                    .collect(),
            )),
        },
    ];
    tiles.push(Tile {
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
    });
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

/// The start of each trailing period of `len`, oldest first, as the charts label them.
fn period_labels(until: OffsetDateTime, len: Duration, n: usize) -> Vec<String> {
    (0..n)
        .rev()
        .map(|i| day_label(until - len * (i as i32 + 1)))
        .collect()
}

fn n(v: i64) -> Option<f64> {
    Some(v as f64)
}

fn p50_p90<'a>(
    spreads: impl Iterator<Item = &'a Spread> + Clone,
) -> Vec<(&'static str, &'static str, Vec<Option<f64>>)> {
    vec![
        (
            "p50",
            colour::P50,
            spreads.clone().map(|s| s.p50.map(|v| v as f64)).collect(),
        ),
        (
            "p90",
            colour::P90,
            spreads.map(|s| s.p90.map(|v| v as f64)).collect(),
        ),
    ]
}

/// The velocity and feature-flow charts, in page order.
struct VelocityCharts {
    throughput_types: Chart,
    throughput_lines: Chart,
    lead_time: Chart,
    pr_size: Chart,
    feature_cycle: Chart,
    feature_time: Chart,
    feature_steps: Chart,
    wip: Chart,
    queue: Chart,
    releases: Chart,
}

fn velocity_charts(v: &VelocityReport, until: OffsetDateTime) -> VelocityCharts {
    let weeks = period_labels(until, Duration::weeks(1), v.weeks.len());
    let days = period_labels(until, Duration::days(1), v.wip.len());
    let types = crate::service::velocity::TYPES.into_iter().chain(["other"]);
    let throughput_types = Chart::series(
        "stack",
        "throughput-types",
        "Merged PRs per week by type",
        "count",
        weeks.clone(),
        types
            .zip(colour::TYPES)
            .map(|(ty, color)| {
                let per_week = v
                    .weeks
                    .iter()
                    .map(|w| {
                        n(w.by_type
                            .iter()
                            .find(|(t, _)| *t == ty)
                            .map_or(0, |(_, c)| *c))
                    })
                    .collect();
                (ty, color, per_week)
            })
            .collect(),
    );
    let throughput_lines = Chart::series(
        "stack",
        "throughput-lines",
        "Lines added and deleted per week",
        "count",
        weeks.clone(),
        vec![
            (
                "Added",
                colour::ADDED,
                v.weeks.iter().map(|w| n(w.additions)).collect(),
            ),
            (
                "Deleted",
                colour::DELETED,
                v.weeks.iter().map(|w| n(w.deletions)).collect(),
            ),
        ],
    );
    let lead_time = Chart::series(
        "lines",
        "lead-time",
        "Pull request lead time, opened to merged, per week",
        "duration",
        weeks.clone(),
        p50_p90(v.weeks.iter().map(|w| &w.lead_seconds)),
    );
    let pr_size = Chart::series(
        "lines",
        "pr-size",
        "Pull request size, lines added plus deleted, per week",
        "count",
        weeks.clone(),
        p50_p90(v.weeks.iter().map(|w| &w.size_lines)),
    );
    let feature_cycle = Chart::series(
        "lines",
        "feature-cycle",
        "Feature cycle time by week done",
        "duration",
        weeks.clone(),
        p50_p90(v.feature_weeks.iter().map(|w| &w.cycle_seconds)),
    );
    let bucket = |name, color, pick: fn(&FeatureTime) -> i64| {
        let values: Vec<_> = v.feature_weeks.iter().map(|w| n(pick(&w.time))).collect();
        (name, color, values)
    };
    let feature_time = Chart::series(
        "stack",
        "feature-time",
        "Where feature time goes, per week done",
        "duration",
        weeks.clone(),
        vec![
            bucket("Agents working", colour::WORK, |t| t.work),
            bucket("Blocked on others", colour::BLOCKED, |t| {
                t.blocked_on_others
            }),
            bucket("Blocked on you", colour::BLOCKED_ON_YOU, |t| {
                t.blocked_on_you
            }),
            bucket("Waiting for plan approval", colour::PLAN, |t| {
                t.plan_approval
            }),
            bucket("In review or delivering", colour::REVIEW, |t| t.delivering),
            bucket("Ready to merge", colour::READY, |t| t.ready_to_merge),
            bucket("Merged, waiting for release", colour::DELIVERING, |t| {
                t.merged_to_released
            }),
        ]
        .into_iter()
        // Hidden where nothing waited for a release (Released off).
        .filter(|(name, _, values)| {
            *name != "Merged, waiting for release" || values.iter().any(|v| *v != Some(0.0))
        })
        .collect(),
    );
    let feature_steps = Chart::series(
        "bars",
        "feature-steps",
        "Feature cycle time p50 by steps",
        "duration",
        STEP_BUCKETS.iter().map(|b| format!("{b} steps")).collect(),
        vec![(
            "Cycle time p50",
            colour::ONE,
            v.step_buckets
                .iter()
                .map(|s| s.p50.map(|x| x as f64))
                .collect(),
        )],
    );
    let wip = Chart::series(
        "stack",
        "wip",
        "Tasks in progress per day by status",
        "count",
        days,
        vec![
            (
                "Claimed",
                colour::WORK,
                v.wip.iter().map(|d| n(d.claimed)).collect(),
            ),
            (
                "Blocked",
                colour::BLOCKED,
                v.wip.iter().map(|d| n(d.blocked)).collect(),
            ),
            (
                "In review",
                colour::REVIEW,
                v.wip.iter().map(|d| n(d.review)).collect(),
            ),
            (
                "Delivering",
                colour::DELIVERING,
                v.wip.iter().map(|d| n(d.delivering)).collect(),
            ),
        ],
    );
    let queue = Chart::series(
        "stack",
        "queue",
        "Merge-queue runs per week by outcome",
        "count",
        weeks.clone(),
        vec![
            (
                "Merged",
                colour::MERGED,
                v.queue_weeks.iter().map(|w| n(w.merged)).collect(),
            ),
            (
                "Dequeued for failed checks",
                colour::FAILED,
                v.queue_weeks.iter().map(|w| n(w.failed_checks)).collect(),
            ),
            (
                "Dequeued for another reason",
                colour::OTHER,
                v.queue_weeks.iter().map(|w| n(w.other_dequeues)).collect(),
            ),
        ],
    );
    let releases = Chart::series(
        "bars",
        "releases",
        "Releases per week",
        "count",
        weeks,
        vec![(
            "Releases",
            colour::ONE,
            v.release_weeks.iter().map(|r| n(*r)).collect(),
        )],
    );
    VelocityCharts {
        throughput_types,
        throughput_lines,
        lead_time,
        pr_size,
        feature_cycle,
        feature_time,
        feature_steps,
        wip,
        queue,
        releases,
    }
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

    /// A share in whole percent: `33%`, or `No samples`.
    fn percent(&self, share: &Option<f64>) -> String {
        share.map_or_else(
            || "No samples".to_string(),
            |s| format!("{:.0}%", s * 100.0),
        )
    }

    /// The share of released tasks whose lag was over 24 hours, in words.
    fn lag_over_day(&self) -> String {
        let r = &self.velocity.releases;
        self.percent(
            &(r.lag_seconds.samples > 0)
                .then_some(r.lag_over_day as f64 / r.lag_seconds.samples as f64),
        )
    }

    fn queue_runs(&self) -> i64 {
        self.velocity.merge_queue.merged + self.velocity.merge_queue.dequeued
    }
}

pub(super) async fn metrics_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(mut query): Query<ProcessMetricsQuery>,
    Query(show): Query<ShowAll>,
) -> UiResult<Response> {
    query.project = super::nav::scoped_project(&state, &session, query.project.take()).await?;
    let now = state.clock.now();
    let report = report(&*state.store, &query, now)
        .await
        .map_err(|error| match error {
            ProcessMetricsError::Days => UiError::BadRequest("Days must be 7, 30, or 90."),
            ProcessMetricsError::Project => UiError::NotFound("Unknown project."),
            ProcessMetricsError::Store(error) => error.into(),
        })?;
    let velocity = velocity_report(
        &*state.store,
        &DeliveryMergeFilter {
            project: report.project_id,
            since: now - Duration::days(i64::from(report.days)),
            until: now,
        },
    )
    .await?;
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
    let VelocityCharts {
        throughput_types,
        throughput_lines,
        lead_time,
        pr_size,
        feature_cycle,
        feature_time,
        feature_steps,
        wip,
        queue,
        releases,
    } = velocity_charts(&velocity, now);
    html(&MetricsPage {
        tiles: tiles(&report, &velocity, flake_share.as_deref(), now),
        throughput_types,
        throughput_lines,
        lead_time,
        pr_size,
        feature_cycle,
        feature_time,
        feature_steps,
        wip,
        queue,
        releases,
        velocity,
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
