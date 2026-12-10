//! What `axl github status` shows (through `GET /v1/admin/github/status`): per project
//! repository, which credential reads and which writes, the permissions it lacks, its rate
//! limit, webhook health and the last observe; plus the stored credentials (never their
//! secrets) and the App's installations.
//!
//! Every type here is `Serialize + Deserialize`: the route writes them and the CLI reads
//! them back.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::config::ServerConfig;
use crate::delivery::github::credentials::{CredentialSource, GithubCredentials, TokenPurpose};
use crate::delivery::github::permissions::{
    MERGE_PERMISSIONS, READ_PERMISSIONS, missing_from_grants,
};
use crate::delivery::github::resolver::{Binding, CredentialResolver, FORGE};
use crate::delivery::github::verify::{RateLimit, RepoCheck, TokenVerifier, web_url};
use crate::delivery::links::RepoRef;
use crate::domain::ProjectDelivery;
use crate::service::forge_credentials::{ForgeCredentialError, ForgeCredentialService};
use crate::service::forge_webhooks::{WEBHOOK_HEALTHY_WINDOW, WebhookSummary, summarize};
use crate::store::{
    ForgeAccount, ForgeCredentialInfo, Store, StoreError, WebhookHealthRow, webhook_day,
};

/// How long one credential's rate-limit read may take before status reports it unknown.
/// Status reads no repository: sources come from the store, so this is its only wait.
pub const RATE_LIMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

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
    /// `AXL_PUBLIC_URL` + [`WEBHOOK_PATH`], when the public URL is set.
    pub webhook_url: Option<String>,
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

impl From<&ForgeCredentialInfo> for CredentialView {
    fn from(c: &ForgeCredentialInfo) -> Self {
        Self {
            id: c.id,
            kind: c.kind.as_str().to_string(),
            purpose: c.purpose.as_str().to_string(),
            last4: c.last4.clone(),
            account: c.account_login.clone(),
            status: c.status.as_str().to_string(),
            status_reason: c.status_reason.clone(),
            expires_at: c.expires_at,
            last_used_at: c.last_used_at,
            created_by: c.created_by.clone(),
            created_at: c.created_at,
        }
    }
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

/// Every project repository (`owner/name`, lowercased, sorted, once each), GitHub polling on
/// or not.
pub async fn project_repos(store: &dyn Store) -> Result<Vec<String>, StoreError> {
    let mut repos: Vec<String> = store
        .list_project_delivery()
        .await?
        .iter()
        .filter_map(|d| d.repo.as_deref().and_then(RepoRef::parse))
        .map(|r| r.to_string())
        .collect();
    repos.sort();
    repos.dedup();
    Ok(repos)
}

/// The server's GitHub setup, without calling GitHub.
pub async fn info(
    resolver: Option<&CredentialResolver>,
    config: &ServerConfig,
    source_on: bool,
) -> GithubInfo {
    let api_url = config.github.api_url.trim_end_matches('/').to_string();
    let mut out = GithubInfo {
        host: crate::delivery::engine::github::github_host(&api_url),
        web_url: web_url(&api_url),
        api_url,
        webhook_url: config
            .public_url
            .as_deref()
            .map(|u| format!("{}{WEBHOOK_PATH}", u.trim_end_matches('/'))),
        secret_key: config.secret_key.is_some(),
        source_on,
        app: None,
        binding: None,
        app_error: None,
        check_repos: 0,
    };
    let Some(resolver) = resolver else {
        return out;
    };
    out.binding = Some(
        match resolver.binding() {
            Binding::Auto => "auto",
            Binding::SignedState => "signed_state",
        }
        .to_string(),
    );
    match resolver.app().await {
        Ok(Some(app)) => {
            out.app = Some(AppInfo {
                app_id: app.app_id.clone(),
                from: if resolver.env_app() { "env" } else { "stored" }.to_string(),
            })
        }
        Ok(None) => {}
        Err(e) => out.app_error = Some(e.to_string()),
    }
    out
}

/// The missing permissions of one lane, from what Axle knows about its credential.
fn lane_missing(
    source: &CredentialSource,
    repo: &str,
    accounts: &[ForgeAccount],
    stored: &[ForgeCredentialInfo],
    wanted: &[(&str, &str)],
) -> (Option<Vec<String>>, Option<String>, Vec<String>) {
    match source {
        CredentialSource::App {
            installation_id, ..
        } => {
            let id = installation_id.to_string();
            match accounts.iter().find(|a| a.external_id == id) {
                Some(a) => (
                    Some(missing_from_grants(&a.permissions, wanted)),
                    None,
                    Vec::new(),
                ),
                None => (None, None, Vec::new()),
            }
        }
        CredentialSource::StoredPat { id, .. } => {
            let check = stored
                .iter()
                .find(|c| c.id == *id)
                .and_then(|c| c.permissions.as_ref())
                .and_then(|p| p.get("repos"))
                .and_then(|r| serde_json::from_value::<Vec<RepoCheck>>(r.clone()).ok())
                .and_then(|checks| checks.into_iter().find(|c| c.repo == repo));
            match check {
                Some(c) if c.visible => (Some(c.missing), c.error, c.unverified),
                Some(c) => (None, c.error, Vec::new()),
                None => (
                    None,
                    Some(format!(
                        "not checked on {repo}; run axl github token again to check it"
                    )),
                    Vec::new(),
                ),
            }
        }
        CredentialSource::Env { .. } | CredentialSource::Static => (None, None, Vec::new()),
    }
}

async fn lane(
    resolver: &CredentialResolver,
    repo: &RepoRef,
    purpose: TokenPurpose,
    accounts: &[ForgeAccount],
    stored: &[ForgeCredentialInfo],
) -> (LaneStatus, Option<String>) {
    let wanted = match purpose {
        TokenPurpose::Read => READ_PERMISSIONS,
        TokenPurpose::Merge => MERGE_PERMISSIONS,
    };
    match resolver.source_for(repo, purpose).await {
        Ok(Some(source)) => {
            let (missing, error, unverified) =
                lane_missing(&source, &repo.to_string(), accounts, stored, wanted);
            let lane = LaneStatus {
                source: Some(source.label()),
                credential: Some(source.describe()),
                missing,
                error,
                unverified,
            };
            (lane, Some(source.key()))
        }
        Ok(None) => (LaneStatus::default(), None),
        Err(e) => (
            LaneStatus {
                error: Some(e.to_string()),
                ..LaneStatus::default()
            },
            None,
        ),
    }
}

/// The webhook health of `repo` on `host`: the buckets of the App installation in `read_key`
/// (`app:installation/<id>`) and of the repository webhooks of the projects on `repo`.
fn repo_webhook(
    rows: &[WebhookHealthRow],
    host: &str,
    repo: &str,
    read_key: Option<&str>,
    deliveries: &[ProjectDelivery],
    now: OffsetDateTime,
) -> Option<serde_json::Value> {
    let mut sources: Vec<String> = deliveries
        .iter()
        .filter(|d| {
            d.repo
                .as_deref()
                .and_then(RepoRef::parse)
                .is_some_and(|r| r.to_string() == repo)
        })
        .map(|d| format!("hook:{}", d.project_id))
        .collect();
    if let Some(id) = read_key.and_then(|k| k.strip_prefix("app:installation/")) {
        sources.push(id.to_string());
    }
    let mine: Vec<WebhookHealthRow> = rows
        .iter()
        .filter(|r| r.host == host && sources.contains(&r.source))
        .cloned()
        .collect();
    if mine.is_empty() {
        return None;
    }
    Some(webhook_json(&summarize(&mine, now)))
}

/// The status JSON of a webhook summary: `healthy`, a one-line `summary`, the last verified
/// delivery and failure, and the counts by outcome. Failure reasons are Axle's own words.
pub fn webhook_json(s: &WebhookSummary) -> serde_json::Value {
    let at = |t: Option<OffsetDateTime>| {
        t.and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
    };
    let last = match (at(s.last_ok_at), &s.last_event) {
        (Some(t), Some(e)) => format!("last delivery {t} ({e})"),
        (Some(t), None) => format!("last delivery {t}"),
        (None, _) => "no verified delivery in the last day".to_string(),
    };
    let summary = if s.healthy {
        format!("healthy, {last}")
    } else {
        match (at(s.last_failure_at), &s.last_failure_reason) {
            (Some(t), Some(r)) => format!("unhealthy, {last}; failed {t}: {r}"),
            (Some(t), None) => format!("unhealthy, {last}; failed {t}"),
            _ => format!("unhealthy, {last}"),
        }
    };
    let c = &s.counts;
    serde_json::json!({
        "healthy": s.healthy,
        "summary": summary,
        "last_ok_at": at(s.last_ok_at),
        "last_event": s.last_event,
        "last_failure_at": at(s.last_failure_at),
        "last_failure_reason": s.last_failure_reason,
        "counts": {
            "accepted": c.accepted,
            "ignored": c.ignored,
            "duplicate": c.duplicate,
            "bad_signature": c.bad_signature,
            "unbound": c.unbound,
            "parse": c.parse,
        },
    })
}

/// The full status. `source_on` is whether the GitHub source started on. Calls GitHub once
/// per distinct read credential (its rate limit); never writes.
pub async fn status(
    svc: &ForgeCredentialService,
    config: &ServerConfig,
    source_on: bool,
) -> Result<GithubStatus, ForgeCredentialError> {
    let resolver = svc.resolver();
    let store = resolver.store();
    let info = info(Some(resolver), config, source_on).await;
    let stored = svc.list().await?;
    let host = resolver.host().to_string();
    let accounts = store.list_forge_accounts(FORGE, &host).await?;
    let verifier = TokenVerifier::new(resolver.api_url().to_string());
    let mut limits: HashMap<String, Result<RateLimit, String>> = HashMap::new();
    let now = svc.now();
    let hooks = store
        .webhook_health(FORGE, webhook_day(now - WEBHOOK_HEALTHY_WINDOW))
        .await?;
    let deliveries = store.list_project_delivery().await?;
    let mut repos = Vec::new();
    for path in project_repos(&**store).await? {
        let Some(repo) = RepoRef::parse(&path) else {
            continue;
        };
        let (read, read_key) = lane(resolver, &repo, TokenPurpose::Read, &accounts, &stored).await;
        let (write, _) = lane(resolver, &repo, TokenPurpose::Merge, &accounts, &stored).await;
        // One rate-limit read per credential, by its full key: two stored tokens can share
        // the short label's id prefix.
        let (rate_limit, rate_limit_error) = match &read_key {
            None => (None, None),
            Some(key) => {
                if !limits.contains_key(key) {
                    let read = async {
                        match resolver.resolve(&repo, TokenPurpose::Read).await {
                            Ok(Some(r)) => verifier
                                .rate_limit(&r.token)
                                .await
                                .map_err(|e| e.to_string()),
                            Ok(None) => Err("no credential".to_string()),
                            Err(e) => Err(e.to_string()),
                        }
                    };
                    let got = tokio::time::timeout(RATE_LIMIT_WAIT, read)
                        .await
                        .unwrap_or_else(|_| Err("GitHub did not answer in time".to_string()));
                    limits.insert(key.clone(), got);
                }
                match &limits[key] {
                    Ok(rl) => (Some(rl.clone()), None),
                    Err(e) => (None, Some(e.clone())),
                }
            }
        };
        let last_observed_at = store
            .repo_pr_snapshots(FORGE, &host, &path)
            .await?
            .iter()
            .map(|s| s.taken_at)
            .max();
        let webhook = repo_webhook(&hooks, &host, &path, read_key.as_deref(), &deliveries, now);
        repos.push(RepoStatus {
            repo: path,
            read,
            write,
            rate_limit,
            rate_limit_error,
            webhook,
            last_observed_at,
        });
    }
    Ok(GithubStatus {
        info,
        credentials: stored.iter().map(CredentialView::from).collect(),
        installations: accounts
            .iter()
            .map(|a| InstallationView {
                id: a.external_id.clone(),
                account: a.account_login.clone(),
                selection: a.selection.as_str().to_string(),
                repositories: a.repositories.clone(),
                status: a.status.as_str().to_string(),
                binding: a.binding.as_str().to_string(),
            })
            .collect(),
        repos,
    })
}
