//! The GitHub views `/v1/admin/github` answers and `axl github` prints. The services that
//! fill them stay in the server.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::shared::github_app_sync::{AppDiff, MissingPermission, WebhookChange};

/// How long one request may take.
pub const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// What one token may do on one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCheck {
    /// `owner/name`.
    pub repo: String,
    /// Whether the token can see the repository at all.
    pub visible: bool,
    /// The permissions GitHub refused, in words ("Pull requests: read").
    pub missing: Vec<String>,
    /// Why the check could not finish (not visible, transport failure), never a URL.
    pub error: Option<String>,
    /// Permissions GitHub neither refused nor confirmed: a write probe on PR #0 answered 404
    /// or 422, or a read probe answered 404 or 422 although the repository is visible (GitHub
    /// answers 404 for a private resource a fine-grained token may not read, so a read 404
    /// likely means the permission is missing). Never counted as granted.
    #[serde(default)]
    pub unverified: Vec<String>,
    /// What the check probed, in words; empty in a check made before Axle recorded it
    /// (`github_capability::from_token_check` then assumes that check's probes).
    #[serde(default)]
    pub checked: Vec<String>,
}

/// A credential's REST rate limit (`GET /rate_limit`, `resources.core`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimit {
    pub limit: u64,
    pub remaining: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub reset_at: OffsetDateTime,
}

/// The path GitHub delivers webhooks to on this server (spec call 9).
pub const WEBHOOK_PATH: &str = "/v1/forge/github/webhook";

/// The App this server uses, without its secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub app_id: String,
    /// `env` (`AXL_GITHUB_APP_ID`) or `stored`.
    pub from: String,
}

/// What the server can do with GitHub credentials, without calling GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubInfo {
    /// The credential host, e.g. `github.com`.
    pub host: String,
    /// The REST API base (`AXL_GITHUB_API_URL`).
    pub api_url: String,
    /// The browser address of that GitHub (`https://github.com`).
    pub web_url: String,
    /// `AXL_GITHUB_WEBHOOK_URL`, else `AXL_PUBLIC_URL` + [`WEBHOOK_PATH`], when either is set.
    pub webhook_url: Option<String>,
    /// `AXL_PUBLIC_URL`, the UI's address (a new App's homepage); absent from older servers.
    #[serde(default)]
    pub public_url: Option<String>,
    /// Whether `webhook_url` is `AXL_GITHUB_WEBHOOK_URL` (so not on the UI's host); false from
    /// older servers, whose `webhook_url` is always `AXL_PUBLIC_URL`-derived.
    #[serde(default)]
    pub webhook_url_override: bool,
    /// Whether `AXL_SECRET_KEY` is set (storing needs it).
    pub secret_key: bool,
    /// Whether the GitHub source started on (else a first stored credential needs a restart).
    pub source_on: bool,
    pub app: Option<AppInfo>,
    /// `auto` or `signed_state`; `None` when no credential can exist.
    pub binding: Option<String>,
    /// Why the App could not be read (a stored App under another key, …).
    pub app_error: Option<String>,
    /// How many project repositories a token check reads (`GET /v1/admin/github` fills it;
    /// the CLI sizes its wait for `POST /v1/admin/github/tokens` from it).
    #[serde(default)]
    pub check_repos: usize,
}

/// A stored credential as an answer shows it: no secret, no sealed value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialView {
    pub id: uuid::Uuid,
    /// `pat` or `app`.
    pub kind: String,
    /// `read`, `merge` or `any`.
    pub purpose: String,
    pub last4: Option<String>,
    /// The token's user, or the App's slug.
    pub account: Option<String>,
    pub status: String,
    pub status_reason: Option<String>,
    #[serde(with = "time::serde::rfc3339::option", default)]
    pub expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option", default)]
    pub last_used_at: Option<OffsetDateTime>,
    pub created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// An App installation bound to this scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallationView {
    pub id: String,
    pub account: String,
    /// `all` or `selected`.
    pub selection: String,
    pub repositories: Vec<String>,
    pub status: String,
    pub binding: String,
}

/// One purpose's credential for a repo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneStatus {
    /// The credential's label (`app:installation/7`); `None` when there is none.
    pub source: Option<String>,
    /// The credential in words (`GitHub App installation 7 (acme)`).
    pub credential: Option<String>,
    /// What it lacks, in words; `None` when Axle cannot tell (an env token).
    pub missing: Option<Vec<String>>,
    /// Why the credential cannot be used or checked.
    pub error: Option<String>,
    /// Permissions its check could neither refuse nor confirm (a stored merge token's
    /// write probes).
    #[serde(default)]
    pub unverified: Vec<String>,
    /// Where to fix what it lacks, or how to check a credential Axle cannot judge; absent
    /// from older servers.
    #[serde(default)]
    pub fix: Option<String>,
}

/// One project repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStatus {
    pub repo: String,
    pub read: LaneStatus,
    pub write: LaneStatus,
    pub rate_limit: Option<RateLimit>,
    pub rate_limit_error: Option<String>,
    /// Webhook delivery health over the last day, from the deliveries of the App
    /// installation that reads the repo and of the repository webhooks of its projects
    /// (`webhook_json`); `None` when none was recorded ("not set up").
    pub webhook: Option<serde_json::Value>,
    #[serde(with = "time::serde::rfc3339::option", default)]
    pub last_observed_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubStatus {
    pub info: GithubInfo,
    pub credentials: Vec<CredentialView>,
    pub installations: Vec<InstallationView>,
    pub repos: Vec<RepoStatus>,
}

/// How many repositories `check_pat` probes at once.
pub const CHECK_CONCURRENCY: usize = 4;

/// What `check_pat` found: whose token it is, when it expires, and what it may do per repo.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TokenCheck {
    pub login: String,
    #[serde(with = "time::serde::rfc3339::option", default)]
    pub expires_at: Option<time::OffsetDateTime>,
    pub repos: Vec<RepoCheck>,
    /// `fine_grained`, `classic` or `token` (`github_capability::CredentialKind`), by the
    /// token's prefix; absent from older servers.
    #[serde(default)]
    pub kind: Option<String>,
}

impl TokenCheck {
    /// The `permissions` JSON a stored token keeps: `{"checked_at": …, "repos": [RepoCheck]}`.
    pub fn stored_json(&self, checked_at: time::OffsetDateTime) -> serde_json::Value {
        serde_json::json!({
            "checked_at": checked_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
            "repos": self.repos,
            "kind": self.kind,
        })
    }
}

/// One installation's result in `reconcile_report` (and `POST /v1/admin/github/repos/sync`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AccountReconcile {
    /// The installation's id (`forge_accounts.external_id`).
    pub installation: String,
    /// Its account login.
    pub account: String,
    pub created: u64,
    pub linked: u64,
    pub refreshed: u64,
    pub gone: u64,
    pub back: u64,
    /// Linked repositories listed under a new key (renamed or transferred): the new key is
    /// an alias of their project. Also counted in `refreshed` or `back`.
    pub renamed: u64,
    pub skipped_local: u64,
    /// The listing was read to its end (an incomplete one marks nothing gone).
    pub complete: bool,
    /// Why this installation failed, if it did (nothing was recorded for it).
    pub error: Option<String>,
}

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
