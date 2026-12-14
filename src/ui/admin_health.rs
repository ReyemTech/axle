//! `GET /ui/admin/health`: the server health page for the instance admin. It reads the
//! in-process health window (`crate::health`), so it works without the metrics listener and
//! on SQLite, plus a few live readings (pool, SSE streams, live sessions, table rows). It
//! only shows readings; alerting is Prometheus' job (`docs/monitoring.md`).
//!
//! Only the instance admin sees it ([`crate::http::AppState::instance_admin`]); anyone else
//! gets 404, as for a page that does not exist.

use askama::Template;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use time::OffsetDateTime;

use super::SessionCtx;
use super::components::{Cell, Column, DataTable, Nav, Shell};
use super::views::{UiError, UiResult, ago, html};
use crate::config::Backend;
use crate::health::{RouteSummary, WindowSummary, fmt_ms};
use crate::http::AppState;
use crate::metrics::SseStream;

/// One span the route table and the pool wait are shown for.
struct SpanDef {
    minutes: usize,
    label: &'static str,
    pool_label: &'static str,
    id: &'static str,
}

/// How long the page waits for each live database read. During an outage the reads give up
/// quickly and the page still shows its in-memory readings.
const DB_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `fut`, or an error once [`DB_READ_TIMEOUT`] has passed.
async fn bounded<T, E: std::fmt::Display>(
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(DB_READ_TIMEOUT, fut).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err("timed out".to_string()),
    }
}

const SPANS: [SpanDef; 2] = [
    SpanDef {
        minutes: 15,
        label: "last 15 minutes",
        pool_label: "Acquire wait p95, 15 min",
        id: "health-routes-15m",
    },
    SpanDef {
        minutes: 60,
        label: "last hour",
        pool_label: "Acquire wait p95, 1 h",
        id: "health-routes-1h",
    },
];

/// One labelled reading in a counter line.
pub struct Reading {
    pub label: &'static str,
    pub value: String,
}

fn reading(label: &'static str, value: impl ToString) -> Reading {
    Reading {
        label,
        value: value.to_string(),
    }
}

/// One span's route table and its totals.
pub struct Span {
    pub id: &'static str,
    pub title: String,
    pub note: String,
    pub table: DataTable,
}

#[derive(Template)]
#[template(path = "admin_health.html")]
struct HealthPage {
    shell: Shell,
    snapshot_at: String,
    server: Vec<Reading>,
    pool: Vec<Reading>,
    spans: Vec<Span>,
    loops: DataTable,
    tables: DataTable,
    slow: DataTable,
    slow_ms: u32,
}

/// Whether this session may see the instance admin's pages; 404 otherwise.
pub(super) fn require_instance_admin(state: &AppState) -> UiResult<()> {
    if state.instance_admin {
        Ok(())
    } else {
        Err(UiError::NotFound("No such page."))
    }
}

/// "2d 3h", "4h 12m", "5m 3s", "42s".
fn duration_text(d: time::Duration) -> String {
    let s = d.whole_seconds().max(0);
    match s {
        86_400.. => format!("{}d {}h", s / 86_400, s / 3_600 % 24),
        3_600.. => format!("{}h {}m", s / 3_600, s / 60 % 60),
        60.. => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{s}s"),
    }
}

fn route_row(r: &RouteSummary) -> Vec<Cell> {
    vec![
        Cell::new(&r.route),
        Cell::new(r.requests),
        Cell::new(r.p50),
        Cell::new(r.p95),
        Cell::new(r.p99),
        Cell::new(format!("{:.1}", r.mean_store_calls)),
    ]
}

fn span(id: &'static str, label: &str, w: &WindowSummary) -> Span {
    let table = w.routes.iter().fold(
        DataTable::new(
            "Requests by route",
            vec![
                Column::mono("Route"),
                Column::num("Requests"),
                Column::num("p50"),
                Column::num("p95"),
                Column::num("p99"),
                Column::num("Store calls / request"),
            ],
            "No requests in this span.",
        ),
        |t, r| t.row(route_row(r)),
    );
    Span {
        id,
        title: format!("Routes, {label}"),
        note: format!(
            "{} requests on {} routes · slowest p95 first",
            w.requests,
            w.routes.len()
        ),
        table,
    }
}

fn when(now: OffsetDateTime, t: Option<OffsetDateTime>) -> String {
    t.map_or_else(|| "never".to_string(), |t| ago(now, t))
}

pub(super) async fn health_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> UiResult<Response> {
    require_instance_admin(&state)?;
    let health = state.metrics.health();
    let now = health.now();
    let windows: Vec<WindowSummary> = SPANS.iter().map(|d| health.summary(d.minutes)).collect();

    // Live reads: a failing database must not take the page down with it, nor hold it up.
    // The pool's counts come from the pool itself, without a connection; the reads that need
    // one run together, each bounded by `DB_READ_TIMEOUT`.
    let db = state.store.db_stats(false).await;
    let (table_rows, counts, shell) = tokio::join!(
        bounded(state.store.db_stats(true)),
        bounded(
            state
                .store
                .metrics_counts(now, now - state.config.presence_stale)
        ),
        bounded(Shell::load(&state, &session, Nav::Settings)),
    );
    let unavailable = || "unavailable".to_string();

    let mut pool = Vec::new();
    match &db {
        Ok(s) => {
            pool.push(reading("Pool size (max)", s.pool_max));
            pool.push(reading("Open connections", s.pool_size));
            pool.push(reading("In use", s.pool_size.saturating_sub(s.pool_idle)));
            pool.push(reading("Idle", s.pool_idle));
        }
        Err(_) => pool.push(reading("Pool", unavailable())),
    }
    for (d, w) in SPANS.iter().zip(&windows) {
        pool.push(Reading {
            label: d.pool_label,
            value: w.pool_wait_p95.map_or_else(
                || "no checkouts".to_string(),
                |q| format!("{q} ({} checkouts)", w.pool_acquires),
            ),
        });
    }

    let backend = match state.config.backend {
        Backend::Sqlite(_) => "SQLite",
        Backend::Postgres(_) => "Postgres",
    };
    let server = vec![
        reading("Version", crate::version::VERSION),
        reading("Uptime", duration_text(health.uptime())),
        reading("Database", backend),
        reading(
            "Live sessions",
            counts
                .as_ref()
                .map_or_else(|_| unavailable(), |c| c.live_sessions.to_string()),
        ),
        reading(
            "SSE subscribers, web UI",
            state.metrics.sse_subscribers(SseStream::Ui),
        ),
        reading(
            "SSE subscribers, agents",
            state.metrics.sse_subscribers(SseStream::V1),
        ),
        reading(
            "Prometheus listener",
            state
                .config
                .metrics_bind
                .map_or_else(|| "off".to_string(), |a| format!("on, {a}")),
        ),
    ];

    let tables = match table_rows.as_ref().ok().and_then(|s| s.table_rows.as_ref()) {
        Some(rows) => rows.iter().fold(
            DataTable::new(
                "Rows in growing tables",
                vec![Column::mono("Table"), Column::num("Rows")],
                "No table counts.",
            ),
            |t, (name, n)| t.row(vec![Cell::new(name), Cell::new(n)]),
        ),
        None => DataTable::new(
            "Rows in growing tables",
            vec![Column::mono("Table"), Column::num("Rows")],
            "Table counts are unavailable.",
        ),
    };

    let loops = health.loops().iter().fold(
        DataTable::new(
            "Background loops",
            vec![
                Column::mono("Loop"),
                Column::text("Last pass ended"),
                Column::num("Last pass took"),
                Column::num("Passes"),
                Column::num("Errors, 1 h"),
                Column::num("Errors, total"),
                Column::text("Last error"),
            ],
            "No background loops.",
        ),
        |t, l| {
            t.row(vec![
                Cell::new(l.r#loop.as_str()),
                Cell::new(when(now, l.last_at)),
                Cell::new(
                    l.last_took
                        .map_or_else(|| "–".to_string(), |d| fmt_ms(d.as_secs_f64() * 1000.0)),
                ),
                Cell::new(l.runs),
                Cell::new(l.errors_last_hour),
                Cell::new(l.errors_total),
                Cell::new(when(now, l.last_error_at)),
            ])
        },
    );

    let ms = |d: std::time::Duration| fmt_ms(d.as_secs_f64() * 1000.0);
    let slow = health.slow_requests().iter().fold(
        DataTable::new(
            "Recent slow requests",
            vec![
                Column::text("When"),
                Column::mono("Request"),
                Column::num("Status"),
                Column::num("Total"),
                Column::num("Store"),
                Column::num("Store calls"),
                Column::num("Pool wait"),
                Column::mono("Slowest store methods"),
            ],
            "No slow requests since the server started.",
        ),
        |t, s| {
            let top: Vec<String> = s
                .top
                .iter()
                .map(|m| format!("{} ×{} {}", m.method, m.calls, ms(m.elapsed)))
                .collect();
            t.row(vec![
                Cell::new(ago(now, s.at)),
                Cell::new(format!("{} {}", s.method, s.route)),
                Cell::new(s.status),
                Cell::new(ms(s.total)),
                Cell::new(ms(s.store)),
                Cell::new(s.calls),
                Cell::new(format!("{} ({} checkouts)", ms(s.acquire_wait), s.acquires)),
                Cell::new(top.join(", ")),
            ])
        },
    );

    let spans = SPANS
        .iter()
        .zip(&windows)
        .map(|(d, w)| span(d.id, d.label, w))
        .collect();

    html(&HealthPage {
        // The page reads memory; it still renders when the top bar's counts cannot be read.
        shell: match shell {
            Ok(shell) => shell,
            Err(e) => {
                eprintln!("axl: health page: top bar counts unavailable: {e}");
                Shell::without_pulse(&session, Nav::Settings)
            }
        },
        snapshot_at: now
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
        server,
        pool,
        spans,
        loops,
        tables,
        slow,
        slow_ms: state.config.slow_request_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_text_picks_two_units() {
        assert_eq!(duration_text(time::Duration::seconds(42)), "42s");
        assert_eq!(duration_text(time::Duration::seconds(303)), "5m 3s");
        assert_eq!(duration_text(time::Duration::seconds(93_600)), "1d 2h");
    }
}
