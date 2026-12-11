//! The page shell: one layout (`templates/components/shell.html`) and one top bar
//! ([`TopBar`]) for every page. A page struct holds a [`Shell`] in a field named `shell`
//! and its template extends `components/shell.html`; the shell loads the session's CSRF
//! token, the notice, the pulse counts and the theme once, so no page assembles them by hand.

use askama::Template;

use crate::http::AppState;
use crate::store::StoreResult;
use crate::ui::SessionCtx;
use crate::ui::views::{Pulse, pulse_counts};

/// The top bar's sections, in their order there. `None` marks no tab current (sign-in).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    None,
    Overview,
    Board,
    Needs,
    History,
    Usage,
    Metrics,
    Engine,
    Inbox,
    Projects,
    Tokens,
    Settings,
}

/// One top-bar tab: where it goes and its label.
pub struct NavItem {
    pub nav: Nav,
    pub href: &'static str,
    pub label: &'static str,
}

/// The top bar's tabs. Phase 3 of the UI rework regroups them; until then, all eleven.
pub const NAV_ITEMS: [NavItem; 11] = [
    NavItem {
        nav: Nav::Overview,
        href: "/ui/",
        label: "Overview",
    },
    NavItem {
        nav: Nav::Board,
        href: "/ui/board",
        label: "Board",
    },
    NavItem {
        nav: Nav::Needs,
        href: "/ui/needs",
        label: "Needs you",
    },
    NavItem {
        nav: Nav::History,
        href: "/ui/history",
        label: "History",
    },
    NavItem {
        nav: Nav::Usage,
        href: "/ui/usage",
        label: "Usage",
    },
    NavItem {
        nav: Nav::Metrics,
        href: "/ui/metrics",
        label: "Metrics",
    },
    NavItem {
        nav: Nav::Engine,
        href: "/ui/engine",
        label: "Engine",
    },
    NavItem {
        nav: Nav::Inbox,
        href: "/ui/inbox",
        label: "Inbox",
    },
    NavItem {
        nav: Nav::Projects,
        href: "/ui/projects",
        label: "Projects",
    },
    NavItem {
        nav: Nav::Tokens,
        href: "/ui/tokens",
        label: "Tokens",
    },
    NavItem {
        nav: Nav::Settings,
        href: "/ui/settings",
        label: "Settings",
    },
];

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
    /// A boosted navigation: render `<title>` and `<main id="main">` only, no top bar and
    /// no pulse (`crate::ui::transport`).
    pub(crate) partial: bool,
}

impl Shell {
    /// The signed-in shell, with the pulse counts loaded for the top bar.
    /// A boosted navigation skips the pulse: the bar it feeds is not re-rendered.
    pub async fn load(state: &AppState, session: &SessionCtx, nav: Nav) -> StoreResult<Self> {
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
            partial: true,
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

/// The dark top bar: brand, tabs, page filter, pulse, wake-ups switch and Log out.
#[derive(Template)]
#[template(path = "components/topbar.html")]
pub struct TopBar<'a> {
    shell: &'a Shell,
}

impl TopBar<'_> {
    fn items(&self) -> &'static [NavItem] {
        &NAV_ITEMS
    }

    fn current(&self, item: &NavItem) -> bool {
        item.nav == self.shell.nav
    }
}

// The bar is rendered by askama, which escapes every value in it.
impl askama::filters::HtmlSafe for TopBar<'_> {}
