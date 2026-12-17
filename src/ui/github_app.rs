//! The GitHub App's settings drift (`service::github_app_sync`) as checklists, split by who
//! can act: the App's own settings (permissions, events, webhook) for the server admin, and
//! each installation's acceptance for the scope that bound it. Used by the Needs you cards
//! and the Engine page's Health tab; **Check again** (`POST /ui/github-app/check`) runs the
//! server's check now.

use axum::Form;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::delivery::github::app_sync::MissingPermission;
use crate::delivery::github::permissions::{app_level_words, app_permission_place, describe};
use crate::http::AppState;
use crate::service::github_app_sync::{AppSyncReport, InstallationDrift};
use crate::store::AccountStatus;

/// One group of a checklist: where the owner acts, and what to do there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistGroup {
    pub heading: String,
    /// The page the group's actions are on.
    pub href: Option<String>,
    /// A line above the rows.
    pub lead: Option<String>,
    pub rows: Vec<ChecklistRow>,
    /// A line below the rows.
    pub note: Option<String>,
}

/// One item: `head` then `bold` (the value to choose), e.g. "Repository permissions ›
/// Pull requests: Read-only → " and "Read and write".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistRow {
    pub head: String,
    pub bold: String,
}

/// What a card or the Health tab lists, grouped by where to act.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppChecklist {
    pub groups: Vec<ChecklistGroup>,
}

/// Who sees what of a report in one scope's UI.
#[derive(Debug, PartialEq, Eq)]
pub struct Audience<'a> {
    /// The App settings card: only the server admin.
    pub app: bool,
    /// The installations bound in this scope.
    pub installations: Vec<&'a InstallationDrift>,
}

/// The server admin (`AppState::instance_admin`) sees the App's own settings when they
/// differ; an installation's card shows in the scope that bound it (`bound`: the external
/// ids of this scope's live forge accounts).
pub fn audience<'a>(
    report: &'a AppSyncReport,
    server_admin: bool,
    bound: &[String],
) -> Audience<'a> {
    Audience {
        app: server_admin && !report.diff.in_sync(),
        installations: report
            .installations
            .iter()
            .filter(|i| bound.contains(&i.id.to_string()))
            .collect(),
    }
}

/// The external ids of the installations bound (not removed) in `state`'s scope on the
/// server's GitHub host. A failed read binds none.
pub async fn bound_installations(state: &AppState) -> Vec<String> {
    let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
    match state
        .store
        .list_forge_accounts(crate::delivery::github::resolver::FORGE, &host)
        .await
    {
        Ok(accounts) => accounts
            .into_iter()
            .filter(|a| a.status != AccountStatus::Removed)
            .map(|a| a.external_id)
            .collect(),
        Err(e) => {
            eprintln!("axl: ui: GitHub App installations: {e}");
            Vec::new()
        }
    }
}

/// "Repository permissions › Pull requests: Read-only → " + "Read and write".
fn permission_row(p: &MissingPermission) -> ChecklistRow {
    let (section, label) = app_permission_place(&p.name);
    let place = match section {
        Some(s) => format!("{s} › {label}"),
        None => label,
    };
    ChecklistRow {
        head: format!("{place}: {} → ", app_level_words(p.current.as_deref())),
        bold: app_level_words(Some(&p.wanted)),
    }
}

/// "Subscribe to events › " + "Merge group".
fn event_row(event: &str) -> ChecklistRow {
    ChecklistRow {
        head: "Subscribe to events › ".to_string(),
        bold: describe(event),
    }
}

/// The App's own settings: its Permissions & events page, then the webhook.
pub fn app_checklist(r: &AppSyncReport) -> AppChecklist {
    let mut groups = Vec::new();
    if r.diff.needs_owner() {
        let mut rows: Vec<ChecklistRow> = r.diff.permissions.iter().map(permission_row).collect();
        rows.extend(r.diff.events.iter().map(|e| event_row(e)));
        groups.push(ChecklistGroup {
            heading: "On the App's Permissions & events page".to_string(),
            href: Some(r.permissions_url.clone()),
            lead: None,
            rows,
            note: Some(
                "GitHub has no API for these. Save the page; each installation is then asked to accept."
                    .to_string(),
            ),
        });
    }
    if !r.diff.webhook.is_empty() {
        groups.push(ChecklistGroup {
            heading: "Webhook".to_string(),
            href: None,
            lead: None,
            rows: r
                .diff
                .webhook
                .iter()
                .map(|c| ChecklistRow {
                    head: c.words(),
                    bold: String::new(),
                })
                .collect(),
            note: Some(
                "Axle can set these itself: axl github app sync pushes them. The server's own check only reports them."
                    .to_string(),
            ),
        });
    }
    AppChecklist { groups }
}

/// One installation's acceptance, on its settings page.
pub fn installation_checklist(i: &InstallationDrift) -> AppChecklist {
    let mut rows: Vec<ChecklistRow> = i.permissions.iter().map(permission_row).collect();
    rows.extend(i.events.iter().map(|e| event_row(e)));
    AppChecklist {
        groups: vec![ChecklistGroup {
            heading: format!("On {}'s installation", i.account),
            href: Some(i.url.clone()),
            lead: Some("Review request, then accept:".to_string()),
            rows,
            note: None,
        }],
    }
}

/// Everything `aud` may see, as one checklist (the Health tab's view).
pub fn audience_checklist(r: &AppSyncReport, aud: &Audience<'_>) -> AppChecklist {
    let mut groups = Vec::new();
    if aud.app {
        groups.extend(app_checklist(r).groups);
    }
    for i in &aud.installations {
        groups.extend(installation_checklist(i).groups);
    }
    AppChecklist { groups }
}

#[derive(Deserialize)]
pub struct CheckForm {
    #[serde(default)]
    back: String,
}

/// `POST /ui/github-app/check`: **Check again**. Runs the server's check of the App
/// (`check_and_record`) at most once per `MANUAL_EVERY` server-wide; it never opens a page.
/// With htmx, answers 204 with `HX-Trigger: axl:refresh`, so the Needs you region around the
/// card renders again (an in-sync App's card goes away); without, a 303 back.
pub async fn check_again(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<CheckForm>,
) -> Response {
    let now = state.clock.now();
    if let Some(resolver) = &state.credentials
        && state.app_drift.try_manual(now)
    {
        crate::service::github_app_sync::check_and_record(
            resolver,
            &*state.store,
            &*state.clock,
            &state.app_drift,
        )
        .await;
    }
    if headers.contains_key("hx-request") {
        let mut res = StatusCode::NO_CONTENT.into_response();
        res.headers_mut()
            .insert("hx-trigger", HeaderValue::from_static("axl:refresh"));
        return res;
    }
    super::actions::back_to_needs(&form.back)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::github::app_sync::{AppDiff, WebhookChange};

    fn inst(id: i64, account: &str) -> InstallationDrift {
        InstallationDrift {
            id,
            account: account.into(),
            account_kind: "organization".into(),
            url: format!("https://github.com/organizations/{account}/settings/installations/{id}"),
            permissions: vec![MissingPermission {
                name: "merge_queues".into(),
                wanted: "read".into(),
                current: None,
            }],
            events: vec!["merge_group".into()],
        }
    }

    fn report() -> AppSyncReport {
        AppSyncReport {
            app_id: "1".into(),
            slug: "axle".into(),
            permissions_url: "https://github.com/settings/apps/axle/permissions".into(),
            diff: AppDiff {
                webhook: vec![WebhookChange {
                    field: "secret".into(),
                    from: None,
                    to: "the server's webhook secret".into(),
                }],
                permissions: vec![MissingPermission {
                    name: "pull_requests".into(),
                    wanted: "write".into(),
                    current: Some("read".into()),
                }],
                events: vec!["issues".into()],
            },
            pushed: Vec::new(),
            webhook_url: None,
            installations: vec![inst(7, "acme"), inst(8, "other")],
        }
    }

    #[test]
    fn the_admin_sees_the_app_and_a_scope_only_its_installations() {
        let r = report();
        let admin = audience(&r, true, &["7".to_string(), "8".to_string()]);
        assert!(admin.app);
        assert_eq!(admin.installations.len(), 2);
        let tenant = audience(&r, false, &["8".to_string()]);
        assert!(!tenant.app, "another scope never sees the App card");
        assert_eq!(
            tenant
                .installations
                .iter()
                .map(|i| i.id)
                .collect::<Vec<_>>(),
            vec![8]
        );
        let mut in_sync = r.clone();
        in_sync.diff = AppDiff::default();
        assert!(!audience(&in_sync, true, &[]).app);
    }

    #[test]
    fn rows_say_section_current_and_wanted_in_githubs_words() {
        let c = app_checklist(&report());
        assert_eq!(c.groups.len(), 2);
        let page = &c.groups[0];
        assert_eq!(
            page.rows,
            vec![
                ChecklistRow {
                    head: "Repository permissions › Pull requests: Read-only → ".into(),
                    bold: "Read and write".into(),
                },
                ChecklistRow {
                    head: "Subscribe to events › ".into(),
                    bold: "Issues".into(),
                },
            ]
        );
        assert_eq!(c.groups[1].heading, "Webhook");
        let i = installation_checklist(&inst(7, "acme"));
        assert_eq!(i.groups[0].heading, "On acme's installation");
        assert_eq!(
            i.groups[0].rows[0].head,
            "Repository permissions › Merge queues: No access → "
        );
    }
}
