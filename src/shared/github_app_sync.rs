//! Whether the GitHub App's settings on GitHub still match what Axle asks for
//! (`axl github app sync`, the server's daily check). Pure: no I/O.
//!
//! GitHub has no API that changes an App's permissions or subscribed events: only its
//! webhook configuration can be changed (`PATCH /app/hook/config`). So a [`diff`] splits
//! into webhook changes Axle pushes itself and permissions and events the owner adds on
//! the App's **Permissions & events** page ([`permissions_url`]); each installation's
//! admin then accepts them on its settings page ([`installation_url`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::shared::github_permissions::{APP_EVENTS, APP_PERMISSIONS, describe};

/// The webhook content type Axle's webhook route reads.
pub const WEBHOOK_CONTENT_TYPE: &str = "json";

/// What Axle wants the App to have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desired {
    /// `(name, level)`, as GitHub names them (`pull_requests`, `write`).
    pub permissions: Vec<(String, String)>,
    pub events: Vec<String>,
    /// Where GitHub should deliver webhooks; `None`: not checked (no public URL known).
    pub webhook_url: Option<String>,
    /// Whether the server has a webhook secret GitHub should sign deliveries with.
    pub webhook_secret: bool,
}

impl Desired {
    /// The manifest's permissions and events (`permissions::APP_PERMISSIONS`, `APP_EVENTS`).
    pub fn manifest(webhook_url: Option<String>, webhook_secret: bool) -> Self {
        Self {
            permissions: APP_PERMISSIONS
                .iter()
                .map(|(n, l)| (n.to_string(), l.to_string()))
                .collect(),
            events: APP_EVENTS.iter().map(|e| e.to_string()).collect(),
            webhook_url: webhook_url
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty()),
            webhook_secret,
        }
    }
}

/// The App as `GET /app` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    pub slug: String,
    /// The owner's login.
    pub owner_login: String,
    /// `organization` or `user` (lowercased).
    pub owner_kind: String,
    pub permissions: BTreeMap<String, String>,
    pub events: Vec<String>,
}

/// The App's webhook configuration as `GET /app/hook/config` shows it. GitHub masks the
/// secret, so only whether one is set is known.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookConfig {
    pub url: Option<String>,
    pub content_type: Option<String>,
    pub secret_set: bool,
}

/// A permission the App (or an installation) lacks at the level Axle wants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingPermission {
    pub name: String,
    pub wanted: String,
    /// What it has now; `None`: no access.
    pub current: Option<String>,
}

impl MissingPermission {
    /// `Merge queues: read (has none)`, `Contents: write (has read)`.
    pub fn words(&self) -> String {
        format!(
            "{} (has {})",
            describe(&format!("{}={}", self.name, self.wanted)),
            self.current.as_deref().unwrap_or("none")
        )
    }
}

/// One webhook setting to push. `to` for the secret is never the secret itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookChange {
    /// `url`, `content_type` or `secret`.
    pub field: String,
    pub from: Option<String>,
    pub to: String,
}

impl WebhookChange {
    /// `Webhook URL: https://old → https://new`.
    pub fn words(&self) -> String {
        let name = match self.field.as_str() {
            "url" => "Webhook URL",
            "content_type" => "Webhook content type",
            "secret" => "Webhook secret",
            other => other,
        };
        format!(
            "{name}: {} → {}",
            self.from.as_deref().unwrap_or("not set"),
            self.to
        )
    }
}

/// What differs between [`Desired`] and the App.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppDiff {
    pub webhook: Vec<WebhookChange>,
    pub permissions: Vec<MissingPermission>,
    pub events: Vec<String>,
}

impl AppDiff {
    pub fn in_sync(&self) -> bool {
        self.webhook.is_empty() && self.permissions.is_empty() && self.events.is_empty()
    }

    /// Whether the owner has to act on GitHub (permissions or events).
    pub fn needs_owner(&self) -> bool {
        !self.permissions.is_empty() || !self.events.is_empty()
    }
}

/// `none` 0, `read` 1, `write` 2, `admin` 3.
fn rank(level: &str) -> u8 {
    match level.trim() {
        "read" => 1,
        "write" => 2,
        "admin" => 3,
        _ => 0,
    }
}

/// The permissions of `wanted` that `have` does not grant at that level or higher.
pub fn missing_permissions(
    wanted: &[(String, String)],
    have: &BTreeMap<String, String>,
) -> Vec<MissingPermission> {
    wanted
        .iter()
        .filter(|(name, level)| rank(have.get(name).map_or("", String::as_str)) < rank(level))
        .map(|(name, level)| MissingPermission {
            name: name.clone(),
            wanted: level.clone(),
            current: have.get(name).cloned().filter(|c| !c.trim().is_empty()),
        })
        .collect()
}

/// The events of `wanted` not in `have`.
pub fn missing_events(wanted: &[String], have: &[String]) -> Vec<String> {
    wanted
        .iter()
        .filter(|e| !have.iter().any(|h| h.eq_ignore_ascii_case(e)))
        .cloned()
        .collect()
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/')
}

/// What differs between what Axle wants and the App and its webhook. A higher permission
/// level than wanted satisfies it.
pub fn diff(desired: &Desired, app: &AppSettings, hook: &HookConfig) -> AppDiff {
    let mut webhook = Vec::new();
    if let Some(want) = &desired.webhook_url
        && !hook.url.as_deref().is_some_and(|u| same_url(u, want))
    {
        webhook.push(WebhookChange {
            field: "url".into(),
            from: hook.url.clone().filter(|u| !u.is_empty()),
            to: want.clone(),
        });
    }
    if hook
        .content_type
        .as_deref()
        .is_some_and(|c| !c.eq_ignore_ascii_case(WEBHOOK_CONTENT_TYPE))
    {
        webhook.push(WebhookChange {
            field: "content_type".into(),
            from: hook.content_type.clone(),
            to: WEBHOOK_CONTENT_TYPE.into(),
        });
    }
    if desired.webhook_secret && !hook.secret_set {
        webhook.push(WebhookChange {
            field: "secret".into(),
            from: None,
            to: "the server's webhook secret".into(),
        });
    }
    AppDiff {
        webhook,
        permissions: missing_permissions(&desired.permissions, &app.permissions),
        events: missing_events(&desired.events, &app.events),
    }
}

/// Whether a GitHub account `type` is an organization (not a user).
pub fn is_org(kind: &str) -> bool {
    kind.eq_ignore_ascii_case("organization")
}

/// The App's **Permissions & events** settings page: under the user who owns it
/// (`<web>/settings/apps/<slug>/permissions`) or under its organization
/// (`<web>/organizations/<org>/settings/apps/<slug>/permissions`).
pub fn permissions_url(web_url: &str, owner_kind: &str, owner_login: &str, slug: &str) -> String {
    let web = web_url.trim_end_matches('/');
    if is_org(owner_kind) && !owner_login.trim().is_empty() {
        format!(
            "{web}/organizations/{}/settings/apps/{slug}/permissions",
            owner_login.trim()
        )
    } else {
        format!("{web}/settings/apps/{slug}/permissions")
    }
}

/// An installation's settings page, where its admin accepts new permissions ("Review
/// request"): `<web>/settings/installations/<id>` for a user's,
/// `<web>/organizations/<org>/settings/installations/<id>` for an organization's.
pub fn installation_url(web_url: &str, account_kind: &str, account_login: &str, id: i64) -> String {
    let web = web_url.trim_end_matches('/');
    if is_org(account_kind) && !account_login.trim().is_empty() {
        format!(
            "{web}/organizations/{}/settings/installations/{id}",
            account_login.trim()
        )
    } else {
        format!("{web}/settings/installations/{id}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perms(p: &[(&str, &str)]) -> BTreeMap<String, String> {
        p.iter()
            .map(|(n, l)| (n.to_string(), l.to_string()))
            .collect()
    }

    fn full_app() -> AppSettings {
        AppSettings {
            slug: "axle-acme".into(),
            owner_login: "acme".into(),
            owner_kind: "organization".into(),
            permissions: APP_PERMISSIONS
                .iter()
                .map(|(n, l)| (n.to_string(), l.to_string()))
                .collect(),
            events: APP_EVENTS.iter().map(|e| e.to_string()).collect(),
        }
    }

    fn hook(url: &str) -> HookConfig {
        HookConfig {
            url: Some(url.into()),
            content_type: Some("json".into()),
            secret_set: true,
        }
    }

    #[test]
    fn manifest_asks_for_merge_queues() {
        let d = Desired::manifest(None, false);
        assert!(
            d.permissions
                .contains(&("merge_queues".to_string(), "read".to_string()))
        );
        assert!(d.events.contains(&"merge_group".to_string()));
    }

    #[test]
    fn in_sync_when_everything_matches() {
        let d = Desired::manifest(Some("https://axle.example.com/hook".into()), true);
        let got = diff(&d, &full_app(), &hook("https://axle.example.com/hook/"));
        assert!(got.in_sync(), "{got:?}");
        assert!(!got.needs_owner());
    }

    #[test]
    fn higher_level_satisfies_lower() {
        let wanted = vec![
            ("checks".to_string(), "read".to_string()),
            ("contents".to_string(), "write".to_string()),
        ];
        assert!(
            missing_permissions(
                &wanted,
                &perms(&[("checks", "write"), ("contents", "admin")])
            )
            .is_empty()
        );
        let missing = missing_permissions(&wanted, &perms(&[("contents", "read")]));
        assert_eq!(
            missing,
            vec![
                MissingPermission {
                    name: "checks".into(),
                    wanted: "read".into(),
                    current: None,
                },
                MissingPermission {
                    name: "contents".into(),
                    wanted: "write".into(),
                    current: Some("read".into()),
                },
            ]
        );
        assert_eq!(missing[0].words(), "Checks: read (has none)");
        assert_eq!(missing[1].words(), "Contents: write (has read)");
    }

    #[test]
    fn missing_permission_and_event_are_named() {
        let mut app = full_app();
        app.permissions.remove("merge_queues");
        app.events.retain(|e| e != "merge_group");
        let got = diff(
            &Desired::manifest(None, false),
            &app,
            &HookConfig::default(),
        );
        assert_eq!(got.permissions.len(), 1);
        assert_eq!(got.permissions[0].name, "merge_queues");
        assert_eq!(got.permissions[0].words(), "Merge queues: read (has none)");
        assert_eq!(got.events, vec!["merge_group".to_string()]);
        assert!(got.webhook.is_empty(), "no URL wanted, none compared");
        assert!(got.needs_owner());
    }

    #[test]
    fn webhook_drift_is_listed() {
        let d = Desired::manifest(Some("https://new.example.com/hook".into()), true);
        let h = HookConfig {
            url: Some("https://old.example.com/hook".into()),
            content_type: Some("form".into()),
            secret_set: false,
        };
        let got = diff(&d, &full_app(), &h);
        let fields: Vec<&str> = got.webhook.iter().map(|c| c.field.as_str()).collect();
        assert_eq!(fields, ["url", "content_type", "secret"]);
        assert_eq!(
            got.webhook[0].words(),
            "Webhook URL: https://old.example.com/hook → https://new.example.com/hook"
        );
        assert!(!got.needs_owner());
        assert!(!got.in_sync());
        // A secret GitHub already has is not pushed again (it is masked, so not compared).
        let got = diff(&d, &full_app(), &hook("https://new.example.com/hook"));
        assert!(got.in_sync(), "{got:?}");
    }

    #[test]
    fn settings_urls_user_and_org() {
        assert_eq!(
            permissions_url("https://github.com/", "organization", "acme", "axle-acme"),
            "https://github.com/organizations/acme/settings/apps/axle-acme/permissions"
        );
        assert_eq!(
            permissions_url("https://github.com", "user", "mario", "axle-bot"),
            "https://github.com/settings/apps/axle-bot/permissions"
        );
        assert_eq!(
            installation_url("https://github.com", "Organization", "acme", 42),
            "https://github.com/organizations/acme/settings/installations/42"
        );
        assert_eq!(
            installation_url("https://ghe.acme.io/", "user", "mario", 7),
            "https://ghe.acme.io/settings/installations/7"
        );
    }
}
