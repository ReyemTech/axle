//! Navigation (UI rework phase 3, spec §C): the remembered project scope behind the top
//! bar's picker, and the ⌘K palette's search (`/ui/search`).
//!
//! **Scope.** `POST /ui/scope` (CSRF like every POST) remembers a project in the
//! `<session cookie>_scope` cookie, or forgets it for All projects (`""`). A page that
//! filters by project reads [`scoped_project`]: its own `?project=` wins (blank is All
//! projects), else the remembered scope, if that project still exists.
//!
//! **Palette.** `GET /ui/search/results?q=` answers the palette with grouped results
//! (pages, projects, a task by its short id); `GET /ui/search` is the same as a page, the
//! no-script fallback of the bar's "Search or jump" link. Every value is escaped by askama.

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use crate::domain::{Project, ProjectId, short_id};
use crate::http::AppState;
use crate::store::StoreResult;
use crate::ui::SessionCtx;
use crate::ui::components::{NAV_ITEMS, Nav, NavGroup, Shell};
use crate::ui::views::{UiError, UiResult, html};

/// How long the remembered scope lasts: a year (it is a preference, not a credential).
const SCOPE_MAX_AGE: i64 = 365 * 24 * 60 * 60;
/// At most this many projects in one palette answer.
const PROJECT_LIMIT: usize = 8;
/// Settings the palette lists at most for one query.
const SETTING_LIMIT: usize = 8;

/// The project a page filters by, as its `?project=` value: `url` when the page's URL
/// names one (blank: All projects), else the remembered scope while that project exists.
pub async fn scoped_project(
    state: &AppState,
    session: &SessionCtx,
    url: Option<String>,
) -> StoreResult<Option<String>> {
    if url.is_some() {
        return Ok(url);
    }
    let Some(id) = session.scope else {
        return Ok(None);
    };
    Ok(state.store.get_project(id).await?.map(|p| p.id.to_string()))
}

/// Whether a page's `?project=` chose All projects explicitly (present and blank), which
/// its own links must keep so the remembered scope does not return on the next click.
pub fn explicit_all(url: Option<&str>) -> bool {
    url.is_some_and(|p| p.trim().is_empty())
}

#[derive(Deserialize)]
pub struct ScopeForm {
    /// A project id, or blank for All projects.
    #[serde(default)]
    project: String,
}

/// `GET /ui/scope/controls`: the top bar's scope control alone (the project picker) for this
/// viewer: their CSRF token and remembered scope, which stays
/// selected. The controls re-fetch it on the live stream's `scope` event
/// (`ProjectsChanged`), so an imported, hidden or no-longer-visible project shows or goes
/// without a reload. It reads the shared top-bar snapshot, like the bar itself.
pub async fn scope_controls(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> UiResult<Response> {
    let pulse = crate::ui::views::pulse_counts(&state).await?;
    let shell = Shell::with_pulse(&session, Nav::None, pulse);
    html(&shell.topbar().project_scope())
}

/// `POST /ui/scope`: remembers the chosen project (or All projects) and returns to the page
/// it was chosen on. When that page's URL names a project, it now names the chosen one.
pub async fn set_scope(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<ScopeForm>,
) -> UiResult<Response> {
    let chosen = match form.project.trim() {
        "" => None,
        raw => {
            let id: ProjectId = raw
                .parse()
                .map_err(|_| UiError::NotFound("No such project."))?;
            let project = state
                .store
                .get_project(id)
                .await?
                .ok_or(UiError::NotFound("No such project."))?;
            Some(project.id)
        }
    };
    let cookie = match chosen {
        Some(id) => super::ui_cookie(
            &state,
            &state.ui.scope_cookie,
            &id.to_string(),
            SCOPE_MAX_AGE,
        ),
        None => super::ui_cookie(&state, &state.ui.scope_cookie, "", 0),
    };
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    // From the search page (the palette without script) there is no page to return to:
    // go Home, now in the chosen scope.
    let back = super::same_origin_back(&headers, host)
        .filter(|to| !to.starts_with("/ui/search"))
        .map(|to| with_project(&to, chosen))
        .unwrap_or_else(|| "/ui/".to_string());
    let mut res = Redirect::to(&back).into_response();
    res.headers_mut().append(header::SET_COOKIE, cookie);
    Ok(res)
}

/// Pagination cursors (History's `after`, the feeds' `before`): an id from the old scope,
/// so a new scope starts again from its first page.
const CURSOR_PARAMS: [&str; 2] = ["after", "before"];

/// `target` (a path and query) with its `project=` parameter, if any, set to `chosen`
/// (dropped for All projects) and its pagination cursor dropped; a URL without one is
/// returned as is.
fn with_project(target: &str, chosen: Option<ProjectId>) -> String {
    let (without_fragment, fragment) = target
        .split_once('#')
        .map_or((target, None), |(url, fragment)| (url, Some(fragment)));
    let (path, query) = without_fragment
        .split_once('?')
        .unwrap_or((without_fragment, ""));

    // Settings and Agent context use an explicit `scope` query parameter to override
    // the remembered top-bar scope. Keep that parameter aligned with the newly chosen
    // scope so the page and its forms follow the switch. Preserve the current row anchor
    // and any other query parameters (for example, the Settings search).
    if matches!(path, "/ui/settings" | "/ui/settings/context")
        && query
            .split('&')
            .any(|kv| kv.split('=').next() == Some("scope"))
    {
        let mut kept: Vec<String> = query
            .split('&')
            .filter(|kv| !kv.is_empty() && kv.split('=').next() != Some("scope"))
            .map(str::to_string)
            .collect();
        kept.push(format!(
            "scope={}",
            chosen.map_or_else(|| "user".to_string(), |id| id.to_string())
        ));
        let mut updated = format!("{path}?{}", kept.join("&"));
        if let Some(fragment) = fragment {
            updated.push('#');
            updated.push_str(fragment);
        }
        return updated;
    }

    if !query
        .split('&')
        .any(|kv| kv.split('=').next() == Some("project"))
    {
        return target.to_string();
    }
    let mut kept: Vec<String> = query
        .split('&')
        .filter(|kv| {
            let key = kv.split('=').next().unwrap_or_default();
            !kv.is_empty() && key != "project" && !CURSOR_PARAMS.contains(&key)
        })
        .map(str::to_string)
        .collect();
    if let Some(id) = chosen {
        kept.push(format!("project={id}"));
    }
    if kept.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", kept.join("&"))
    }
}

// ---------------------------------------------------------------- palette

#[derive(Deserialize, Default)]
pub struct SearchQuery {
    #[serde(default)]
    q: String,
}

/// One page the palette offers.
pub struct PageHit {
    href: &'static str,
    label: &'static str,
    /// "Insights" or "Admin" for an item under More.
    group: Option<&'static str>,
}

/// One project the palette offers: choosing it sets the scope.
pub struct ProjectHit {
    /// The project id; blank for All projects.
    id: String,
    name: String,
    key: Option<String>,
    current: bool,
}

/// One setting the palette offers: it opens the Settings row.
pub struct SettingHit {
    href: String,
    key: &'static str,
    label: &'static str,
}

/// The task a short id names.
pub struct TaskHit {
    href: String,
    short: String,
    title: String,
    project: String,
}

/// The palette's grouped answer.
#[derive(Template)]
#[template(path = "_palette_results.html")]
pub struct PaletteResults {
    q: String,
    pages: Vec<PageHit>,
    projects: Vec<ProjectHit>,
    tasks: Vec<TaskHit>,
    settings: Vec<SettingHit>,
    /// The query looked like a short id that names no task in scope.
    task_missing: bool,
    token: String,
}

impl PaletteResults {
    fn is_empty(&self) -> bool {
        self.pages.is_empty()
            && self.projects.is_empty()
            && self.tasks.is_empty()
            && self.settings.is_empty()
    }
}

impl askama::filters::HtmlSafe for PaletteResults {}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchPage {
    shell: Shell,
    results: PaletteResults,
}

/// `GET /ui/search/results?q=`: the palette's results.
pub async fn search_results(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<SearchQuery>,
) -> UiResult<Response> {
    html(&search(&state, &session, &q.q).await?)
}

/// `GET /ui/search?q=`: the palette as a page (the no-script fallback).
pub async fn search_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<SearchQuery>,
) -> UiResult<Response> {
    let results = search(&state, &session, &q.q).await?;
    html(&SearchPage {
        shell: Shell::load(&state, &session, Nav::None).await?,
        results,
    })
}

/// The 8 hex digits of a short id (`axl-1a2b3c4d`, or the bare digits), lowercased.
fn short_digits(q: &str) -> Option<String> {
    let lower = q.trim().to_ascii_lowercase();
    let digits = lower.strip_prefix("axl-").unwrap_or(&lower);
    (digits.len() == 8 && digits.bytes().all(|b| b.is_ascii_hexdigit())).then(|| digits.into())
}

/// Pages, projects and (for a short id) the task, matching `raw`. A task is looked up only
/// in the remembered scope's project when one is set, else in every project.
async fn search(state: &AppState, session: &SessionCtx, raw: &str) -> UiResult<PaletteResults> {
    let q = raw.trim().to_lowercase();
    let pages = NAV_ITEMS
        .iter()
        .filter(|i| q.is_empty() || i.label.to_lowercase().contains(&q))
        .map(|i| PageHit {
            href: i.href,
            label: i.label,
            group: match i.group {
                NavGroup::Primary => None,
                NavGroup::Insights => Some("Insights"),
                NavGroup::Admin => Some("Admin"),
            },
        })
        .collect();
    let mut all: Vec<Project> = state.store.list_projects().await?;
    all.sort_by(|a, b| {
        a.display_name
            .cmp(&b.display_name)
            .then_with(|| a.key.cmp(&b.key))
    });
    let scope = session.scope.filter(|id| all.iter().any(|p| p.id == *id));
    let mut projects = Vec::new();
    if q.is_empty() || "all projects".contains(&q) {
        projects.push(ProjectHit {
            id: String::new(),
            name: "All projects".into(),
            key: None,
            current: scope.is_none(),
        });
    }
    projects.extend(
        all.iter()
            // Hidden and no-longer-visible projects stay out, unless one is the scope.
            .filter(|p| p.listed() || scope == Some(p.id))
            .filter(|p| {
                q.is_empty()
                    || p.display_name.to_lowercase().contains(&q)
                    || p.key.to_lowercase().contains(&q)
            })
            .take(PROJECT_LIMIT)
            .map(|p| ProjectHit {
                id: p.id.to_string(),
                name: p.display_name.clone(),
                key: Some(p.key.clone()),
                current: scope == Some(p.id),
            }),
    );
    let mut tasks = Vec::new();
    let digits = short_digits(&q);
    if let Some(digits) = &digits {
        let short = format!("axl-{digits}");
        for p in all.iter().filter(|p| scope.is_none_or(|s| s == p.id)) {
            let Some(id) = state.store.task_by_short_id(p.id, &short).await? else {
                continue;
            };
            if let Some(t) = state.store.get_task(id).await? {
                tasks.push(TaskHit {
                    href: format!("/ui/tasks/{}", t.id),
                    short: short_id(t.id),
                    title: t.title,
                    project: p.display_name.clone(),
                });
            }
        }
    }
    // Settings by key (`work.max_parallel_builds`) or label, once something is typed.
    let settings = if q.is_empty() {
        Vec::new()
    } else {
        crate::settings::KEYS
            .iter()
            .filter(|k| k.key.contains(&q) || k.label.to_lowercase().contains(&q))
            .take(SETTING_LIMIT)
            .map(|k| SettingHit {
                href: format!("/ui/settings#setting-{}", k.key),
                key: k.key,
                label: k.label,
            })
            .collect()
    };
    Ok(PaletteResults {
        settings,
        task_missing: digits.is_some() && tasks.is_empty(),
        q: raw.trim().to_string(),
        pages,
        projects,
        tasks,
        token: session.csrf.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_digits_takes_the_prefix_or_bare_hex() {
        assert_eq!(short_digits("axl-1A2B3C4D").as_deref(), Some("1a2b3c4d"));
        assert_eq!(short_digits(" 1a2b3c4d ").as_deref(), Some("1a2b3c4d"));
        assert_eq!(short_digits("axl-1a2b"), None);
        assert_eq!(short_digits("board"), None);
    }

    #[test]
    fn with_project_replaces_only_a_named_project() {
        let id: ProjectId = "0190b5a0-0000-7000-8000-000000000001".parse().unwrap();
        assert_eq!(
            with_project("/ui/settings/context?scope=user", Some(id)),
            format!("/ui/settings/context?scope={id}")
        );
        assert_eq!(
            with_project("/ui/settings/context?scope=old#context-hook", None),
            "/ui/settings/context?scope=user#context-hook"
        );
        assert_eq!(with_project("/ui/board", Some(id)), "/ui/board");
        assert_eq!(
            with_project("/ui/board?project=x&priority=high", Some(id)),
            format!("/ui/board?priority=high&project={id}")
        );
        assert_eq!(with_project("/ui/board?project=x", None), "/ui/board");
        assert_eq!(
            with_project("/ui/history?project=x&q=k&after=t1", Some(id)),
            format!("/ui/history?q=k&project={id}")
        );
        assert_eq!(
            with_project("/ui/inbox?before=m1&project=x", None),
            "/ui/inbox"
        );
    }
}
