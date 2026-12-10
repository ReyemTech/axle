//! Projects (editable display names) and tokens (last use, revoke), spec §12 / §7.

use askama::Template;
use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use super::SessionCtx;
use super::connect::{self, ConnectPanel, PendingRow};
use super::task_page::Stamp;
use super::views::{Pulse, UiError, UiResult, html, line_colours, pulse_counts};
use crate::domain::{DISPLAY_NAME_MAX, DeliveryStage, ScopeInfo};
use crate::http::AppState;

/// `https://host/path` for a project key shaped `host[:port]/seg/seg…`, else `None`.
/// Keys are agent-supplied, so this is the security boundary for the link: a strict
/// allow-list of host and path characters, no scheme, userinfo, query, fragment or `..`.
pub fn repo_url(key: &str) -> Option<String> {
    // Local projects (`local/<host>/<folder>`) have no repository to link to.
    if key.starts_with(crate::service::identity::LOCAL_PREFIX) {
        return None;
    }
    let (host, path) = key.split_once('/')?;
    let (name, port) = match host.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    let label_ok = |l: &str| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !name.contains('.') || !name.split('.').all(label_ok) {
        return None;
    }
    if let Some(p) = port
        && (p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let seg_ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
    };
    if !path.split('/').all(seg_ok) {
        return None;
    }
    Some(format!("https://{key}"))
}

pub struct ProjectRow {
    pub id: String,
    pub name: String,
    pub key: String,
    /// The repository page for `key`, when the key is a plain `host/path`.
    pub repo_url: Option<String>,
    /// The project's line colour (see `views::line_colours`).
    pub line: u8,
    pub created: Stamp,
    /// The four delivery stages with whether each is ticked.
    pub stages: Vec<StageBox>,
    /// Peers' work requests start here without asking the human
    /// (`work.auto_start_peer_requests`, set on the Settings page).
    pub auto_start: bool,
    /// The machine of a local project (a folder without a git remote).
    pub local_host: Option<String>,
    /// The git key this local project's folder now has, waiting to be adopted.
    pub adopt_key: Option<String>,
    /// Whether a project with `adopt_key` exists already (adopting merges into it).
    pub adopt_exists: bool,
    /// "GitHub: ok, checked 40s ago" or the failure, for a project using the GitHub source.
    pub health: Option<String>,
    /// Why Axle cannot request review rounds on the project's PRs (no merge token).
    pub no_writes: Option<&'static str>,
    /// Sources, required environment, webhook and signal log.
    pub signals: super::signals::SignalPanel,
    /// The autonomy panel.
    pub autonomy: AutonomyView,
}

/// The Projects page's autonomy panel for one project.
pub struct AutonomyView {
    /// "Autonomy · pick up · running" (or "Autonomy · off"); when held, the summary is
    /// "Autonomy · " followed by the `held` chip.
    pub summary: String,
    /// "held: Claude week 81%" when the project is held.
    pub held: Option<String>,
    pub mode_label: &'static str,
    /// Autonomy is on (the kill switch shows).
    pub on: bool,
    /// One line per account: "Claude (mbp) 5h: 62% · week: 81% (resets Tue 09:00) — holding",
    /// with whether it holds.
    pub accounts: Vec<(String, bool)>,
    /// A subscription session has no limit reading: suggest the statusline wrapper.
    pub install_hint: bool,
    /// "API budget: $4.10 of $20.00 used today, $15.90 left", with API-key sessions only.
    pub api_budget_line: Option<String>,
    pub holds: Vec<String>,
    pub nudging: Vec<NudgeRow>,
    pub not_offered: Vec<NotOfferedRow>,
    pub recent: Vec<RecentWake>,
}

pub struct NudgeRow {
    pub id: String,
    pub short_id: String,
    pub title: String,
    pub nudge: u32,
    pub of: u32,
    pub next: Option<Stamp>,
}

pub struct NotOfferedRow {
    pub id: String,
    pub short_id: String,
    pub title: String,
    pub why: String,
}

pub struct RecentWake {
    pub id: String,
    pub title: String,
    /// `resume`, `pick up` or `chain`.
    pub kind: &'static str,
    /// Why, in words.
    pub why: &'static str,
    pub at: Stamp,
}

/// How many autonomous wakes the panel lists.
const RECENT_WAKES: u32 = 5;

impl AutonomyView {
    pub async fn of(state: &AppState, project: crate::domain::ProjectId) -> UiResult<Self> {
        use crate::domain::{WakeTrigger, short_id};
        use crate::service::autonomy::summary::{self, State};
        let now = state.clock.now();
        let s = state.autonomy.status(project).await?;
        let mode_label = summary::mode_label(s.mode);
        let held = s.held_short().map(|r| format!("held: {r}"));
        let summary = match s.state() {
            State::Off => "Autonomy · off".to_string(),
            State::Running => format!("Autonomy · {mode_label} · running"),
            State::Held => "Autonomy · ".to_string(),
        };
        let recent = state
            .autonomy
            .recent_wakes(project, RECENT_WAKES)
            .await?
            .into_iter()
            .map(|(a, t)| {
                let (kind, why) = match a.trigger {
                    WakeTrigger::AutonomyPickup => ("pick up", "the oldest open task"),
                    WakeTrigger::AutonomyChain => ("chain", "next after a finished task"),
                    _ => ("resume", "the agent was idle holding it"),
                };
                RecentWake {
                    id: t.id.to_string(),
                    title: t.title,
                    kind,
                    why,
                    at: Stamp::new(now, a.at),
                }
            })
            .collect();
        Ok(Self {
            summary,
            held,
            mode_label,
            on: s.mode != crate::service::autonomy::Mode::Off,
            accounts: s
                .accounts
                .iter()
                .map(|a| (a.line.clone(), a.verdict.holds()))
                .collect(),
            install_hint: s.needs_readings(),
            api_budget_line: s
                .has_api_sessions()
                .then(|| summary::budget_line(&s.api_budget)),
            holds: s.hold_sentences(),
            nudging: s
                .nudging
                .iter()
                .map(|n| NudgeRow {
                    id: n.task.id.to_string(),
                    short_id: short_id(n.task.id),
                    title: n.task.title.clone(),
                    nudge: n.nudge,
                    of: n.of,
                    next: n.next_at.map(|t| Stamp::new(now, t)),
                })
                .collect(),
            not_offered: s
                .not_offered
                .iter()
                .map(|(t, why)| NotOfferedRow {
                    id: t.id.to_string(),
                    short_id: short_id(t.id),
                    title: t.title.clone(),
                    why: why.clone(),
                })
                .collect(),
            recent,
        })
    }
}

pub struct StageBox {
    pub value: String,
    pub label: &'static str,
    pub on: bool,
}

#[derive(Template)]
#[template(path = "projects.html")]
struct ProjectsPage {
    csrf: Option<String>,
    logout: bool,
    /// A one-line notice above the page (after a session refresh).
    notice: Option<&'static str>,
    /// The top bar's counts (`None` when signed out).
    pulse: Option<Pulse>,
    nav: &'static str,
    projects: Vec<ProjectRow>,
    max: usize,
    /// "token expires 2026-12-31" and whether that is within 7 days.
    token_expiry: Option<(String, bool)>,
    /// The "GitHub webhooks" block; `None` when the server has no GitHub credential and has
    /// seen no webhook.
    webhooks: Option<WebhookBlock>,
}

/// One source's line in the "GitHub webhooks" block.
pub struct WebhookSourceRow {
    /// "Installation 77", "Repository webhook: web", "App (no installation)", "Unverified".
    pub label: String,
    /// "last delivery 3m ago (pull_request)", or "no verified delivery".
    pub last: String,
    /// "12 accepted · 1 bad signature", only the outcomes that happened.
    pub counts: String,
}

/// The "GitHub webhooks" block on Projects: health words, the reconcile interval it causes,
/// and one row per source over the last day.
pub struct WebhookBlock {
    pub healthy: bool,
    /// "healthy" or "not healthy: …".
    pub state: String,
    /// "Reconcile every 10 min" (with the reason when it is the faster one).
    pub reconcile: String,
    pub rows: Vec<WebhookSourceRow>,
}

/// "10 min", "90 s".
fn interval_words(d: std::time::Duration) -> String {
    let s = d.as_secs();
    if s >= 60 && s.is_multiple_of(60) {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

fn count_words(c: &crate::service::forge_webhooks::OutcomeCounts) -> String {
    let parts: Vec<String> = [
        (c.accepted, "accepted"),
        (c.ignored, "ignored"),
        (c.duplicate, "duplicate"),
        (c.unbound, "unbound"),
        (c.bad_signature, "bad signature"),
        (c.parse, "unreadable"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, w)| format!("{n} {w}"))
    .collect();
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join(" · ")
    }
}

/// The block for `state`'s scope at `now`, over the last day; `None` without a GitHub
/// credential resolver and without any webhook row.
async fn webhook_block(
    state: &AppState,
    projects: &[crate::domain::Project],
    now: time::OffsetDateTime,
) -> UiResult<Option<WebhookBlock>> {
    use crate::service::forge_webhooks::{
        OutcomeCounts, WEBHOOK_HEALTHY_WINDOW, reconcile_interval, summarize,
    };
    let rows = state
        .store
        .webhook_health(
            "github",
            crate::store::webhook_day(now - WEBHOOK_HEALTHY_WINDOW),
        )
        .await?;
    if state.credentials.is_none() && rows.is_empty() {
        return Ok(None);
    }
    let summary = summarize(&rows, now);
    let mut sources: Vec<String> = rows.iter().map(|r| r.source.clone()).collect();
    sources.sort();
    sources.dedup();
    let label = |source: &str| -> String {
        if source.is_empty() {
            return "Unverified requests".to_string();
        }
        if source == "app" {
            return "App (no installation)".to_string();
        }
        if let Some(id) = source.strip_prefix("hook:") {
            let name = projects
                .iter()
                .find(|p| p.id.to_string() == id)
                .map_or("a removed project", |p| p.display_name.as_str());
            return format!("Repository webhook: {name}");
        }
        format!("Installation {source}")
    };
    let rows = sources
        .iter()
        .map(|source| {
            let mine: Vec<_> = rows
                .iter()
                .filter(|r| &r.source == source)
                .cloned()
                .collect();
            let s = summarize(&mine, now);
            let mut counts = OutcomeCounts::default();
            for r in &mine {
                counts.add(r);
            }
            WebhookSourceRow {
                label: label(source),
                last: match (s.last_ok_at, s.last_event) {
                    (Some(t), Some(e)) => {
                        format!("last delivery {} ({e})", super::views::ago(now, t))
                    }
                    (Some(t), None) => format!("last delivery {}", super::views::ago(now, t)),
                    (None, _) => "no verified delivery".to_string(),
                },
                counts: count_words(&counts),
            }
        })
        .collect();
    let state_words = if summary.healthy {
        "healthy".to_string()
    } else {
        match (summary.last_ok_at, summary.last_failure_reason.as_deref()) {
            (None, _) => "not healthy: no verified delivery in the last day".to_string(),
            (Some(ok), Some(reason)) if summary.last_failure_at.is_some_and(|f| f > ok) => {
                let words = if reason == "bad_signature" {
                    "the last request had a bad signature (check the webhook secret)"
                } else {
                    "the last request could not be read"
                };
                format!("not healthy: {words}")
            }
            (Some(_), _) => "not healthy: no verified delivery in the last day".to_string(),
        }
    };
    let configured = state.config.engine_reconcile;
    let every = reconcile_interval(configured, state.config.github.poll, summary.healthy);
    let reconcile = if every < configured {
        format!(
            "Reconcile every {} while webhooks are not healthy ({} once they are)",
            interval_words(every),
            interval_words(configured)
        )
    } else {
        format!("Reconcile every {}", interval_words(every))
    };
    Ok(Some(WebhookBlock {
        healthy: summary.healthy,
        state: state_words,
        reconcile,
        rows,
    }))
}

pub async fn projects(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> UiResult<Response> {
    render_projects(&state, &session, None).await
}

/// The Projects page; `fresh` is a webhook secret just created or rotated, shown on this
/// page only.
pub async fn render_projects(
    state: &AppState,
    session: &SessionCtx,
    fresh: Option<&super::signals::FreshSecret>,
) -> UiResult<Response> {
    let state = state.clone();
    let session = session.clone();
    let now = state.clock.now();
    let all = state.store.list_projects().await?;
    let lines = line_colours(&all);
    let keys: std::collections::HashSet<String> = all.iter().map(|p| p.key.clone()).collect();
    let webhooks = webhook_block(&state, &all, now).await?;
    let health = crate::ui::delivery::SourceHealth::of(&state).await?;
    let token_expiry = state
        .poller
        .as_ref()
        .and_then(|p| p.token_expires())
        .map(|t| {
            (
                format!("GitHub token expires {}", t.date()),
                t - now < time::Duration::days(7),
            )
        });
    let mut projects: Vec<ProjectRow> = Vec::with_capacity(all.len());
    for p in all {
        let settings = state
            .delivery
            .settings(&p)
            .await
            .map_err(|e| UiError::Internal(e.to_string()))?;
        let signals = super::signals::SignalPanel::of(&state, &p, &settings, fresh, now).await?;
        let enabled = settings.stages;
        projects.push(ProjectRow {
            id: p.id.to_string(),
            line: lines.get(&p.id).copied().unwrap_or(0),
            auto_start: crate::service::settings::effective(&*state.store, Some(p.id))
                .await?
                .auto_start_peer_requests(),
            name: p.display_name.clone(),
            repo_url: repo_url(&p.key),
            key: p.key.clone(),
            created: Stamp::new(now, p.created_at),
            health: health.line(p.id, now),
            no_writes: health.no_writes(p.id),
            signals,
            autonomy: AutonomyView::of(&state, p.id).await?,
            stages: DeliveryStage::ALL
                .iter()
                .map(|s| StageBox {
                    value: s.to_string(),
                    label: s.label(),
                    on: enabled.contains(s),
                })
                .collect(),
            adopt_exists: p.adopt_key.as_ref().is_some_and(|k| keys.contains(k)),
            local_host: p.local_host,
            adopt_key: p.adopt_key,
        });
    }
    projects.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.key.cmp(&b.key)));
    html(&ProjectsPage {
        logout: session.logout,
        notice: session.notice,
        csrf: Some(session.csrf),
        pulse: Some(pulse_counts(&state).await?),
        nav: "projects",
        projects,
        max: DISPLAY_NAME_MAX,
        token_expiry,
        webhooks,
    })
}

/// What the autonomy panel's fragment needs of its project row.
pub struct PanelRow {
    pub id: String,
    pub name: String,
    pub autonomy: AutonomyView,
}

#[derive(Template)]
#[template(path = "_autonomy_panel.html")]
struct AutonomyPanelFragment {
    p: PanelRow,
    token: String,
}

/// `GET /ui/projects/{id}/autonomy`: the autonomy panel's contents, which the open Projects
/// page re-fetches on every overview event and every 30 seconds (the `details` element and
/// whether it is open stay as they are).
pub async fn autonomy_panel(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> UiResult<Response> {
    let id: crate::domain::ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    let project = state
        .store
        .get_project(id)
        .await?
        .ok_or(UiError::NotFound("No such project."))?;
    html(&AutonomyPanelFragment {
        p: PanelRow {
            id: id.to_string(),
            name: project.display_name,
            autonomy: AutonomyView::of(&state, id).await?,
        },
        token: session.csrf,
    })
}

pub struct TokenRow {
    pub id: String,
    pub label: String,
    pub created: Stamp,
    pub last_used: Option<Stamp>,
    pub revoked: Option<Stamp>,
    /// The host names this token's sessions reported lately, newest first.
    pub hosts: Vec<HostCell>,
    /// One sentence per host another token reports too.
    pub clashes: Vec<String>,
    pub scopes: Vec<ScopeInfo>,
}

pub struct HostCell {
    pub name: String,
    pub seen: Stamp,
}

#[derive(Template)]
#[template(path = "tokens.html")]
struct TokensPage {
    csrf: Option<String>,
    logout: bool,
    /// A one-line notice above the page (after a session refresh).
    notice: Option<&'static str>,
    /// The top bar's counts (`None` when signed out).
    pulse: Option<Pulse>,
    nav: &'static str,
    tokens: Vec<TokenRow>,
    /// Enrollments waiting to be used or approved.
    pending: Vec<PendingRow>,
    connect: ConnectPanel,
}

pub async fn tokens(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
) -> UiResult<Response> {
    let panel = connect::idle_panel(&state, &headers);
    tokens_page(&state, session, panel, StatusCode::OK).await
}

/// The tokens page with `connect` as the Connect a machine panel (idle, rejected or issued).
pub(super) async fn tokens_page(
    state: &AppState,
    session: SessionCtx,
    connect: ConnectPanel,
    status: StatusCode,
) -> UiResult<Response> {
    let now = state.clock.now();
    let mut machines = state
        .hosts
        .machines()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let listed_tokens = state
        .auth
        .list()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let mut listed_scopes = state
        .auth
        .listed_scopes()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let mut tokens = Vec::with_capacity(listed_tokens.len());
    for t in listed_tokens {
        let scopes = if t.revoked_at.is_none() {
            listed_scopes.remove(&t.id).unwrap_or_default()
        } else {
            Vec::new()
        };
        let m = machines.remove(&t.id);
        let hosts = m
            .as_ref()
            .map(|m| {
                m.hosts
                    .iter()
                    .map(|(name, seen)| HostCell {
                        name: name.clone(),
                        seen: Stamp::new(now, *seen),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let clashes = m
            .map(|m| {
                m.clashes
                    .into_iter()
                    .map(|(host, others)| {
                        format!(
                            "Another token ({}) also reports the host {host}. Both machines \
                             are one agent there, sharing its inbox and claims: rename one \
                             of them.",
                            others.join(", ")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        tokens.push(TokenRow {
            id: t.id.to_string(),
            label: t.label,
            created: Stamp::new(now, t.created_at),
            last_used: t.last_used_at.map(|u| Stamp::new(now, u)),
            revoked: t.revoked_at.map(|r| Stamp::new(now, r)),
            hosts,
            clashes,
            scopes,
        });
    }
    // Live tokens first, newest first within each group.
    tokens.reverse();
    tokens.sort_by_key(|t| t.revoked.is_some());
    let mut res = html(&TokensPage {
        logout: session.logout,
        notice: session.notice,
        csrf: Some(session.csrf),
        pulse: Some(pulse_counts(state).await?),
        nav: "tokens",
        tokens,
        pending: connect::pending_rows(state).await?,
        connect,
    })?;
    *res.status_mut() = status;
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::repo_url;

    #[test]
    fn links_plain_hosts() {
        let u = |k| repo_url(k).unwrap();
        assert_eq!(u("github.com/acme/web"), "https://github.com/acme/web");
        assert_eq!(u("gitlab.com/a/b/c"), "https://gitlab.com/a/b/c");
        assert_eq!(
            u("git.example.org:8443/team/repo.name"),
            "https://git.example.org:8443/team/repo.name"
        );
    }

    #[test]
    fn rejects_everything_else() {
        for k in [
            "javascript:alert(1)",
            "github.com/a/../b",
            "github.com/a b",
            "local",
            "github.com",
            "github.com/a?x",
            "user@host:repo",
            "github.com/a/%2e%2e",
            "github.com/a//b",
            "github.com/a/",
            "github.com/a#x",
            "github.com/a\\b",
            "user@github.com/a",
            "localhost/a",
            "-x.com/a",
            "github.com:/a",
            "github.com:80a/a",
            "https://github.com/a",
            "local/mac/axl-saas",
            "local/build.example.com/web",
        ] {
            assert_eq!(repo_url(k), None, "{k}");
        }
    }
}
