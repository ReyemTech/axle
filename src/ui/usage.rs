//! The Usage page: token use and its API-equivalent cost over a range, with filters, a
//! breakdown by one dimension, a per-day (per-hour for Today) list and a heatmap of the last 12
//! months. All state is in the query string, so a view can be bookmarked. Agent, Harness and
//! Host take several values (`?agent=a&agent=b`, "any of"); none is all. A filter value that
//! names nothing gives an empty table, never an error; only a malformed custom date is a 422.

use super::components::{Nav, PickerOptions, ProjectPicker, Shell};
use std::collections::BTreeSet;

use askama::Template;
use axum::Extension;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use time::macros::format_description;
use time::{Date, Duration, OffsetDateTime, Time};

use super::SessionCtx;
use super::views::{
    BoardQuery, Labels, ProjectLabel, UiError, UiResult, board_filter, html, picker_over,
    project_options,
};
use crate::domain::{AgentId, Billing, ProjectId, TaskId};
use crate::http::AppState;
use crate::store::{OptionSearch, TaskScope, UsageFilter, UsageGroup, UsageRow};

/// Agents whose harnesses and hosts the harness and host pickers offer.
const AGENT_OPTIONS: u32 = 500;
/// The longest gap-filled over-time list; a longer span lists only the days with usage.
const MAX_FILLED: i64 = 400;

#[derive(Default)]
pub struct UsageQuery {
    range: Option<String>,
    from: Option<String>,
    to: Option<String>,
    project: Option<String>,
    /// Every `agent=` value, trimmed, blanks and repeats dropped; empty is all agents.
    agent: Vec<String>,
    harness: Vec<String>,
    host: Vec<String>,
    task: Option<String>,
    model: Option<String>,
    billing: Option<String>,
    group: Option<String>,
}

impl UsageQuery {
    /// Parses a raw query string. `agent`, `harness` and `host` may repeat; any other key
    /// keeps its first value. A malformed query reads as no filters.
    fn parse(raw: Option<&str>) -> Self {
        let pairs: Vec<(String, String)> =
            serde_urlencoded::from_str(raw.unwrap_or_default()).unwrap_or_default();
        let mut q = UsageQuery::default();
        for (k, v) in pairs {
            let single = match k.as_str() {
                "range" => &mut q.range,
                "from" => &mut q.from,
                "to" => &mut q.to,
                "project" => &mut q.project,
                "task" => &mut q.task,
                "model" => &mut q.model,
                "billing" => &mut q.billing,
                "group" => &mut q.group,
                "agent" | "harness" | "host" => {
                    let list = match k.as_str() {
                        "agent" => &mut q.agent,
                        "harness" => &mut q.harness,
                        _ => &mut q.host,
                    };
                    let v = v.trim();
                    if !v.is_empty() && !list.iter().any(|x| x == v) {
                        list.push(v.to_string());
                    }
                    continue;
                }
                _ => continue,
            };
            if single.is_none() {
                *single = Some(v);
            }
        }
        q
    }
}

/// A trimmed, non-empty query value.
fn given(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// "845", "12.3k", "1.24M", "3.10B".
pub fn compact(n: f64) -> String {
    let n = n.max(0.0);
    if n < 999.5 {
        format!("{n:.0}")
    } else if n < 999_950.0 {
        format!("{:.1}k", n / 1e3)
    } else if n < 999_995_000.0 {
        format!("{:.2}M", n / 1e6)
    } else {
        format!("{:.2}B", n / 1e9)
    }
}

use crate::usage::money::thousands;
/// The shared formatters; `usd` stays reachable here for the UI's callers.
pub use crate::usage::money::usd;

/// The exact cost for a `title`: dollars with 6 decimals.
fn usd_exact(micros: f64) -> String {
    let micros = micros.max(0.0).round() as u64;
    format!(
        "${}.{:06}",
        thousands(micros / 1_000_000),
        micros % 1_000_000
    )
}

/// The exact token count for a `title`.
fn tokens_exact(n: f64) -> String {
    thousands(n.max(0.0).round() as u64)
}

pub(super) fn tokens(r: &UsageRow) -> f64 {
    r.input + r.output + r.cache_write + r.cache_read
}

/// Whether any record of the row has a price.
fn priced(r: &UsageRow) -> bool {
    r.unpriced < r.requests || r.requests == 0
}

/// "no price"; "$3.40", plus " est." when any record was not billed per token and
/// " + N no price" when some had no price.
pub(super) fn cost_text(r: &UsageRow) -> String {
    if !priced(r) {
        return "no price".into();
    }
    let mut s = usd(r.cost_micros);
    if r.estimated > 0 {
        s.push_str(" est.");
    }
    if r.unpriced > 0 {
        s.push_str(&format!(" + {} no price", r.unpriced));
    }
    s
}

/// A summed cost for the Totals: "no price" when nothing in it has a price, "≥ $X (some
/// models unpriced)" when only some records do (the sum is then a lower bound), else "$X".
/// `incomplete`: whether unpriced records may be missing from this sum.
fn total_cost(r: &UsageRow, micros: f64, incomplete: bool) -> Amount {
    if !priced(r) {
        return Amount {
            short: "no price".into(),
            exact: "no price".into(),
        };
    }
    if incomplete {
        return Amount {
            short: format!("\u{2265} {} (some models unpriced)", usd(micros)),
            exact: format!("\u{2265} {}", usd_exact(micros)),
        };
    }
    amount_usd(micros)
}

fn amount_usd(micros: f64) -> Amount {
    Amount {
        short: usd(micros),
        exact: usd_exact(micros),
    }
}

/// `data-share` (4 decimals, 0..1) and the visible percentage.
fn share(part: f64, whole: f64) -> (String, String) {
    let f = if whole > 0.0 {
        (part / whole).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let pct = (f * 100.0).round();
    let text = if f > 0.0 && pct < 1.0 {
        "<1%".to_string()
    } else {
        format!("{pct:.0}%")
    };
    (format!("{f:.4}"), text)
}

// ---------------------------------------------------------------- range

#[derive(Clone, Copy, PartialEq, Eq)]
enum Range {
    Today,
    Week,
    Month,
    All,
    Custom,
}

impl Range {
    const ALL: [(Range, &'static str, &'static str); 5] = [
        (Range::Today, "today", "Today"),
        (Range::Week, "7d", "7 days"),
        (Range::Month, "30d", "30 days"),
        (Range::All, "all", "All time"),
        (Range::Custom, "custom", "From/To dates"),
    ];

    fn parse(q: &UsageQuery) -> Range {
        let dated = given(&q.from).is_some() || given(&q.to).is_some();
        match given(&q.range) {
            None if dated => Range::Custom,
            Some(raw) => Self::ALL
                .iter()
                .find(|(_, v, _)| *v == raw)
                .map_or(Range::Week, |(r, _, _)| *r),
            None => Range::Week,
        }
    }
}

fn parse_day(raw: &str) -> UiResult<Date> {
    Date::parse(raw, format_description!("[year]-[month]-[day]"))
        .map_err(|_| UiError::Invalid("Dates are YYYY-MM-DD.".into()))
}

fn midnight(d: Date) -> OffsetDateTime {
    d.with_time(Time::MIDNIGHT).assume_utc()
}

/// The time bounds of the range and the first and last day (or hour) the over-time list
/// covers (`None`: from the first row with usage).
struct Span {
    from: Option<OffsetDateTime>,
    to: Option<OffsetDateTime>,
    first: Option<Date>,
    last: Date,
    /// The custom dates as given, swapped into order.
    from_day: String,
    to_day: String,
}

fn span(range: Range, q: &UsageQuery, now: OffsetDateTime) -> UiResult<Span> {
    let today = now.date();
    let rolling = |days: i64| {
        let from = now - Duration::days(days);
        Span {
            from: Some(from),
            to: None,
            first: Some(from.date()),
            last: today,
            from_day: String::new(),
            to_day: String::new(),
        }
    };
    Ok(match range {
        Range::Today => Span {
            from: Some(midnight(today)),
            to: None,
            first: Some(today),
            last: today,
            from_day: String::new(),
            to_day: String::new(),
        },
        Range::Week => rolling(7),
        Range::Month => rolling(30),
        Range::All => Span {
            from: None,
            to: None,
            first: None,
            last: today,
            from_day: String::new(),
            to_day: String::new(),
        },
        Range::Custom => {
            let mut from = given(&q.from).map(parse_day).transpose()?;
            let mut to = given(&q.to).map(parse_day).transpose()?;
            if let (Some(f), Some(t)) = (from, to)
                && f > t
            {
                (from, to) = (Some(t), Some(f));
            }
            Span {
                from: from.map(midnight),
                to: to.and_then(Date::next_day).map(midnight),
                first: from,
                last: to.unwrap_or(today),
                from_day: from.map(|d| d.to_string()).unwrap_or_default(),
                to_day: to.map(|d| d.to_string()).unwrap_or_default(),
            }
        }
    })
}

// ---------------------------------------------------------------- filters

const GROUPS: [(UsageGroup, &str, &str); 9] = [
    (UsageGroup::Project, "project", "Project"),
    (UsageGroup::Task, "task", "Task"),
    // Task rows folded into their root parent ([`fold_features`]).
    (UsageGroup::Task, "feature", "Feature"),
    (UsageGroup::Agent, "agent", "Agent"),
    (UsageGroup::Harness, "harness", "Harness"),
    (UsageGroup::Host, "host", "Host"),
    (UsageGroup::Account, "account", "Account"),
    (UsageGroup::Model, "model", "Model"),
    (UsageGroup::Day, "day", "Day"),
];

pub struct Opt {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

fn opts<'a>(values: impl IntoIterator<Item = (&'a str, &'a str)>, current: &str) -> Vec<Opt> {
    values
        .into_iter()
        .map(|(value, label)| Opt {
            value: value.to_string(),
            label: label.to_string(),
            selected: value == current,
        })
        .collect()
}

/// Distinct values as picker options, keeping a chosen value no agent has.
fn value_opts(mut values: BTreeSet<String>, chosen: &[String]) -> PickerOptions {
    values.extend(chosen.iter().cloned());
    values.into_iter().fold(PickerOptions::new(), |o, v| {
        let selected = chosen.contains(&v);
        o.option(&v, &v, selected)
    })
}

// ---------------------------------------------------------------- views

pub struct Amount {
    pub short: String,
    pub exact: String,
}

fn amount(n: f64) -> Amount {
    Amount {
        short: compact(n),
        exact: tokens_exact(n),
    }
}

pub struct Totals {
    pub input: Amount,
    pub output: Amount,
    pub cache_write: Amount,
    pub cache_read: Amount,
    pub cost: Amount,
    pub subscription: Amount,
}

pub struct UsageName {
    pub text: String,
    pub href: Option<String>,
    pub project: Option<ProjectLabel>,
    /// "no task" / "no project" and other names that are not a thing's own name.
    pub none: bool,
}

pub struct BreakdownRow {
    pub name: UsageName,
    pub requests: i64,
    pub input: Amount,
    pub output: Amount,
    pub cache_write: Amount,
    pub cache_read: Amount,
    pub cost: String,
    pub cost_exact: String,
    pub share: String,
    pub share_text: String,
}

pub struct Unattributed {
    pub cost: String,
    pub tokens: Amount,
    /// This view with `task=none`.
    pub href: String,
}

pub struct TimeRow {
    /// RFC 3339-ish for `<time datetime>`.
    pub datetime: String,
    pub label: String,
    pub tokens: Amount,
    pub cost: String,
    pub share: String,
}

// ---------------------------------------------------------------- year heatmap

/// Weeks the heatmap shows, ending with the current UTC week.
const HEAT_WEEKS: i64 = 53;

/// One day of the heatmap.
pub struct HeatCell {
    /// 0 = no usage, 1..=4 = quartile of the non-zero daily token totals; `None`: after today.
    pub level: Option<u8>,
    /// "Tue 3 Dec 2026: 1.20M tokens, $4.10".
    pub label: String,
    pub href: String,
}

/// One weekday row (Monday first): its label (Mon, Wed, Fri, else empty) and one cell a week.
pub struct HeatRow {
    pub label: &'static str,
    pub cells: Vec<HeatCell>,
}

pub struct Heatmap {
    /// One label per week column: the month whose 1st falls in that week, else empty.
    pub months: Vec<String>,
    pub rows: Vec<HeatRow>,
    /// "1.24M tokens · 42 active days · busiest Tue 3 Dec 2026 (120k tokens)"; `None`: no usage.
    pub summary: Option<String>,
}

/// The first and the last day of the heatmap: Monday 52 weeks before this week's Monday,
/// and this week's Sunday.
fn heat_days(today: Date) -> (Date, Date) {
    let monday = today - Duration::days(i64::from(today.weekday().number_days_from_monday()));
    (
        monday - Duration::weeks(HEAT_WEEKS - 1),
        monday + Duration::days(6),
    )
}

fn heat_day_label(d: Date) -> String {
    d.format(format_description!(
        "[weekday repr:short] [day padding:none] [month repr:short] [year]"
    ))
    .unwrap_or_else(|_| d.to_string())
}

/// The token totals at the 25th, 50th and 75th percentile (nearest rank) of `nonzero`, sorted.
fn quartiles(nonzero: &[f64]) -> [f64; 3] {
    let at = |p: f64| {
        let n = nonzero.len();
        let i = ((p * n as f64).ceil() as usize).clamp(1, n) - 1;
        nonzero[i]
    };
    [at(0.25), at(0.5), at(0.75)]
}

fn level(v: f64, q: &[f64; 3]) -> u8 {
    if v <= 0.0 {
        0
    } else if v <= q[0] {
        1
    } else if v <= q[1] {
        2
    } else if v <= q[2] {
        3
    } else {
        4
    }
}

/// The heatmap from per-day rows (`UsageGroup::Day`) over `heat_days(today)`; `link` is the
/// query string of the page's other filters, without a range.
fn heatmap(rows: &[UsageRow], today: Date, link: &[(&str, String)]) -> Heatmap {
    let by_day: std::collections::HashMap<&str, &UsageRow> = rows
        .iter()
        .filter_map(|r| r.key.as_deref().map(|k| (k, r)))
        .collect();
    let (first, _) = heat_days(today);
    let day_at = |week: i64, weekday: i64| first + Duration::days(week * 7 + weekday);

    let mut nonzero: Vec<f64> = rows.iter().map(tokens).filter(|t| *t > 0.0).collect();
    nonzero.sort_by(f64::total_cmp);
    let q = if nonzero.is_empty() {
        [0.0; 3]
    } else {
        quartiles(&nonzero)
    };

    let zero = UsageRow::default();
    let mut total = 0.0;
    let mut active = 0;
    let mut busiest: Option<(Date, f64)> = None;
    let rows = (0..7)
        .map(|weekday| HeatRow {
            label: match weekday {
                0 => "Mon",
                2 => "Wed",
                4 => "Fri",
                _ => "",
            },
            cells: (0..HEAT_WEEKS)
                .map(|week| {
                    let d = day_at(week, weekday);
                    let day = d.to_string();
                    if d > today {
                        return HeatCell {
                            level: None,
                            label: String::new(),
                            href: String::new(),
                        };
                    }
                    let r = by_day.get(day.as_str()).copied().unwrap_or(&zero);
                    let t = tokens(r);
                    let label = if r.requests == 0 && t <= 0.0 {
                        format!("{}: no usage", heat_day_label(d))
                    } else {
                        format!(
                            "{}: {} tokens, {}",
                            heat_day_label(d),
                            compact(t),
                            cost_text(r)
                        )
                    };
                    if t > 0.0 {
                        total += t;
                        active += 1;
                        if busiest.is_none_or(|(_, b)| t > b) {
                            busiest = Some((d, t));
                        }
                    }
                    let mut pairs: Vec<(&str, &str)> = vec![
                        ("range", "custom"),
                        ("from", day.as_str()),
                        ("to", day.as_str()),
                    ];
                    pairs.extend(link.iter().map(|(k, v)| (*k, v.as_str())));
                    HeatCell {
                        level: Some(level(t, &q)),
                        label,
                        href: format!(
                            "/ui/usage?{}",
                            serde_urlencoded::to_string(&pairs).unwrap_or_default()
                        ),
                    }
                })
                .collect(),
        })
        .collect();
    let months = (0..HEAT_WEEKS)
        .map(|week| {
            (0..7)
                .map(|weekday| day_at(week, weekday))
                .find(|d| d.day() == 1)
                .map(|d| {
                    d.format(format_description!("[month repr:short]"))
                        .unwrap_or_default()
                })
                .unwrap_or_default()
        })
        .collect();
    let summary = busiest.map(|(d, t)| {
        format!(
            "{} tokens \u{b7} {active} active {} \u{b7} busiest {} ({} tokens)",
            compact(total),
            if active == 1 { "day" } else { "days" },
            heat_day_label(d),
            compact(t)
        )
    });
    Heatmap {
        months,
        rows,
        summary,
    }
}

#[derive(Template)]
#[template(path = "usage.html")]
struct UsagePage {
    shell: Shell,
    ranges: Vec<Opt>,
    custom: bool,
    from_day: String,
    to_day: String,
    project_picker: ProjectPicker,
    /// The Agent filter's choices, grouped by project (none selected is all).
    agents: PickerOptions,
    /// The Harness filter's choices (none selected is all).
    harnesses: PickerOptions,
    /// The Host filter's choices (none selected is all).
    hosts: PickerOptions,
    billings: Vec<Opt>,
    model: String,
    task: String,
    groups: Vec<Opt>,
    group_label: &'static str,
    totals: Totals,
    share_header: &'static str,
    rows: Vec<BreakdownRow>,
    /// Usage on no task in this view; `None` when a task filter is set.
    unattributed: Option<Unattributed>,
    hourly: bool,
    days: Vec<TimeRow>,
    heat: Heatmap,
}

async fn name(
    labels: &mut Labels<'_>,
    group: UsageGroup,
    key: Option<&str>,
) -> UiResult<UsageName> {
    let plain = |text: &str, none: bool| UsageName {
        text: text.to_string(),
        href: None,
        project: None,
        none,
    };
    let Some(key) = key else {
        return Ok(match group {
            UsageGroup::Task => plain("no task", true),
            UsageGroup::Project => plain("no project", true),
            UsageGroup::Account => plain("default login", true),
            _ => plain("none", true),
        });
    };
    Ok(match group {
        UsageGroup::Project => match key.parse::<ProjectId>() {
            Ok(id) => {
                let p = labels.project(id);
                UsageName {
                    text: p.name.clone(),
                    href: None,
                    project: Some(p),
                    none: false,
                }
            }
            Err(_) => plain(key, false),
        },
        UsageGroup::Task => match key.parse::<TaskId>() {
            Ok(id) => match labels.task_title(id).await? {
                Some(title) => UsageName {
                    text: title,
                    href: Some(format!("/ui/tasks/{id}")),
                    project: None,
                    none: false,
                },
                None => plain(key, false),
            },
            Err(_) => plain(key, false),
        },
        UsageGroup::Agent => match key.parse::<AgentId>() {
            Ok(id) => plain(&labels.agent_label(id).await?, false),
            Err(_) => plain(key, false),
        },
        _ => plain(key, false),
    })
}

/// Task rows folded into their root parent task: one row per feature, its sums added up.
/// "No task" stays its own row. `requests` and `sessions` add up per subtask, so a record
/// split between two subtasks of one feature counts twice there.
async fn fold_features(
    store: &dyn crate::store::Store,
    rows: Vec<UsageRow>,
) -> UiResult<Vec<UsageRow>> {
    let mut roots: std::collections::HashMap<TaskId, TaskId> = std::collections::HashMap::new();
    let mut out: Vec<UsageRow> = Vec::new();
    for r in rows {
        let key = match r.key.as_deref().and_then(|k| k.parse::<TaskId>().ok()) {
            Some(id) => {
                let mut root = id;
                // Bounded: a parent chain is short, and a cycle would be a broken store.
                for _ in 0..32 {
                    if let Some(&known) = roots.get(&root) {
                        root = known;
                        break;
                    }
                    match store.get_task(root).await?.and_then(|t| t.parent_id) {
                        Some(parent) => root = parent,
                        None => break,
                    }
                }
                roots.insert(id, root);
                Some(root.to_string())
            }
            None => r.key.clone(),
        };
        match out.iter_mut().find(|o| o.key == key) {
            Some(o) => {
                o.requests += r.requests;
                o.sessions += r.sessions;
                o.input += r.input;
                o.output += r.output;
                o.cache_write += r.cache_write;
                o.cache_read += r.cache_read;
                o.cost_micros += r.cost_micros;
                o.unpriced += r.unpriced;
                o.estimated += r.estimated;
                o.estimated_cost_micros += r.estimated_cost_micros;
            }
            None => out.push(UsageRow { key, ..r }),
        }
    }
    Ok(out)
}

/// Usage by cost, rows without any priced record last, then by tokens.
fn sort_rows(rows: &mut [UsageRow]) {
    rows.sort_by(|a, b| {
        priced(b)
            .cmp(&priced(a))
            .then(b.cost_micros.total_cmp(&a.cost_micros))
            .then(tokens(b).total_cmp(&tokens(a)))
            .then(a.key.cmp(&b.key))
    });
}

/// One row per day from `first` to `last` (per hour of today up to `hourly`, when given),
/// zero rows for gaps.
fn time_rows(
    rows: &[UsageRow],
    hourly: Option<OffsetDateTime>,
    first: Option<Date>,
    last: Date,
) -> Vec<TimeRow> {
    let by_key: std::collections::HashMap<&str, &UsageRow> = rows
        .iter()
        .filter_map(|r| r.key.as_deref().map(|k| (k, r)))
        .collect();
    let mut keys: Vec<String> = if let Some(now) = hourly {
        (0..=now.hour())
            .map(|h| format!("{}T{h:02}", now.date()))
            .collect()
    } else {
        let data_first = rows
            .iter()
            .filter_map(|r| r.key.as_deref())
            .filter_map(|k| parse_day(k).ok())
            .min();
        match first.or(data_first) {
            Some(f) if (last - f).whole_days() <= MAX_FILLED => {
                let mut out = Vec::new();
                let mut d = f;
                while d <= last {
                    out.push(d.to_string());
                    match d.next_day() {
                        Some(n) => d = n,
                        None => break,
                    }
                }
                out
            }
            _ => by_key.keys().map(|k| k.to_string()).collect(),
        }
    };
    keys.sort();
    let zero = UsageRow::default();
    let busiest = rows.iter().map(tokens).fold(0.0, f64::max);
    keys.into_iter()
        .map(|k| {
            let r = by_key.get(k.as_str()).copied().unwrap_or(&zero);
            let (share, _) = share(tokens(r), busiest);
            let (datetime, label) = if hourly.is_some() {
                let hour = k.get(11..13).unwrap_or("00").to_string();
                (format!("{}:00Z", k), format!("{hour}:00"))
            } else {
                (k.clone(), k.clone())
            };
            TimeRow {
                datetime,
                label,
                tokens: amount(tokens(r)),
                cost: cost_text(r),
                share,
            }
        })
        .collect()
}

/// `GET /ui/usage`.
pub async fn usage_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: axum::http::HeaderMap,
    RawQuery(raw): RawQuery,
) -> UiResult<Response> {
    if let Some(react) = super::react::page(
        &state,
        &session,
        &headers,
        "/ui/usage",
        raw.as_deref(),
        "Usage",
    )
    .await
    {
        return react;
    }
    let mut q = UsageQuery::parse(raw.as_deref());
    q.project = super::nav::scoped_project(&state, &session, q.project.take()).await?;
    let now = state.clock.now();
    let range = Range::parse(&q);
    let span = span(range, &q, now)?;
    let group_raw = given(&q.group).unwrap_or("project");
    let (group, group_value, group_label) = GROUPS
        .iter()
        .find(|(_, v, _)| *v == group_raw)
        .copied()
        .unwrap_or(GROUPS[0]);

    // Each filter value either narrows the query or names nothing (`matches` false).
    let mut matches = true;
    let project = match board_filter(
        &*state.store,
        &BoardQuery {
            project: q.project.clone(),
            expand: None,
            priority: None,
        },
    )
    .await
    {
        Ok(p) => p,
        Err(UiError::NotFound(_)) => {
            matches = false;
            None
        }
        Err(e) => return Err(e),
    };
    // Any of the agents; an id that does not parse names nothing, so only when every one
    // fails does the filter match nothing.
    let agents: Vec<AgentId> = q.agent.iter().filter_map(|raw| raw.parse().ok()).collect();
    matches &= q.agent.is_empty() || !agents.is_empty();
    let task = given(&q.task).and_then(|raw| {
        let scope = if raw.eq_ignore_ascii_case("none") {
            Some(TaskScope::NoTask)
        } else {
            raw.parse::<TaskId>()
                .ok()
                .map(|id| TaskScope::Task { id, subtasks: true })
        };
        matches &= scope.is_some();
        scope
    });
    let billing = given(&q.billing).and_then(|raw| {
        let b = raw.parse::<Billing>().ok();
        matches &= b.is_some();
        b
    });
    let model = given(&q.model).map(str::to_string);
    let filter = UsageFilter {
        from: span.from,
        to: span.to,
        project: project.as_ref().map(|p| p.id),
        agents: agents.clone(),
        harnesses: q.harness.clone(),
        hosts: q.host.clone(),
        task,
        model: model.clone(),
        billing,
    };

    let hourly = range == Range::Today;
    // The heatmap ignores the range: the last 53 weeks, through today, with the other filters.
    // Each day is the whole UTC day, as the From/To range its cell links to counts it.
    let (heat_first, _) = heat_days(now.date());
    // Usage on no task, unless a task filter already narrows the view.
    let unattributed_filter = filter.task.is_none().then(|| UsageFilter {
        task: Some(TaskScope::NoTask),
        ..filter.clone()
    });
    // The sums are independent reads, so they run at once.
    let (total, mut rows, time, heat_rows, unattributed) = if matches {
        let over = if hourly {
            UsageGroup::Hour
        } else {
            UsageGroup::Day
        };
        let heat_filter = UsageFilter {
            from: Some(midnight(heat_first)),
            to: now.date().next_day().map(midnight),
            ..filter.clone()
        };
        let (total, rows, time, heat, unattributed) = tokio::try_join!(
            state.usage.summary(&filter, UsageGroup::Total),
            state.usage.summary(&filter, group),
            state.usage.summary(&filter, over),
            state.usage.summary(&heat_filter, UsageGroup::Day),
            async {
                match &unattributed_filter {
                    Some(f) => state.usage.summary(f, UsageGroup::Total).await,
                    None => Ok(Vec::new()),
                }
            },
        )?;
        (
            total.into_iter().next().unwrap_or_default(),
            rows,
            time,
            heat,
            unattributed.into_iter().next(),
        )
    } else {
        (
            UsageRow::default(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        )
    };
    if group_value == "feature" {
        rows = fold_features(&*state.store, rows).await?;
    }
    // The filters in the form's order; a repeated filter repeats its key.
    let lists =
        |k: &'static str, vs: &[String]| vs.iter().map(|v| (k, v.clone())).collect::<Vec<_>>();
    let singles = |pairs: &[(&'static str, &Option<String>)]| {
        pairs
            .iter()
            .filter_map(|(k, v)| given(v).map(|v| (*k, v.to_string())))
            .collect::<Vec<_>>()
    };
    let heat_link: Vec<(&str, String)> = singles(&[("project", &q.project)])
        .into_iter()
        .chain(lists("agent", &q.agent))
        .chain(lists("harness", &q.harness))
        .chain(lists("host", &q.host))
        .chain(singles(&[
            ("billing", &q.billing),
            ("model", &q.model),
            ("task", &q.task),
            ("group", &q.group),
        ]))
        .chain(super::nav::explicit_all(q.project.as_deref()).then(|| ("project", String::new())))
        .collect();
    rows.retain(|r| r.requests > 0);
    sort_rows(&mut rows);
    let range_value = Range::ALL
        .iter()
        .find(|(r, _, _)| *r == range)
        .map_or("7d", |(_, v, _)| v);
    // The same view, narrowed to usage on no task.
    let unattributed = unattributed.map(|u| {
        let mut pairs: Vec<(&str, String)> = vec![("range", range_value.to_string())];
        if range == Range::Custom {
            pairs.push(("from", span.from_day.clone()));
            pairs.push(("to", span.to_day.clone()));
        }
        pairs.extend(heat_link.iter().filter(|(k, _)| *k != "task").cloned());
        pairs.push(("task", "none".into()));
        Unattributed {
            cost: cost_text(&u),
            tokens: amount(tokens(&u)),
            href: format!(
                "/ui/usage?{}",
                serde_urlencoded::to_string(&pairs).unwrap_or_default()
            ),
        }
    });

    let by_cost = total.cost_micros > 0.0;
    let mut labels = Labels::load(&*state.store).await?;
    let mut breakdown = Vec::with_capacity(rows.len());
    for r in &rows {
        let (share, share_text) = if by_cost && !priced(r) {
            // Its cost is unknown, so it has no share of the priced cost.
            ("0.0000".to_string(), "no price".to_string())
        } else if by_cost {
            share(r.cost_micros, total.cost_micros)
        } else {
            share(tokens(r), tokens(&total))
        };
        breakdown.push(BreakdownRow {
            name: name(&mut labels, group, r.key.as_deref()).await?,
            requests: r.requests,
            input: amount(r.input),
            output: amount(r.output),
            cache_write: amount(r.cache_write),
            cache_read: amount(r.cache_read),
            cost: cost_text(r),
            cost_exact: usd_exact(r.cost_micros),
            share,
            share_text,
        });
    }

    // The agent picker searches the server (`/ui/options/agents`), so it starts with the
    // chosen agents and the most recently active few.
    let listed = state.store.list_agents(AGENT_OPTIONS).await?;
    let top = state
        .store
        .agent_options(&OptionSearch {
            project: None,
            text: None,
            limit: super::options::DEFAULT_LIMIT,
        })
        .await?;
    let mut agent_opts: Vec<(String, String, String, bool)> = Vec::with_capacity(top.len());
    for m in &top {
        let a = &m.agent;
        let project = a
            .project_id
            .map(|p| labels.project(p).name)
            .unwrap_or_else(|| "no project".into());
        agent_opts.push((
            project,
            super::options::agent_label(&a.harness, &a.host),
            a.id.to_string(),
            agents.contains(&a.id),
        ));
    }
    // A chosen agent past the top ones stays chosen, so the URL round-trips.
    for id in agents
        .iter()
        .filter(|id| !top.iter().any(|m| m.agent.id == **id))
    {
        // The harness and host pickers' agents are already read; only a chosen agent past
        // those costs a read.
        let known = match listed.iter().find(|a| a.id == *id) {
            Some(a) => Some(a.clone()),
            None => state.store.get_agent(*id).await?,
        };
        let (group, label) = match known {
            Some(a) => (
                a.project_id
                    .map(|p| labels.project(p).name)
                    .unwrap_or_else(|| "no project".into()),
                super::options::agent_label(&a.harness, &a.host),
            ),
            None => ("not listed".into(), labels.agent_label(*id).await?),
        };
        agent_opts.push((group, label, id.to_string(), true));
    }
    agent_opts.sort();
    let agent_picker = agent_opts.into_iter().fold(
        PickerOptions::new(),
        |o, (project, label, value, selected)| o.grouped(project, value, label, selected),
    );
    let harnesses = value_opts(
        listed.iter().map(|a| a.harness.clone()).collect(),
        &q.harness,
    );
    let hosts = value_opts(listed.iter().map(|a| a.host.clone()).collect(), &q.host);

    let shell = Shell::load(&state, &session, Nav::Usage).await?;
    let recent = super::views::recent_projects(&state, &shell, labels.projects.values()).await?;
    html(&UsagePage {
        shell,
        ranges: opts(Range::ALL.iter().map(|(_, v, l)| (*v, *l)), range_value),
        custom: range == Range::Custom,
        from_day: span.from_day,
        to_day: span.to_day,
        project_picker: picker_over(
            ProjectPicker::new("usage-project", "project", "Project")
                .with_all("All projects")
                .recent(recent),
            &project_options(&labels, project.as_ref().map(|p| p.id)),
        ),
        agents: agent_picker,
        harnesses,
        hosts,
        billings: opts(
            [
                ("", "Any billing"),
                ("subscription", "subscription"),
                ("api", "api"),
                ("unknown", "unknown"),
            ],
            billing.map_or("", |b| b.as_str()),
        ),
        model: model.unwrap_or_default(),
        task: given(&q.task).unwrap_or_default().to_string(),
        groups: opts(GROUPS.iter().map(|(_, v, l)| (*v, *l)), group_value),
        group_label,
        totals: Totals {
            input: amount(total.input),
            output: amount(total.output),
            cache_write: amount(total.cache_write),
            cache_read: amount(total.cache_read),
            cost: total_cost(&total, total.cost_micros, total.unpriced > 0),
            // With no subscription record it is a true $0.00; otherwise an unpriced record
            // may be one of them.
            subscription: if total.estimated == 0 {
                amount_usd(0.0)
            } else {
                total_cost(&total, total.estimated_cost_micros, total.unpriced > 0)
            },
        },
        share_header: if by_cost && total.unpriced > 0 {
            "Share of priced cost"
        } else if by_cost {
            "Share of cost"
        } else {
            "Share of tokens"
        },
        rows: breakdown,
        unattributed,
        hourly,
        days: time_rows(&time, hourly.then_some(now), span.first, span.last),
        heat: heatmap(&heat_rows, now.date(), &heat_link),
    })
}
