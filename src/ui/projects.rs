//! Projects (UI rework phase 5, spec §D.3): a list with each project's state on one row, and
//! a detail page per project, `/ui/projects/{id}`, with its Delivery, Webhook, Autonomy,
//! Wake-ups and Overrides sections. Short acts (Rename, Rotate and Delete the webhook, Turn
//! autonomy off) are `ConfirmDialog`s that state the consequence; each works without
//! script as a second, deliberate click. A local project whose folder found its git remote
//! shows the adopt notice ("Move tasks and history to it") on both pages. Any local project
//! also has "Move into another project…" on both pages: a dialog that picks one of the
//! scope's git projects to merge it into, for a clone whose folder never recorded its
//! remote (so it has no adopt notice).
//!
//! Old links to `/ui/projects#project-<id>` still land on the list's row, which links to the
//! detail page (and app.js follows such a link there at once).

use std::collections::HashMap;

use askama::Template;
use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde::Deserialize;

use super::SessionCtx;
use super::admin::{AutonomyPanel, AutonomyView, PanelRow, StageBox, repo_url};
use super::components::{ConfirmDialog, Nav, PickerOptions, Shell};
use super::signals::{FreshSecret, SignalPanel};
use super::task_page::Stamp;
use super::views::{Labels, UiError, UiResult, html};
use crate::domain::{DISPLAY_NAME_MAX, DeliveryStage, Project, ProjectId, TaskStatus};
use crate::http::AppState;

// ---------------------------------------------------------------- list

#[derive(Deserialize, Default)]
pub struct ProjectsQuery {
    /// Narrows the list to projects whose name or key contains it (the no-script search;
    /// with script the box filters as you type).
    #[serde(default)]
    pub q: Option<String>,
}

/// One project's row on the list.
pub struct ListRow {
    pub id: String,
    pub name: String,
    pub key: String,
    pub repo_url: Option<String>,
    pub line: u8,
    pub local_host: Option<String>,
    pub created: Stamp,
    /// `(aspect, word, count, board link)` per state.
    pub counts: Vec<(&'static str, &'static str, usize, String)>,
    /// "Stages: In PR · Merged · Released", or "Stages: off".
    pub stages: String,
    /// "Autonomy: pick up", "Autonomy held · quiet hours", "Autonomy: off".
    pub autonomy: String,
    pub autonomy_held: bool,
    /// "Delivery: ok", "Delivery: GitHub token rejected", "Delivery: no GitHub source".
    pub delivery: String,
    pub delivery_problem: bool,
    /// Why Axle cannot request review rounds on the project's PRs.
    pub no_writes: Option<&'static str>,
    /// "Auto-start: on" or "off" (`work.auto_start_peer_requests`).
    pub auto_start: bool,
    pub adopt_key: Option<String>,
    pub adopt_exists: bool,
    /// "Move into another project…", on a local project when the scope has a git project.
    pub move_into: Option<ConfirmDialog>,
    /// What the search box matches: name, key and machine, lowercased.
    pub search: String,
}

#[derive(Template)]
#[template(path = "projects.html")]
struct ProjectsPage {
    shell: Shell,
    projects: Vec<ListRow>,
    /// How many projects there are before the search.
    total: usize,
    q: String,
    webhooks: Option<super::admin::WebhookBlock>,
}

/// "Stages: In PR · Merged", or "Stages: off".
fn stages_text(stages: &[DeliveryStage]) -> String {
    if stages.is_empty() {
        return "Stages: off".into();
    }
    let words: Vec<&str> = stages.iter().map(|s| s.label()).collect();
    format!("Stages: {}", words.join(" · "))
}

/// `GET /ui/projects`: every project, whatever the scope (it is where projects are managed).
pub async fn projects(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(query): Query<ProjectsQuery>,
) -> UiResult<Response> {
    let now = state.clock.now();
    let mut labels = Labels::load(&*state.store).await?;
    let all: Vec<Project> = labels.projects.values().cloned().collect();
    let keys: std::collections::HashSet<&str> = all.iter().map(|p| p.key.as_str()).collect();
    let webhooks = super::admin::webhook_block(&state, &all, now).await?;
    let health = super::delivery::SourceHealth::of(&state).await?;
    let deliveries: HashMap<ProjectId, Vec<DeliveryStage>> = state
        .store
        .list_project_delivery()
        .await?
        .into_iter()
        .map(|d| (d.project_id, d.stages))
        .collect();
    let settings = crate::service::settings::all_effective(&*state.store).await?;
    let snap = super::transport::snapshot(&state).await?;
    let autonomy: HashMap<ProjectId, (String, bool)> = snap
        .pulse
        .autonomy
        .iter()
        .map(|(id, chip, held)| (*id, (chip.clone(), *held)))
        .collect();
    // Tasks by state, per project (the same reads Home's strip makes).
    let mut counts: HashMap<ProjectId, [usize; 5]> = HashMap::new();
    for (status, col) in [
        (TaskStatus::Open, 0),
        (TaskStatus::Planning, 1),
        (TaskStatus::Claimed, 1),
        (TaskStatus::Blocked, 2),
        (TaskStatus::Review, 3),
        (TaskStatus::Delivering, 4),
    ] {
        for t in labels.tasks_in(status).await? {
            counts.entry(t.project_id).or_default()[col] += 1;
        }
    }
    let q = query.q.unwrap_or_default().trim().to_string();
    let needle = q.to_lowercase();
    let total = all.len();
    let mut projects: Vec<ListRow> = Vec::with_capacity(all.len());
    for p in &all {
        let search = format!(
            "{} {} {}",
            p.display_name,
            p.key,
            p.local_host.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        if !needle.is_empty() && !search.contains(&needle) {
            continue;
        }
        let c = counts.get(&p.id).copied().unwrap_or_default();
        let board = |expand: Option<&str>| match expand {
            Some(e) => format!("/ui/board?project={}&expand={e}", p.id),
            None => format!("/ui/board?project={}", p.id),
        };
        let (autonomy, autonomy_held) = autonomy
            .get(&p.id)
            .cloned()
            .unwrap_or_else(|| ("Autonomy: off".into(), false));
        let (delivery, delivery_problem) = match health.problem(p.id) {
            Some(problem) => (format!("Delivery: {problem}"), true),
            None if health.uses_github(p.id) => ("Delivery: ok".into(), false),
            None => ("Delivery: no GitHub source".into(), false),
        };
        projects.push(ListRow {
            id: p.id.to_string(),
            name: p.display_name.clone(),
            key: p.key.clone(),
            repo_url: repo_url(&p.key),
            line: labels.project(p.id).line,
            local_host: p.local_host.clone(),
            created: Stamp::new(now, p.created_at),
            counts: vec![
                ("open", "open", c[0], board(Some("open"))),
                ("claimed", "claimed", c[1], board(Some("claimed"))),
                ("blocked", "blocked", c[2], board(Some("blocked"))),
                ("review", "review", c[3], board(Some("review"))),
                ("delivering", "shipping", c[4], board(None)),
            ],
            stages: stages_text(deliveries.get(&p.id).map_or(&[][..], Vec::as_slice)),
            autonomy,
            autonomy_held,
            delivery,
            delivery_problem,
            no_writes: if settings.get(Some(p.id)).review_request_as() == "none" {
                None
            } else {
                health.no_writes(p.id)
            },
            auto_start: settings.get(Some(p.id)).auto_start_peer_requests(),
            adopt_exists: p.adopt_key.as_deref().is_some_and(|k| keys.contains(k)),
            adopt_key: p.adopt_key.clone(),
            move_into: move_dialog(p, &all, &session.csrf),
            search,
        });
    }
    projects.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.key.cmp(&b.key)));
    html(&ProjectsPage {
        // The top bar's counts come from the same snapshot the autonomy words did.
        shell: if session.partial {
            Shell::content_only(&session, Nav::Projects)
        } else {
            Shell::with_pulse(&session, Nav::Projects, snap.pulse.clone())
        },
        projects,
        total,
        q,
        webhooks,
    })
}

// ---------------------------------------------------------------- move

/// "Move into another project…" for local project `p`: a dialog that picks one of `all`'s
/// git projects (live, not local; `all` is this scope's) and posts it to
/// `/ui/projects/{id}/move`. `None` for a git project, or when there is no git project to
/// move into.
pub fn move_dialog(p: &Project, all: &[Project], token: &str) -> Option<ConfirmDialog> {
    p.local_host.as_ref()?;
    let mut targets: Vec<&Project> = all
        .iter()
        .filter(|q| q.id != p.id && q.local_host.is_none() && !q.key.starts_with("merged/"))
        .collect();
    if targets.is_empty() {
        return None;
    }
    targets.sort_by(|a, b| {
        a.display_name
            .cmp(&b.display_name)
            .then_with(|| a.key.cmp(&b.key))
    });
    let options = targets.into_iter().fold(
        PickerOptions::new().option("", "Choose a project", true),
        |o, q| o.option(q.id, format!("{} ({})", q.display_name, q.key), false),
    );
    let id = p.id;
    Some(
        ConfirmDialog::new(
            format!("move-{id}"),
            "Move into another project…",
            format!("Move {} into another project", p.display_name),
            format!(
                "Its tasks, messages, history, agents and their sessions, settings and \
                 delivery move into the project you choose, which keeps its own name and \
                 key. {} ({}) is then removed; its key and folder lead to that project.",
                p.display_name, p.key
            ),
            format!("/ui/projects/{id}/move"),
            "Move project",
            token,
        )
        .choice("target", "Move into", options)
        .reload(),
    )
}

// ---------------------------------------------------------------- detail

/// A setting this project sets for itself.
pub struct OverrideRow {
    pub key: &'static str,
    pub label: &'static str,
    /// Its value here, in words.
    pub value: String,
}

/// The detail page's project.
pub struct Detail {
    pub id: String,
    pub name: String,
    pub key: String,
    pub repo_url: Option<String>,
    pub line: u8,
    pub local_host: Option<String>,
    pub created: Stamp,
    pub adopt_key: Option<String>,
    pub adopt_exists: bool,
    pub stages: Vec<StageBox>,
    pub signals: SignalPanel,
    /// "GitHub: ok, checked 40s ago" or the failure, for a project using the GitHub source.
    pub health: Option<String>,
    pub no_writes: Option<&'static str>,
    pub auto_start: bool,
}

#[derive(Template)]
#[template(path = "project_detail.html")]
struct ProjectDetailPage {
    shell: Shell,
    p: Detail,
    /// The live Autonomy section (its own fragment, re-fetched in place).
    autonomy: AutonomyPanel,
    overrides: Vec<OverrideRow>,
    /// This project's scope on the Settings page.
    settings_href: String,
    rename: ConfirmDialog,
    /// "Move into another project…" (a local project only).
    move_into: Option<ConfirmDialog>,
    rotate: Option<ConfirmDialog>,
    delete: Option<ConfirmDialog>,
    /// "GitHub token expires 2026-12-31" and whether that is within 7 days.
    token_expiry: Option<(String, bool)>,
}

async fn project_of(state: &AppState, id: &str) -> UiResult<Project> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    state
        .store
        .get_project(id)
        .await?
        .ok_or(UiError::NotFound("No such project."))
}

/// `GET /ui/projects/{id}`: one project's page.
pub async fn project_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    render_detail(&state, &session, &project, None).await
}

/// The detail page; `fresh` is a webhook secret just created or rotated, shown here once.
pub async fn render_detail(
    state: &AppState,
    session: &SessionCtx,
    p: &Project,
    fresh: Option<&FreshSecret>,
) -> UiResult<Response> {
    let now = state.clock.now();
    let all = state.store.list_projects().await?;
    let lines = super::views::line_colours(&all);
    let delivery = state
        .delivery
        .settings(p)
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let signals = SignalPanel::of(state, p, &delivery, fresh, now).await?;
    let health = super::delivery::SourceHealth::of(state).await?;
    let effective = crate::service::settings::effective(&*state.store, Some(p.id)).await?;
    let overrides = effective
        .entries
        .iter()
        .filter(|e| e.project.is_some())
        .map(|e| OverrideRow {
            key: e.spec.key,
            label: e.spec.label,
            value: super::settings::value_text(e, &all),
        })
        .collect();
    let token_expiry = state
        .engine_handle
        .as_ref()
        .and_then(|p| p.token_expires())
        .map(|t| {
            (
                format!("GitHub token expires {}", t.date()),
                t - now < time::Duration::days(7),
            )
        });
    let token = session.csrf.clone();
    let id = p.id.to_string();
    let rename = ConfirmDialog::new(
        format!("rename-{id}"),
        "Rename…",
        format!("Rename {}", p.display_name),
        format!(
            "People and agents see the new name everywhere. The key ({}) stays as it is.",
            p.key
        ),
        format!("/ui/projects/{id}/rename"),
        "Rename",
        &token,
    )
    .field("back", format!("/ui/projects/{id}"))
    .input(
        "display_name",
        "Display name",
        &p.display_name,
        DISPLAY_NAME_MAX,
    );
    let move_into = move_dialog(p, &all, &token);
    let has_hook = signals.webhook.enabled && signals.webhook.status.is_some();
    let rotate = has_hook.then(|| {
        ConfirmDialog::new(
            format!("rotate-{id}"),
            "Rotate secret…",
            "Rotate the webhook secret",
            "A new secret replaces the old one at once: reports signed with the old secret \
             are refused until AXL_DELIVERY_SECRET is updated where axl report runs. The URL \
             stays the same.",
            format!("/ui/projects/{id}/hook/rotate"),
            "Rotate secret",
            &token,
        )
    });
    let delete = has_hook.then(|| {
        ConfirmDialog::new(
            format!("delete-hook-{id}"),
            "Delete webhook…",
            "Delete the webhook",
            "Its URL stops answering, so released and deployed reports from axl report are \
             refused. You can create a new one later; it gets a new secret.",
            format!("/ui/projects/{id}/hook/delete"),
            "Delete webhook",
            &token,
        )
        .danger()
    });
    let enabled = delivery.stages;
    let autonomy = AutonomyPanel {
        p: PanelRow::new(
            p.id,
            p.display_name.clone(),
            AutonomyView::of(state, p.id).await?,
            &token,
        ),
    };
    let keys_hold = |k: &str| all.iter().any(|q| q.key == k);
    html(&ProjectDetailPage {
        shell: Shell::load(state, session, Nav::Projects).await?,
        p: Detail {
            id,
            name: p.display_name.clone(),
            key: p.key.clone(),
            repo_url: repo_url(&p.key),
            line: lines.get(&p.id).copied().unwrap_or(0),
            local_host: p.local_host.clone(),
            created: Stamp::new(now, p.created_at),
            adopt_exists: p.adopt_key.as_deref().is_some_and(keys_hold),
            adopt_key: p.adopt_key.clone(),
            stages: DeliveryStage::ALL
                .iter()
                .map(|s| StageBox {
                    value: s.to_string(),
                    label: s.label(),
                    on: enabled.contains(s),
                })
                .collect(),
            signals,
            health: health.line(p.id, now),
            no_writes: if effective.review_request_as() == "none" {
                None
            } else {
                health.no_writes(p.id)
            },
            auto_start: effective.auto_start_peer_requests(),
        },
        autonomy,
        overrides,
        settings_href: format!("/ui/settings?scope={}", p.id),
        rename,
        move_into,
        rotate,
        delete,
        token_expiry,
    })
}

/// Where a project action returns: `back` when it is one of the Projects pages, else
/// `fallback`.
pub fn project_back(back: &str, fallback: String) -> String {
    let ok = back == "/ui/projects"
        || back.strip_prefix("/ui/projects/").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'#' | b'_'))
        });
    if ok { back.to_string() } else { fallback }
}

#[cfg(test)]
mod tests {
    use super::project_back;

    #[test]
    fn back_stays_on_the_projects_pages() {
        let f = || "/ui/projects".to_string();
        assert_eq!(
            project_back("/ui/projects/abc-1#delivery", f()),
            "/ui/projects/abc-1#delivery"
        );
        assert_eq!(project_back("/ui/projects", f()), "/ui/projects");
        for bad in [
            "",
            "//evil.example",
            "/ui/projects/../board",
            "/ui/projects/a?b",
            "https://x/ui/projects/a",
            "/ui/projects/",
        ] {
            assert_eq!(project_back(bad, f()), "/ui/projects", "{bad}");
        }
    }
}
