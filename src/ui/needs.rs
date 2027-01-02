//! "Needs you" in the classic UI: the cards `service::needs` builds, rendered. On the board
//! and the overview it is one line counting each kind that opens into one compact row per
//! card (`_needs_you.html`); `/ui/needs` shows the full cards grouped by kind
//! (`needs.html`). Its length is the top bar's "N need you" count.

use super::components::{Nav, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;

use super::SessionCtx;
use super::views::{Labels, UiResult, html};
use crate::http::AppState;
pub use crate::service::needs::*;

impl NeedCard {
    /// For plan cards: the plan rendered from markdown (safe HTML), shown clipped.
    pub fn plan_html(&self) -> Option<String> {
        self.plan_body
            .as_ref()
            .map(|b| super::markdown::render(b, None))
    }
}

impl NeedCard {
    /// The priority chip's value and words (`high`, `high priority`); `None` for normal and
    /// for cards not about a task.
    pub fn priority_chip(&self) -> Option<(&'static str, &'static str)> {
        let p = self.priority?;
        Some((p.as_str(), p.label()?))
    }

    /// What Release does, for its confirm dialog, with a warning when the work is not pushed.
    pub fn release_consequence(&self) -> String {
        let base = "Its agent loses the claim and the task reopens, so another agent can claim it.";
        match &self.lost_work {
            Some(at) => format!("{base} {}", lost_work_warning(at)),
            None => base.to_string(),
        }
    }

    /// The priority chip's `data-chip` (`priority-high`).
    pub fn priority_kind(&self) -> String {
        self.priority_chip()
            .map(|(k, _)| format!("priority-{k}"))
            .unwrap_or_default()
    }
}

impl NeedCard {
    /// For a config change card: the change and its key.
    pub fn config_change(&self) -> Option<(&crate::service::config_rows::PendingRow, &str)> {
        match &self.config {
            Some(ConfigCard::Change(r, key)) => Some((r, key)),
            _ => None,
        }
    }

    /// For a config file refused card: the refusal.
    pub fn config_refused(&self) -> Option<&crate::service::config_rows::FileError> {
        match &self.config {
            Some(ConfigCard::Refused(e)) => Some(e),
            _ => None,
        }
    }

    /// For a plugin install card: its contents list.
    pub fn plugin_contents(&self) -> Option<&PluginContents> {
        match &self.config {
            Some(ConfigCard::Plugin(c)) => Some(c),
            _ => None,
        }
    }
}

#[derive(Template)]
#[template(path = "_needs_you.html")]
pub(super) struct NeedsFragment<'a> {
    pub(super) needs: &'a Needs,
}

impl<'a> NeedsFragment<'a> {
    /// The strip's summary as every tab receives it: counts only, the same for every viewer
    /// (the rows, with their forms and token, load per viewer when it opens).
    pub(super) fn summary(needs: &'a Needs) -> Self {
        Self { needs }
    }
}

/// The strip's rows, loaded when it opens.
#[derive(Template)]
#[template(path = "_needs_rows.html")]
struct NeedsRows {
    csrf: Option<String>,
    needs: Needs,
    back: String,
    /// Where a row's "See the steps" opens: the Needs you page.
    needs_href: String,
}

/// The page the strip is on, from htmx's `HX-Current-URL`: its forms send the human back
/// there (the overview or the board, the default). The board keeps the project scope its
/// URL chose, so the remembered scope does not replace it after an action.
fn strip_back(headers: &axum::http::HeaderMap) -> String {
    let url = headers
        .get("hx-current-url")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let path = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest.find('/').map_or("", |i| &rest[i..]));
    let path = path.split('#').next().unwrap_or_default();
    let (page, query) = path.split_once('?').unwrap_or((path, ""));
    if page == "/ui/" || page == "/ui" {
        return "/ui/".into();
    }
    let project = serde_urlencoded::from_str::<Vec<(String, String)>>(query)
        .unwrap_or_default()
        .into_iter()
        .find_map(|(k, v)| (k == "project").then_some(v));
    page_back("/ui/board", project.as_deref())
}

/// `page` with the project scope its URL chose (`None`: none; blank: All projects), as
/// the `back` its card forms send.
fn page_back(page: &str, project: Option<&str>) -> String {
    match project {
        None => page.into(),
        Some(p) => format!(
            "{page}?{}",
            serde_urlencoded::to_string([("project", p.trim())]).unwrap_or_default()
        ),
    }
}

/// `GET /ui/needs-you/rows`: the strip's rows, when it is first opened.
pub async fn needs_rows(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: axum::http::HeaderMap,
) -> UiResult<Response> {
    let mut labels = Labels::load(&*state.store).await?;
    let needs = Needs::load(&state.needs_ctx(), &mut labels).await?;
    html(&NeedsRows {
        csrf: Some(session.csrf),
        needs,
        back: strip_back(&headers),
        needs_href: NEEDS_PAGE.into(),
    })
}

/// The full page's cards, grouped by kind: `/ui/needs`, and its live re-fetch.
#[derive(Template)]
#[template(path = "_needs_full.html")]
struct NeedsFullFragment {
    csrf: Option<String>,
    needs: Needs,
    /// The page with its scope, which its card forms send as `back`.
    back: String,
    /// The project key the page is scoped to (blank: All projects chosen explicitly; `None`:
    /// no scope at all), kept on its re-fetch.
    scope: Option<String>,
}

#[derive(Template)]
#[template(path = "needs.html")]
struct NeedsPage {
    shell: Shell,
    needs: Needs,
    /// The page with its scope, which its card forms send as `back`.
    back: String,
    /// The project key the page is scoped to (blank: All projects chosen explicitly; `None`:
    /// no scope at all), kept on its re-fetch.
    scope: Option<String>,
    /// The page with the scope it shows, All projects included (`?project=`): what its live
    /// counters are counted in, whatever scope is remembered later.
    counters_page: String,
}

/// The full page's own path, which its forms send as `back` (with `?project=` when scoped).
pub(super) const NEEDS_PAGE: &str = "/ui/needs";

#[derive(serde::Deserialize, Default)]
pub struct NeedsQuery {
    #[serde(default)]
    pub back: Option<String>,
    /// The full page's project scope, as a key (blank: All projects).
    #[serde(default)]
    pub project: Option<String>,
}

/// The region on its own, for a re-fetch: the strip's summary (the default; its rows come
/// from `/ui/needs-you/rows`), or the grouped cards for the full page (`back=/ui/needs`).
pub async fn needs_fragment(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    axum::extract::Query(q): axum::extract::Query<NeedsQuery>,
) -> UiResult<Response> {
    let csrf = Some(session.csrf);
    match q.back.as_deref() {
        Some(NEEDS_PAGE) => {
            let mut labels = Labels::load(&*state.store).await?;
            let needs = Needs::load(&state.needs_ctx(), &mut labels).await?;
            let scope = q.project.map(|p| p.trim().to_string());
            let needs = match scope.as_deref() {
                Some(key) if !key.is_empty() => needs.in_project(key),
                _ => needs,
            };
            html(&NeedsFullFragment {
                csrf,
                needs,
                back: page_back(NEEDS_PAGE, scope.as_deref()),
                scope,
            })
        }
        // The strip: its summary only, from the shared counts; the rows load when it opens.
        _ => Ok(axum::response::IntoResponse::into_response((
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            super::transport::snapshot(&state).await?.strip.clone(),
        ))),
    }
}

#[derive(serde::Deserialize, Default)]
pub struct NeedsPageQuery {
    /// A project id or key; blank is All projects. Absent: the remembered scope.
    #[serde(default)]
    project: Option<String>,
}

/// `GET /ui/needs`: the React page (`ui/src/pages/needs/`) unless `?classic=1` or
/// `AXL_UI_REACT=off`; else everything waiting on the human as full cards (plan text, reply boxes,
/// every action), grouped by kind; in a project scope, that project's cards and those about
/// no project. The top bar's count stays every project's.
pub async fn needs_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    axum::extract::Query(q): axum::extract::Query<NeedsPageQuery>,
) -> UiResult<Response> {
    if let Some(react) = super::react::page(
        &state,
        &session,
        &headers,
        NEEDS_PAGE,
        raw.as_deref(),
        "Needs you",
    )
    .await
    {
        return react;
    }
    let project = super::nav::scoped_project(&state, &session, q.project).await?;
    // Scoped by the URL or the remembered project: the page's links and forms name it, so
    // an explicit `?project=` (blank too) is not replaced by the remembered one.
    let scoped = project.is_some();
    let scope = super::views::board_filter(
        &*state.store,
        &super::views::BoardQuery {
            project,
            expand: None,
            priority: None,
        },
    )
    .await?;
    let mut labels = Labels::load(&*state.store).await?;
    let mut needs = Needs::load(&state.needs_ctx(), &mut labels).await?;
    let shell = if session.partial {
        Shell::content_only(&session, Nav::Needs)
    } else {
        // The Chat tab's count from the shared snapshot when it is fresh, with no read of
        // its own; otherwise the live stream's first pulse fills it.
        let chat_unread = state
            .ui
            .pulse
            .fresh(&state)
            .map_or(0, |s| s.pulse.chat_unread);
        let pulse = super::views::pulse_with(&state, &mut labels, needs.len(), chat_unread).await?;
        Shell::with_pulse(&session, Nav::Needs, pulse)
    };
    let scope_key = scope.map(|p| p.key).unwrap_or_default();
    if !scope_key.is_empty() {
        needs = needs.in_project(&scope_key);
    }
    let counters_page = page_back(NEEDS_PAGE, Some(&scope_key));
    let scope = scoped.then_some(scope_key);
    html(&NeedsPage {
        shell,
        needs,
        back: page_back(NEEDS_PAGE, scope.as_deref()),
        scope,
        counters_page,
    })
}
