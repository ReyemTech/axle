//! The page shell: one layout (`templates/components/shell.html`) and one top bar
//! ([`TopBar`]) for every page. A page struct holds a [`Shell`] in a field named `shell`
//! and its template extends `components/shell.html`; the shell loads the session's CSRF
//! token, the notice, the pulse counts and the theme once, so no page assembles them by hand.

use askama::Template;

use crate::domain::ProjectId;
use crate::http::AppState;
use crate::ui::SessionCtx;
use crate::ui::components::{ConfirmDialog, ProjectScope};
use crate::ui::views::{Pulse, ScopeProject, pulse_counts};

/// The top bar's sections. `None` marks no item current (sign-in, the gallery).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    None,
    Home,
    Board,
    /// Tasks parked until the human presses Start.
    Backlog,
    Needs,
    /// Messages and finished tasks (Inbox and History merged).
    Activity,
    /// Conversations with agents.
    Chat,
    Usage,
    Metrics,
    Engine,
    Projects,
    /// Fleet nodes and runs.
    Fleet,
    Tokens,
    Settings,
    /// Approve a code (connect a machine, move grant).
    Connect,
}

/// Where a nav item sits: the primary row or a group of the More menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavGroup {
    Primary,
    Insights,
    Admin,
}

/// One nav item: where it goes, its label and its group.
pub struct NavItem {
    pub nav: Nav,
    pub href: &'static str,
    pub label: &'static str,
    pub group: NavGroup,
}

const fn item(nav: Nav, href: &'static str, label: &'static str, group: NavGroup) -> NavItem {
    NavItem {
        nav,
        href,
        label,
        group,
    }
}

/// Every destination (spec C.1): six primary items, then More's Insights and Admin.
/// Activity is Inbox and History merged (spec D.2); their old URLs redirect to it.
pub const NAV_ITEMS: [NavItem; 14] = [
    item(Nav::Home, "/ui/", "Home", NavGroup::Primary),
    item(Nav::Needs, "/ui/needs", "Needs you", NavGroup::Primary),
    item(Nav::Board, "/ui/board", "Board", NavGroup::Primary),
    item(Nav::Backlog, "/ui/backlog", "Backlog", NavGroup::Primary),
    item(Nav::Activity, "/ui/activity", "Activity", NavGroup::Primary),
    item(Nav::Chat, "/ui/chat", "Chat", NavGroup::Primary),
    item(Nav::Usage, "/ui/usage", "Usage", NavGroup::Insights),
    item(Nav::Metrics, "/ui/metrics", "Metrics", NavGroup::Insights),
    item(Nav::Engine, "/ui/engine", "Engine", NavGroup::Insights),
    item(Nav::Projects, "/ui/projects", "Projects", NavGroup::Admin),
    item(Nav::Fleet, "/ui/fleet", "Fleet", NavGroup::Admin),
    item(Nav::Tokens, "/ui/tokens", "Tokens", NavGroup::Admin),
    item(Nav::Settings, "/ui/settings", "Settings", NavGroup::Admin),
    item(
        Nav::Connect,
        "/ui/connect",
        "Approve a code",
        NavGroup::Admin,
    ),
];

/// The go-to shortcuts (spec C.5): `g` then this key opens the page. The keyboard help
/// dialog lists them, and app.js reads its links, so this table is the only place they are
/// defined.
pub const GO_KEYS: [(char, Nav); 12] = [
    ('h', Nav::Home),
    ('n', Nav::Needs),
    ('b', Nav::Board),
    ('l', Nav::Backlog),
    ('a', Nav::Activity),
    ('c', Nav::Chat),
    ('u', Nav::Usage),
    ('m', Nav::Metrics),
    ('e', Nav::Engine),
    ('p', Nav::Projects),
    ('t', Nav::Tokens),
    ('s', Nav::Settings),
];

/// One go-to shortcut: its key and where it goes.
pub struct GoKey {
    pub key: char,
    pub href: &'static str,
    pub label: &'static str,
}

/// The go-to shortcuts with their pages' links and labels, in [`GO_KEYS`] order.
pub fn go_keys() -> impl Iterator<Item = GoKey> {
    GO_KEYS.iter().filter_map(|(key, nav)| {
        NAV_ITEMS.iter().find(|i| i.nav == *nav).map(|i| GoKey {
            key: *key,
            href: i.href,
            label: i.label,
        })
    })
}

/// What every page's layout needs: signed in, the top bar and its counts; signed out, the
/// bare variant (sign-in, errors).
pub struct Shell {
    /// The session's CSRF token; `None` renders the bare variant without a top bar.
    pub(crate) csrf: Option<String>,
    /// Whether the bar offers Log out (not when the UI has no sign-in).
    pub(crate) logout: bool,
    /// A one-line notice above the page (after a session refresh).
    pub(crate) notice: Option<&'static str>,
    pub(crate) pulse: Option<Pulse>,
    pub(crate) nav: Nav,
    /// The remembered project scope, selected in the top bar's picker.
    pub(crate) scope: Option<ProjectId>,
    /// A boosted navigation: render `<title>` and `<main id="main">` only, no top bar and
    /// no pulse (`crate::ui::transport`).
    pub(crate) partial: bool,
}

impl Shell {
    /// The signed-in shell, with the pulse counts loaded for the top bar.
    /// A boosted navigation skips the pulse: the bar it feeds is not re-rendered.
    pub async fn load(
        state: &AppState,
        session: &SessionCtx,
        nav: Nav,
    ) -> crate::ui::views::UiResult<Self> {
        if session.partial {
            return Ok(Self::content_only(session, nav));
        }
        Ok(Self::with_pulse(session, nav, pulse_counts(state).await?))
    }

    /// The content-only shell of a boosted navigation (`session.partial`).
    pub fn content_only(session: &SessionCtx, nav: Nav) -> Self {
        Self {
            csrf: Some(session.csrf.clone()),
            logout: session.logout,
            notice: session.notice,
            pulse: None,
            nav,
            scope: session.scope,
            partial: true,
        }
    }

    /// The signed-in shell without the top bar's counts, for a page that must render when
    /// the database cannot be read (the server health page).
    pub fn without_pulse(session: &SessionCtx, nav: Nav) -> Self {
        Self {
            partial: session.partial,
            ..Self::content_only(session, nav)
        }
    }

    /// The signed-in shell for a page that computed the pulse itself (it loaded Needs you
    /// anyway, so the bar does not build it twice).
    pub fn with_pulse(session: &SessionCtx, nav: Nav, pulse: Pulse) -> Self {
        Self {
            csrf: Some(session.csrf.clone()),
            logout: session.logout,
            notice: session.notice,
            pulse: Some(pulse),
            nav,
            scope: session.scope,
            partial: session.partial,
        }
    }

    /// The bare shell: no top bar, no session (sign-in and error pages).
    pub fn bare() -> Self {
        Self {
            csrf: None,
            logout: false,
            notice: None,
            pulse: None,
            nav: Nav::None,
            scope: None,
            partial: false,
        }
    }

    /// The owner's theme for `<html data-theme>`, when the pulse carries it.
    pub fn theme(&self) -> Option<&'static str> {
        self.pulse.as_ref().map(|p| p.theme)
    }

    /// The current tab's link, which a boosted navigation marks current in the kept bar.
    pub fn nav_href(&self) -> &'static str {
        NAV_ITEMS
            .iter()
            .find(|i| i.nav == self.nav)
            .map_or("", |i| i.href)
    }

    /// The top bar, rendered by the layout.
    pub fn topbar(&self) -> TopBar<'_> {
        TopBar { shell: self }
    }
}

/// The dark top bar: brand, project scope, the four primary items and More, the palette,
/// the page filter, the pulse, the Wake-ups toggle (with a confirm) and, in More, Log out.
#[derive(Template)]
#[template(path = "components/topbar.html")]
pub struct TopBar<'a> {
    shell: &'a Shell,
}

impl TopBar<'_> {
    fn primary(&self) -> impl Iterator<Item = &'static NavItem> {
        NAV_ITEMS.iter().filter(|i| i.group == NavGroup::Primary)
    }

    fn insights(&self) -> impl Iterator<Item = &'static NavItem> {
        NAV_ITEMS.iter().filter(|i| i.group == NavGroup::Insights)
    }

    fn admin(&self) -> impl Iterator<Item = &'static NavItem> {
        NAV_ITEMS.iter().filter(|i| i.group == NavGroup::Admin)
    }

    fn go_keys(&self) -> impl Iterator<Item = GoKey> {
        go_keys()
    }

    fn current(&self, item: &NavItem) -> bool {
        item.nav == self.shell.nav
    }

    /// The current page's label when it sits under More, so the closed menu still says
    /// where you are ("More: Settings").
    fn more_current(&self) -> Option<&'static str> {
        NAV_ITEMS
            .iter()
            .find(|i| i.nav == self.shell.nav && i.group != NavGroup::Primary)
            .map(|i| i.label)
    }

    /// The project scope picker: the five most active projects first, then the rest.
    pub(crate) fn project_scope(&self) -> ProjectScope {
        let projects: &[ScopeProject] = self.shell.pulse.as_ref().map_or(&[], |p| &p.projects);
        let recent: Vec<ProjectId> = self
            .shell
            .pulse
            .as_ref()
            .map_or(&[][..], |p| p.quick_projects.as_slice())
            .iter()
            .map(|p| p.id)
            .collect();
        // Hidden and no-longer-visible projects stay out, unless one is the current scope.
        let all = projects
            .iter()
            .filter(|p| p.listed || self.shell.scope == Some(p.id))
            .map(|p| (p.id, Some(p.key.clone()), p.name.clone()));
        ProjectScope::new(
            self.shell.csrf.as_deref().unwrap_or_default(),
            self.shell.scope,
            &recent,
            all,
        )
    }

    /// Pause or resume, behind a confirm that names the consequence.
    fn wake_dialog(&self, paused: &bool, token: &str) -> ConfirmDialog {
        let dialog = if *paused {
            ConfirmDialog::new(
                "wake-toggle",
                "Wake-ups: paused",
                "Resume wake-ups?",
                "Agents are woken again for new work, and queued wake-ups are placed now.",
                "/ui/settings/wake-pause",
                "Resume wake-ups",
                token,
            )
        } else {
            ConfirmDialog::new(
                "wake-toggle",
                "Wake-ups: on",
                "Pause wake-ups?",
                "No agent is woken for new work until you resume. Work already running goes on.",
                "/ui/settings/wake-pause",
                "Pause wake-ups",
                token,
            )
            .field("pause", "on")
        };
        dialog.reload()
    }
}

// The bar is rendered by askama, which escapes every value in it.
impl askama::filters::HtmlSafe for TopBar<'_> {}
