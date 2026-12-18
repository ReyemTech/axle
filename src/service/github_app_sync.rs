//! Keeping the GitHub App's settings in sync with what Axle asks for
//! (`delivery::github::app_sync`): the check behind `axl github app sync`
//! (`POST /v1/admin/github/app/sync`) and the server's own check, at start and daily, whose
//! drift shows as Needs you cards (`ui::github_app`: the App's settings for the server admin,
//! one per installation for the scope that bound it) and on the Engine page's Health tab.
//!
//! What the server can change itself is the App's webhook configuration
//! (`PATCH /app/hook/config`), and only when asked (`apply`). Permissions and events can
//! only be added on GitHub by the App's owner, then accepted per installation.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::delivery::github::app_sync::{
    AppDiff, Desired, MissingPermission, WebhookChange, diff, installation_url, is_org,
    missing_events, missing_permissions, permissions_url,
};
use crate::delivery::github::resolver::{CredentialResolver, FORGE};
use crate::delivery::github::verify::web_url;
use crate::http::Shutdown;
use crate::service::forge_credentials::{ForgeCredentialError, error_class};
use crate::service::forge_status::WEBHOOK_PATH;
use crate::store::{AccountStatus, Store};

/// How often the server checks the App's settings (after once at start).
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
/// How long one check may take.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// An installation bound to this server that has not accepted everything Axle asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallationDrift {
    pub id: i64,
    pub account: String,
    /// `organization` or `user`.
    pub account_kind: String,
    /// Its settings page, where the admin accepts new permissions.
    pub url: String,
    pub permissions: Vec<MissingPermission>,
    pub events: Vec<String>,
}

impl InstallationDrift {
    /// What this installation lacks, for its own card's fingerprint: dismissing one
    /// installation's card leaves the others.
    pub fn signature(&self) -> String {
        let mut parts: Vec<String> = self
            .permissions
            .iter()
            .map(|p| format!("inst:{}:perm:{}={}", self.id, p.name, p.wanted))
            .collect();
        parts.extend(
            self.events
                .iter()
                .map(|e| format!("inst:{}:event:{e}", self.id)),
        );
        parts.join("\n")
    }
}

/// One check of the App: what differs, what was pushed, and where the owner acts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSyncReport {
    pub app_id: String,
    pub slug: String,
    /// The App's **Permissions & events** page.
    pub permissions_url: String,
    /// What still differs on the App (webhook changes left after any push included).
    pub diff: AppDiff,
    /// The webhook changes this check pushed (`apply`).
    pub pushed: Vec<WebhookChange>,
    /// The webhook URL compared against, when one is known.
    pub webhook_url: Option<String>,
    /// Bound installations that lack a permission or event Axle asks for.
    pub installations: Vec<InstallationDrift>,
}

impl AppSyncReport {
    pub fn in_sync(&self) -> bool {
        self.diff.in_sync() && self.installations.is_empty()
    }

    /// How many things are missing or differ: the "N missing" of the Health tab.
    pub fn missing_count(&self) -> usize {
        self.diff.webhook.len()
            + self.diff.permissions.len()
            + self.diff.events.len()
            + self
                .installations
                .iter()
                .map(|i| i.permissions.len() + i.events.len())
                .sum::<usize>()
    }

    /// What defines the drift, for deduplicating the card: unchanged text, same card.
    pub fn signature(&self) -> String {
        let mut parts = vec![self.app_signature()];
        parts.extend(self.installations.iter().map(InstallationDrift::signature));
        parts.retain(|p| !p.is_empty());
        parts.join("\n")
    }

    /// [`Self::signature`] of the App's own settings only (webhook, permissions, events):
    /// the App settings card's fingerprint.
    pub fn app_signature(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.extend(
            self.diff
                .webhook
                .iter()
                .map(|c| format!("hook:{}", c.field)),
        );
        parts.extend(
            self.diff
                .permissions
                .iter()
                .map(|p| format!("perm:{}={}", p.name, p.wanted)),
        );
        parts.extend(self.diff.events.iter().map(|e| format!("event:{e}")));
        parts.join("\n")
    }

    /// The missing items in words, one per line, for the card and the CLI.
    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.diff.webhook.iter().map(|c| c.words()).collect();
        out.extend(
            self.diff
                .permissions
                .iter()
                .map(|p| format!("App permission {}", p.words())),
        );
        out.extend(
            self.diff
                .events
                .iter()
                .map(|e| format!("App event {e} (not subscribed)")),
        );
        for i in &self.installations {
            out.extend(
                i.permissions
                    .iter()
                    .map(|p| format!("Installation on {}: {} not accepted", i.account, p.words())),
            );
            out.extend(
                i.events
                    .iter()
                    .map(|e| format!("Installation on {}: event {e} not accepted", i.account)),
            );
        }
        out
    }
}

/// The webhook URL the server expects: `AXL_GITHUB_WEBHOOK_URL` when set, else
/// `AXL_PUBLIC_URL` + the webhook path; `None` without either.
pub fn server_webhook_url(config: &ServerConfig) -> Option<String> {
    config.github_webhook_url.clone().or_else(|| {
        config
            .public_url
            .as_deref()
            .map(|u| format!("{}{WEBHOOK_PATH}", u.trim_end_matches('/')))
    })
}

/// Reads the App (`GET /app`, `GET /app/hook/config`, `GET /app/installations`) and
/// compares it with the manifest. With `apply`, pushes webhook drift first
/// (`PATCH /app/hook/config`). The webhook URL is compared only with `webhook_url` (the
/// CLI passes `--webhook-url` or [`server_webhook_url`]); the server's own check passes
/// none, since an App may deliver through a proxy at another address.
pub async fn check(
    resolver: &CredentialResolver,
    store: &dyn Store,
    webhook_url: Option<String>,
    apply: bool,
    now: OffsetDateTime,
) -> Result<AppSyncReport, ForgeCredentialError> {
    let app = resolver.app().await?.ok_or(ForgeCredentialError::NoApp)?;
    let client = resolver.app_client();
    let settings = client.app_settings(&app, now).await?;
    let mut hook = client.hook_config(&app, now).await?;
    let wanted_url = webhook_url
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty());
    let desired = Desired::manifest(wanted_url.clone(), app.webhook_secret().is_some());
    let mut found = diff(&desired, &settings, &hook);
    let mut pushed = Vec::new();
    if apply && !found.webhook.is_empty() {
        let mut body = serde_json::Map::new();
        for c in &found.webhook {
            match c.field.as_str() {
                "secret" => {
                    if let Some(s) = app.webhook_secret() {
                        body.insert("secret".into(), s.expose_secret().into());
                    }
                }
                field => {
                    body.insert(field.into(), c.to.clone().into());
                }
            }
        }
        hook = client
            .update_hook_config(&app, &serde_json::Value::Object(body), now)
            .await?;
        // GitHub may not echo a secret it was just given; the PATCH succeeded, so it is set.
        if found.webhook.iter().any(|c| c.field == "secret") {
            hook.secret_set = true;
        }
        pushed = found.webhook.clone();
        found = diff(&desired, &settings, &hook);
        pushed.retain(|p| !found.webhook.iter().any(|c| c.field == p.field));
    }
    let web = web_url(resolver.api_url());
    let bound = store.list_forge_accounts(FORGE, resolver.host()).await?;
    let listed = client.installations(&app, now).await?;
    let mut installations = Vec::new();
    for inst in listed {
        let ours = bound.iter().any(|a| {
            a.external_id == inst.id.to_string()
                && a.app_id == app.app_id
                && a.status != AccountStatus::Removed
        });
        if !ours || inst.suspended {
            continue;
        }
        let have: std::collections::BTreeMap<String, String> = inst
            .permissions
            .as_object()
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        // GitHub never grants organization permissions to a personal installation.
        let wanted: Vec<(String, String)> = desired
            .permissions
            .iter()
            .filter(|(name, _)| is_org(&inst.account_kind) || !name.starts_with("organization_"))
            .cloned()
            .collect();
        let permissions = missing_permissions(&wanted, &have);
        let events = missing_events(&desired.events, &inst.events);
        if permissions.is_empty() && events.is_empty() {
            continue;
        }
        installations.push(InstallationDrift {
            id: inst.id,
            url: installation_url(&web, &inst.account_kind, &inst.account_login, inst.id),
            account: inst.account_login,
            account_kind: inst.account_kind,
            permissions,
            events,
        });
    }
    Ok(AppSyncReport {
        app_id: app.app_id.clone(),
        permissions_url: permissions_url(
            &web,
            &settings.owner_kind,
            &settings.owner_login,
            &settings.slug,
        ),
        slug: settings.slug,
        diff: found,
        pushed,
        webhook_url: wanted_url,
        installations,
    })
}

/// The last check's drift, and since when it has been unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drift {
    pub report: AppSyncReport,
    pub since: OffsetDateTime,
}

/// What the server last found about the App's settings, in memory (per replica, like the
/// engine's runtime view). `None` until a check ran; a check in sync clears the drift.
#[derive(Debug, Default)]
pub struct AppDriftState {
    inner: Mutex<Option<Checked>>,
    /// When the UI's **Check again** last ran a check (`try_manual`).
    manual: Mutex<Option<OffsetDateTime>>,
}

/// How often the UI's **Check again** may run a check, server-wide.
pub const MANUAL_EVERY: time::Duration = time::Duration::seconds(30);

#[derive(Debug, Clone)]
struct Checked {
    drift: Option<Drift>,
    at: OffsetDateTime,
}

impl AppDriftState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a check: the drift (keeping its `since` while its signature is unchanged, so
    /// a daily check raises nothing new) or none when in sync.
    pub fn record(&self, report: &AppSyncReport, now: OffsetDateTime) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let drift = if report.in_sync() {
            None
        } else {
            let since = slot
                .as_ref()
                .and_then(|c| c.drift.as_ref())
                .filter(|d| d.report.signature() == report.signature())
                .map_or(now, |d| d.since);
            Some(Drift {
                report: report.clone(),
                since,
            })
        };
        *slot = Some(Checked { drift, at: now });
    }

    /// Whether a **Check again** may run now (at most once per [`MANUAL_EVERY`]); a `true`
    /// counts as the run.
    pub fn try_manual(&self, now: OffsetDateTime) -> bool {
        let mut last = self.manual.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| now - t < MANUAL_EVERY) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// Forgets everything (no App any more).
    pub fn clear(&self) {
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The current drift; `None` when in sync or never checked.
    pub fn drift(&self) -> Option<Drift> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|c| c.drift.clone())
    }

    /// When the last check ran and how many things it found missing (0: in sync); `None`
    /// before the first check.
    pub fn summary(&self) -> Option<(OffsetDateTime, usize)> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| {
                (
                    c.at,
                    c.drift.as_ref().map_or(0, |d| d.report.missing_count()),
                )
            })
    }
}

/// One server check: records the result in `drift`; with no App, clears it. A failure is
/// logged and keeps the previous result.
pub async fn check_and_record(
    resolver: &CredentialResolver,
    store: &dyn Store,
    clock: &dyn Clock,
    drift: &AppDriftState,
) {
    let now = clock.now();
    match tokio::time::timeout(CHECK_TIMEOUT, check(resolver, store, None, false, now)).await {
        Ok(Ok(report)) => {
            if !report.in_sync() {
                eprintln!(
                    "axl: GitHub App settings: {} missing; run axl github app sync",
                    report.missing_count()
                );
            }
            drift.record(&report, now);
        }
        Ok(Err(ForgeCredentialError::NoApp)) => drift.clear(),
        Ok(Err(e)) => eprintln!("axl: GitHub App settings: check: {}: {e}", error_class(&e)),
        Err(_) => eprintln!("axl: GitHub App settings: check timed out"),
    }
}

/// Checks the App's settings now and then every [`CHECK_EVERY`] until `shutdown`.
pub fn spawn_checks(
    resolver: Arc<CredentialResolver>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    drift: Arc<AppDriftState>,
    shutdown: Shutdown,
) {
    tokio::spawn(async move {
        loop {
            check_and_record(&resolver, &*store, &*clock, &drift).await;
            tokio::select! {
                _ = tokio::time::sleep(CHECK_EVERY) => {}
                _ = shutdown.wait() => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(events: &[&str]) -> AppSyncReport {
        AppSyncReport {
            app_id: "1".into(),
            slug: "axle".into(),
            permissions_url: "u".into(),
            diff: AppDiff {
                events: events.iter().map(|e| e.to_string()).collect(),
                ..AppDiff::default()
            },
            pushed: Vec::new(),
            webhook_url: None,
            installations: Vec::new(),
        }
    }

    #[test]
    fn server_webhook_url_prefers_the_override() {
        let config = |vars: &'static [(&'static str, &'static str)]| {
            ServerConfig::from_lookup(move |k| match k {
                "DATABASE_URL" => Some("sqlite::memory:".into()),
                "AXL_ADMIN_SECRET" => Some("s3cret-s3cret-s3cret".into()),
                _ => vars
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string()),
            })
            .unwrap()
        };
        const PRIVATE: (&str, &str) = ("AXL_PUBLIC_URL", "https://axle.internal.example");
        const HOOKS: (&str, &str) = (
            "AXL_GITHUB_WEBHOOK_URL",
            "https://hooks.example.com/v1/forge/github/webhook",
        );
        assert_eq!(server_webhook_url(&config(&[])), None);
        assert_eq!(
            server_webhook_url(&config(&[PRIVATE])).as_deref(),
            Some("https://axle.internal.example/v1/forge/github/webhook")
        );
        assert_eq!(
            server_webhook_url(&config(&[PRIVATE, HOOKS])).as_deref(),
            Some(HOOKS.1)
        );
        assert_eq!(
            server_webhook_url(&config(&[HOOKS])).as_deref(),
            Some(HOOKS.1)
        );
    }

    #[test]
    fn manual_checks_run_at_most_every_30_seconds() {
        let state = AppDriftState::new();
        let t0 = OffsetDateTime::UNIX_EPOCH;
        assert!(state.try_manual(t0));
        assert!(!state.try_manual(t0 + time::Duration::seconds(29)));
        assert!(state.try_manual(t0 + MANUAL_EVERY));
    }

    #[test]
    fn drift_keeps_since_while_unchanged_and_clears_in_sync() {
        let state = AppDriftState::new();
        assert!(state.summary().is_none());
        let t0 = OffsetDateTime::UNIX_EPOCH;
        let t1 = t0 + time::Duration::days(1);
        state.record(&report(&["merge_group"]), t0);
        state.record(&report(&["merge_group"]), t1);
        let d = state.drift().unwrap();
        assert_eq!(d.since, t0, "an unchanged drift is the same card");
        assert_eq!(state.summary(), Some((t1, 1)));
        state.record(&report(&["merge_group", "push"]), t1);
        assert_eq!(state.drift().unwrap().since, t1, "a changed drift is new");
        state.record(&report(&[]), t1);
        assert!(state.drift().is_none());
        assert_eq!(state.summary(), Some((t1, 0)));
    }
}
