//! The Settings page: the owner's defaults on one tab, one tab per project with its
//! overrides. Every value says whether it is the built-in default, the owner's default, or
//! overridden for the project, and can be reset to inherit. Writes go through the registry
//! (`crate::settings`), take effect on the next request, and are recorded in the settings
//! change log. Also `GET /ui`, which lands where `ui.default_view` says.

use std::collections::HashMap;

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::SessionCtx;
use super::views::{Pulse, UiError, UiResult, html, line_colours, pulse_counts};
use crate::domain::{Project, ProjectId};
use crate::events::Event;
use crate::http::AppState;
use crate::service::settings::{self, SettingsError};
use crate::settings::{
    CURRENCIES, EffectiveSetting, Kind, LAYOUTS, PAGES, SettingScope, Source, USAGE_SHOW,
    parse_clock,
};
use crate::store::StoreError;

// ---------------------------------------------------------------- landing

/// `GET /ui`: the page `ui.default_view` names, on its project when it names one that still
/// exists (else all projects).
pub async fn landing(State(state): State<AppState>) -> UiResult<Response> {
    let view = settings::effective(&*state.store, None)
        .await?
        .default_view();
    let project = match view.project {
        Some(key) => state.store.get_project_by_key(&key).await?,
        None => None,
    };
    let filter = |base: &str| match &project {
        Some(p) => format!("{base}?project={}", p.id),
        None => base.to_string(),
    };
    let to = match view.page.as_str() {
        "needs-you" => "/ui/#needs-you".to_string(),
        "inbox" => "/ui/inbox".to_string(),
        "tasks" => filter("/ui/history"),
        _ => filter("/ui/board"),
    };
    Ok(Redirect::to(&to).into_response())
}

// ---------------------------------------------------------------- page

#[derive(Deserialize, Default)]
pub struct SettingsQuery {
    /// `user` (default) or a project id.
    #[serde(default)]
    pub scope: Option<String>,
}

/// One tab: the owner's defaults or a project.
pub struct ScopeTab {
    pub href: String,
    pub label: String,
    /// The project's key (a tooltip) and line colour; `None` for the defaults tab.
    pub key: Option<String>,
    pub line: Option<u8>,
    pub current: bool,
}

pub struct Choice {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

/// One form control of a setting.
pub struct Field {
    /// The form field name.
    pub name: &'static str,
    pub label: &'static str,
    /// `select`, `number`, `text` or `check`.
    pub control: &'static str,
    pub options: Vec<Choice>,
    pub value: String,
    pub min: i64,
    pub max: i64,
    pub checked: bool,
    pub placeholder: &'static str,
}

/// One setting on the page.
pub struct SettingRow {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    /// Stored and shown, not acted on yet.
    pub later: bool,
    /// The effective value in words.
    pub value: String,
    /// Where it comes from, in words.
    pub source: String,
    /// `default`, `user` or `project` (a hook for styling; the words above carry it).
    pub source_kind: &'static str,
    /// This tab sets the key itself, so it can be reset.
    pub overridden: bool,
    pub reset_label: &'static str,
    /// `false` on a project tab for a key set in the owner's defaults only.
    pub editable: bool,
    pub fields: Vec<Field>,
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    csrf: Option<String>,
    logout: bool,
    /// A one-line notice above the page (after a session refresh).
    notice: Option<&'static str>,
    pulse: Option<Pulse>,
    nav: &'static str,
    tabs: Vec<ScopeTab>,
    /// The scope the forms write: `user` or the project id.
    scope: String,
    /// The project of a project tab.
    project: Option<String>,
    rows: Vec<SettingRow>,
}

/// The scope named by `?scope=` / the form's `scope`: `user` or an existing project's id.
async fn scope_of(
    state: &AppState,
    raw: Option<&str>,
) -> UiResult<(SettingScope, Option<Project>)> {
    match raw.map(str::trim).filter(|s| !s.is_empty() && *s != "user") {
        None => Ok((SettingScope::User, None)),
        Some(id) => {
            let id: ProjectId = id
                .parse()
                .map_err(|_| UiError::NotFound("No such project."))?;
            let p = state
                .store
                .get_project(id)
                .await?
                .ok_or(UiError::NotFound("No such project."))?;
            Ok((SettingScope::Project(p.id), Some(p)))
        }
    }
}

pub async fn settings_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<SettingsQuery>,
) -> UiResult<Response> {
    let (scope, project) = scope_of(&state, q.scope.as_deref()).await?;
    let mut all = state.store.list_projects().await?;
    all.sort_by(|a, b| {
        a.display_name
            .cmp(&b.display_name)
            .then_with(|| a.key.cmp(&b.key))
    });
    let lines = line_colours(&all);
    let current = project.as_ref().map(|p| p.id);
    let mut tabs = vec![ScopeTab {
        href: "/ui/settings".into(),
        label: "Your defaults".into(),
        key: None,
        line: None,
        current: current.is_none(),
    }];
    for p in &all {
        tabs.push(ScopeTab {
            href: format!("/ui/settings?scope={}", p.id),
            label: p.display_name.clone(),
            key: Some(p.key.clone()),
            line: Some(lines.get(&p.id).copied().unwrap_or(0)),
            current: current == Some(p.id),
        });
    }
    let effective = settings::effective(&*state.store, current).await?;
    let rows = effective
        .entries
        .iter()
        .map(|e| row(e, scope, &all))
        .collect();
    html(&SettingsPage {
        logout: session.logout,
        notice: session.notice,
        csrf: Some(session.csrf),
        pulse: Some(pulse_counts(&state).await?),
        nav: "settings",
        tabs,
        scope: scope.db_key(),
        project: project.map(|p| p.display_name),
        rows,
    })
}

fn label_of(value: &str) -> String {
    match value {
        "needs-you" => "Needs you (Overview)".into(),
        "tasks" => "Tasks (History)".into(),
        "full" => "Full cards".into(),
        "compact" => "Compact cards".into(),
        "both" => "Tokens and cost".into(),
        "cost" => "Cost only".into(),
        "tokens" => "Tokens only".into(),
        "system" => "Follow the system".into(),
        "single" => "One Shipping column".into(),
        "stages" => "A column per stage".into(),
        "resume" => "Resume held tasks".into(),
        "pickup" => "Resume and pick up".into(),
        "chain" => "Resume, pick up and chain".into(),
        "P1" | "P2" | "P3" | "USD" => value.into(),
        // handoff.driver
        "herdr" => "herdr".into(),
        "tmux" => "tmux (unverified)".into(),
        "none" => "Nothing: I type /clear".into(),
        // review.local_reviewer
        "auto" => "Auto: the other vendor first".into(),
        v => {
            let mut c = v.chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        }
    }
}

/// `value` of the choice key `key` in words: the auto-merge keys have words of their own.
fn choice_label(key: &str, value: &str) -> String {
    match (key, value) {
        ("delivery.auto_merge", "off") => "Off: you merge".into(),
        ("delivery.auto_merge", "docs_test_ci") => "Docs, tests and CI changes only".into(),
        ("delivery.auto_merge", "small") => {
            "Small changes (up to delivery.auto_merge_max_lines)".into()
        }
        ("delivery.update_branch", "auto") => "Auto: rebase onto the base".into(),
        ("delivery.update_branch", "rebase") => "Rebase onto the base".into(),
        ("delivery.update_branch", "merge") => "Merge the base in".into(),
        ("delivery.update_branch", "off") => "Off: you update it".into(),
        ("delivery.native_auto_merge", "off") => "Off: Axle merges itself".into(),
        ("delivery.native_auto_merge", "auto") => {
            "Auto: GitHub's auto-merge while checks run".into()
        }
        ("delivery.auto_merge", "all") => "Every clean pull request".into(),
        ("delivery.merge_method", "auto") => "Auto: the repository's default first".into(),
        ("delivery.merge_method", "merge") => "Merge commit".into(),
        ("review.source", "either") => "GitHub, then the local reviewer".into(),
        ("review.source", "github") => "GitHub only".into(),
        ("review.source", "local") => "Local reviewer only".into(),
        _ => label_of(value),
    }
}

fn choices_for(key: &str, options: &[&str], selected: Option<&str>) -> Vec<Choice> {
    options
        .iter()
        .map(|o| Choice {
            value: (*o).to_string(),
            label: choice_label(key, o),
            selected: selected == Some(*o),
        })
        .collect()
}

fn choices(options: &[&str], selected: Option<&str>) -> Vec<Choice> {
    options
        .iter()
        .map(|o| Choice {
            value: (*o).to_string(),
            label: label_of(o),
            selected: selected == Some(*o),
        })
        .collect()
}

fn select(name: &'static str, label: &'static str, options: Vec<Choice>) -> Field {
    Field {
        name,
        label,
        control: "select",
        options,
        value: String::new(),
        min: 0,
        max: 0,
        checked: false,
        placeholder: "",
    }
}

fn str_at<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    v.get(name).and_then(Value::as_str)
}

/// `ranges` as the text field shows them: `22:00-07:00, 12:00-13:00`.
fn ranges_text(v: &Value) -> String {
    v.get("ranges")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .filter_map(|r| Some(format!("{}-{}", str_at(r, "start")?, str_at(r, "end")?)))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn project_name(all: &[Project], key: &str) -> String {
    all.iter()
        .find(|p| p.key == key)
        .map(|p| p.display_name.clone())
        .unwrap_or_else(|| format!("{key} (no such project now: lands on all projects)"))
}

/// The value in words.
fn value_text(e: &EffectiveSetting, all: &[Project]) -> String {
    let v = &e.value;
    match e.spec.kind {
        Kind::Bool => if v.as_bool() == Some(true) {
            "On"
        } else {
            "Off"
        }
        .into(),
        Kind::Int { .. } => match (e.spec.key, v.as_i64()) {
            ("done.auto_ack_days", Some(0)) => "Off (never auto-ack)".into(),
            ("done.auto_ack_days", Some(n)) => format!("{n} day{}", if n == 1 { "" } else { "s" }),
            ("ui.board_column_cap", Some(n)) => format!("{n} cards"),
            ("delivery.auto_merge_max_lines", Some(n)) => {
                format!("{n} line{}", if n == 1 { "" } else { "s" })
            }
            ("review.min_rounds", Some(n)) => {
                format!("{n} reviewer{}", if n == 1 { "" } else { "s" })
            }
            (
                "work.stall_minutes" | "work.autonomy_idle_minutes" | "review.github_wait_minutes",
                Some(n),
            ) => {
                format!("{n} minutes")
            }
            ("needs_you.escalate_after_hours", Some(0)) => "At once".into(),
            ("needs_you.conflict_after_hours", Some(0)) => "Off (never shown)".into(),
            ("needs_you.conflict_after_hours" | "needs_you.escalate_after_hours", Some(n)) => {
                format!("{n} hour{}", if n == 1 { "" } else { "s" })
            }
            ("review.local_rounds", Some(n)) => {
                format!("{n} round{}", if n == 1 { "" } else { "s" })
            }
            ("handoff.context_percent", Some(n)) => format!("{n}% context"),
            ("work.autonomy_max_nudges", Some(n)) => {
                format!("{n} nudge{}", if n == 1 { "" } else { "s" })
            }
            ("work.autonomy_limit_percent", Some(n)) => {
                format!("{n}% of a 5-hour or weekly limit")
            }
            ("work.autonomy_daily_budget", Some(n)) => format!("${n} a day, API-key sessions"),
            ("work.autonomy_daily_budget_all", Some(0)) => "none".into(),
            ("work.autonomy_daily_budget_all", Some(n)) => {
                format!("${n} a day, all projects' API-key sessions")
            }
            (_, Some(n)) => n.to_string(),
            _ => v.to_string(),
        },
        Kind::Choice(_) => choice_label(e.spec.key, v.as_str().unwrap_or_default()),
        Kind::DefaultView => {
            let project = match str_at(v, "project") {
                Some("all") | None => "all projects".to_string(),
                Some(key) => project_name(all, key),
            };
            format!(
                "{} · {} · {}",
                label_of(str_at(v, "page").unwrap_or("board")),
                label_of(str_at(v, "layout").unwrap_or("full")),
                project
            )
        }
        Kind::UsageDisplay => format!(
            "{} · {}",
            label_of(str_at(v, "show").unwrap_or("both")),
            str_at(v, "currency").unwrap_or("USD")
        ),
        Kind::QuietHours => {
            let ranges = ranges_text(v);
            if ranges.is_empty() {
                "None".into()
            } else if v.get("human_mail_only").and_then(Value::as_bool) == Some(true) {
                format!("{ranges} · your mail still wakes agents")
            } else {
                format!("{ranges} · no wake-ups at all")
            }
        }
        Kind::Logins => {
            let list = logins_text(v);
            if list.is_empty() { "None".into() } else { list }
        }
    }
}

/// A `Kind::Logins` value as the comma-separated text its form field holds.
fn logins_text(v: &Value) -> String {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// The form controls for `e`, filled with its effective value.
fn fields(e: &EffectiveSetting, all: &[Project]) -> Vec<Field> {
    let v = &e.value;
    match e.spec.kind {
        Kind::Bool => vec![select(
            "value",
            "Value",
            vec![
                Choice {
                    value: "true".into(),
                    label: "On".into(),
                    selected: v.as_bool() == Some(true),
                },
                Choice {
                    value: "false".into(),
                    label: "Off".into(),
                    selected: v.as_bool() != Some(true),
                },
            ],
        )],
        Kind::Int { min, max } => vec![Field {
            name: "value",
            label: "Value",
            control: "number",
            options: vec![],
            value: v.as_i64().map(|n| n.to_string()).unwrap_or_default(),
            min,
            max,
            checked: false,
            placeholder: "",
        }],
        Kind::Choice(options) => vec![select(
            "value",
            "Value",
            choices_for(e.spec.key, options, v.as_str()),
        )],
        Kind::DefaultView => {
            let current = str_at(v, "project").unwrap_or("all");
            let mut projects = vec![Choice {
                value: "all".into(),
                label: "All projects".into(),
                selected: current == "all",
            }];
            projects.extend(all.iter().map(|p| Choice {
                value: p.key.clone(),
                label: p.display_name.clone(),
                selected: p.key == current,
            }));
            if current != "all" && !all.iter().any(|p| p.key == current) {
                projects.push(Choice {
                    value: current.to_string(),
                    label: format!("{current} (no such project now)"),
                    selected: true,
                });
            }
            vec![
                select("page", "Page", choices(PAGES, str_at(v, "page"))),
                select("layout", "Layout", choices(LAYOUTS, str_at(v, "layout"))),
                select("project", "Project", projects),
            ]
        }
        Kind::UsageDisplay => vec![
            select("show", "Show", choices(USAGE_SHOW, str_at(v, "show"))),
            select(
                "currency",
                "Currency",
                choices(CURRENCIES, str_at(v, "currency")),
            ),
        ],
        Kind::QuietHours => vec![
            Field {
                name: "ranges",
                label: "Ranges (local time)",
                control: "text",
                options: vec![],
                value: ranges_text(v),
                min: 0,
                max: 0,
                checked: false,
                placeholder: "22:00-07:00, 12:00-13:00",
            },
            Field {
                name: "human_mail_only",
                label: "Still wake agents for your own mail",
                control: "check",
                options: vec![],
                value: "on".into(),
                min: 0,
                max: 0,
                checked: v.get("human_mail_only").and_then(Value::as_bool) == Some(true),
                placeholder: "",
            },
        ],
        Kind::Logins => vec![Field {
            name: "value",
            label: if e.spec.key == "review.check_apps" {
                "GitHub App slugs or logins (comma-separated)"
            } else {
                "GitHub logins (comma-separated)"
            },
            control: "text",
            options: vec![],
            value: logins_text(v),
            min: 0,
            max: 0,
            checked: false,
            placeholder: "octocat, my-review-bot",
        }],
    }
}

fn row(e: &EffectiveSetting, scope: SettingScope, all: &[Project]) -> SettingRow {
    let on_project = matches!(scope, SettingScope::Project(_));
    let editable = !on_project || e.spec.per_project;
    let source = match (e.source, on_project) {
        (_, true) if !e.spec.per_project => "Set in your defaults only".to_string(),
        (Source::Project, _) => "Overridden for this project".to_string(),
        (Source::User, true) => "Inherited from your defaults".to_string(),
        (Source::User, false) => "Your default".to_string(),
        (Source::Default, true) => "Inherited: built-in default".to_string(),
        (Source::Default, false) => "Built-in default".to_string(),
    };
    let overridden = editable
        && match scope {
            SettingScope::User => e.user.is_some(),
            SettingScope::Project(_) => e.project.is_some(),
        };
    SettingRow {
        key: e.spec.key,
        label: e.spec.label,
        help: e.spec.help,
        later: !e.spec.enforced,
        value: value_text(e, all),
        source,
        source_kind: e.source.as_str(),
        overridden,
        reset_label: if on_project {
            "Reset to inherit"
        } else {
            "Reset to built-in default"
        },
        editable,
        fields: if editable { fields(e, all) } else { vec![] },
    }
}

// ---------------------------------------------------------------- writes

fn back(scope: SettingScope, key: &str) -> String {
    let anchor = format!("#setting-{key}");
    match scope {
        SettingScope::User => format!("/ui/settings{anchor}"),
        SettingScope::Project(p) => format!("/ui/settings?scope={p}{anchor}"),
    }
}

fn write_error(e: SettingsError) -> UiError {
    match e {
        SettingsError::Invalid(e) => UiError::Invalid(format!("Not saved: {e}.")),
        SettingsError::Store(StoreError::NotFound(_)) => UiError::NotFound("No such project."),
        SettingsError::Store(e) => e.into(),
    }
}

/// The form's value for `kind` as the JSON the registry validates.
fn form_value(kind: Kind, form: &HashMap<String, String>) -> UiResult<Value> {
    let get = |name: &str| form.get(name).map(|s| s.trim()).unwrap_or_default();
    Ok(match kind {
        Kind::Bool => match get("value") {
            "true" => json!(true),
            "false" => json!(false),
            _ => return Err(UiError::BadRequest("Choose on or off.")),
        },
        Kind::Int { .. } => match get("value").parse::<i64>() {
            Ok(n) => json!(n),
            Err(_) => return Err(UiError::Invalid("Not saved: enter a whole number.".into())),
        },
        Kind::Choice(_) => json!(get("value")),
        Kind::DefaultView => json!({
            "page": get("page"),
            "layout": get("layout"),
            "project": get("project"),
        }),
        Kind::UsageDisplay => json!({"show": get("show"), "currency": get("currency")}),
        Kind::QuietHours => {
            let mut ranges = vec![];
            for part in get("ranges")
                .split([',', ';', '\n'])
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                let parsed = part
                    .split_once(['-', '\u{2013}'])
                    .map(|(a, b)| (a.trim(), b.trim()))
                    .filter(|(a, b)| parse_clock(a).is_some() && parse_clock(b).is_some());
                let Some((start, end)) = parsed else {
                    return Err(UiError::Invalid(format!(
                        "Not saved: {part:?} is not a range like 22:00-07:00."
                    )));
                };
                ranges.push(json!({"start": start, "end": end}));
            }
            json!({"ranges": ranges, "human_mail_only": get("human_mail_only") == "on"})
        }
        Kind::Logins => json!(
            get("value")
                .split([',', ';', '\n', ' '])
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        ),
    })
}

/// `POST /ui/settings/set`: `scope`, `key` and the key's fields.
pub async fn set_setting(
    State(state): State<AppState>,
    Form(form): Form<HashMap<String, String>>,
) -> UiResult<Response> {
    let (scope, _) = scope_of(&state, form.get("scope").map(String::as_str)).await?;
    let key = form.get("key").map(String::as_str).unwrap_or_default();
    let spec = crate::settings::check_key(scope, key)
        .map_err(|e| write_error(SettingsError::Invalid(e)))?;
    let value = form_value(spec.kind, &form)?;
    let changed = settings::set(&*state.store, state.clock.now(), scope, spec.key, &value)
        .await
        .map_err(write_error)?;
    if changed {
        state
            .bus
            .emit(Event::settings_changed(scope, spec.key))
            .await;
    }
    Ok(Redirect::to(&back(scope, spec.key)).into_response())
}

/// `POST /ui/settings/reset`: clears `key` in `scope`, so it inherits again.
pub async fn reset_setting(
    State(state): State<AppState>,
    Form(form): Form<HashMap<String, String>>,
) -> UiResult<Response> {
    let (scope, _) = scope_of(&state, form.get("scope").map(String::as_str)).await?;
    let key = form.get("key").map(String::as_str).unwrap_or_default();
    let changed = settings::reset(&*state.store, state.clock.now(), scope, key)
        .await
        .map_err(write_error)?;
    if changed {
        state.bus.emit(Event::settings_changed(scope, key)).await;
    }
    Ok(Redirect::to(&back(scope, key)).into_response())
}
