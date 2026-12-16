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
/// How long all the rate-limit reads of one status may take together: what is not read by
/// then is reported per credential, and the status returns with the rest. With the
/// installation sync before it (at most 15 s), the status stays inside the CLI's minute.
pub const RATE_LIMITS_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
/// Rate-limit reads in flight at once.
pub const RATE_LIMIT_READS: usize = 8;

/// Runs `fetch` for each key, at most `parallel` at a time, each for at most `per_item`,
/// all within `deadline`: every key gets an answer, an error for one that timed out or was
/// not reached in time.
pub async fn collect_bounded<K, T, F, Fut>(
    keys: Vec<K>,
    parallel: usize,
    per_item: std::time::Duration,
    deadline: std::time::Duration,
    fetch: F,
) -> HashMap<K, Result<T, String>>
where
    K: std::hash::Hash + Eq + Clone,
    F: Fn(K) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    use futures_util::StreamExt;
    let until = tokio::time::Instant::now() + deadline;
    let mut out: HashMap<K, Result<T, String>> = HashMap::new();
    let mut stream = futures_util::stream::iter(keys.clone())
        .map(|k| {
            let fut = fetch(k.clone());
            async move {
                let got = tokio::time::timeout(per_item, fut)
                    .await
                    .unwrap_or_else(|_| Err("GitHub did not answer in time".to_string()));
                (k, got)
            }
        })
        .buffer_unordered(parallel.max(1));
    while let Ok(Some((k, got))) = tokio::time::timeout_at(until, stream.next()).await {
        out.insert(k, got);
    }
    for k in keys {
        out.entry(k)
            .or_insert_with(|| Err("not read before the status deadline".to_string()));
    }
    out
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
        webhook_url: crate::service::github_app_sync::server_webhook_url(config),
        public_url: config.public_url.clone(),
        webhook_url_override: config.github_webhook_url.is_some(),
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
    let now = svc.now();
    let hooks = store
        .webhook_health(FORGE, webhook_day(now - WEBHOOK_HEALTHY_WINDOW))
        .await?;
    let deliveries = store.list_project_delivery().await?;
    // Each repository's lanes first (store reads only), then one rate-limit read per read
    // credential, by its full key (two stored tokens can share the short label's id
    // prefix), read concurrently under one deadline.
    let mut rows = Vec::new();
    let mut first_repo: Vec<(String, RepoRef)> = Vec::new();
    for path in project_repos(&**store).await? {
        let Some(repo) = RepoRef::parse(&path) else {
            continue;
        };
        let (read, read_key) = lane(resolver, &repo, TokenPurpose::Read, &accounts, &stored).await;
        let (write, _) = lane(resolver, &repo, TokenPurpose::Merge, &accounts, &stored).await;
        if let Some(key) = &read_key
            && !first_repo.iter().any(|(k, _)| k == key)
        {
            first_repo.push((key.clone(), repo.clone()));
        }
        rows.push((path, read, write, read_key));
    }
    let repo_of: HashMap<String, RepoRef> = first_repo.iter().cloned().collect();
    let limits = collect_bounded(
        first_repo.into_iter().map(|(k, _)| k).collect(),
        RATE_LIMIT_READS,
        RATE_LIMIT_WAIT,
        RATE_LIMITS_DEADLINE,
        |key: String| {
            let repo = repo_of[&key].clone();
            let verifier = &verifier;
            async move {
                match resolver.resolve(&repo, TokenPurpose::Read).await {
                    Ok(Some(r)) => verifier
                        .rate_limit(&r.token)
                        .await
                        .map_err(|e| e.to_string()),
                    Ok(None) => Err("no credential".to_string()),
                    Err(e) => Err(e.to_string()),
                }
            }
        },
    )
    .await;
    let mut repos = Vec::new();
    for (path, read, write, read_key) in rows {
        let (rate_limit, rate_limit_error) = match read_key.as_ref().and_then(|k| limits.get(k)) {
            None => (None, None),
            Some(Ok(rl)) => (Some(rl.clone()), None),
            Some(Err(e)) => (None, Some(e.clone())),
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

#[cfg(test)]
mod collect_tests {
    use std::time::Duration;

    use super::collect_bounded;

    #[tokio::test]
    async fn reads_run_together_and_the_deadline_keeps_what_finished() {
        // Six 100 ms reads, four at a time, finish in about 200 ms, not 600 ms; a read that
        // would take a second is cut at its own wait; with a 150 ms deadline, the second
        // batch is reported as not read, the first kept.
        let started = tokio::time::Instant::now();
        let keys: Vec<u32> = (0..6).collect();
        let got = collect_bounded(
            keys.clone(),
            4,
            Duration::from_millis(500),
            Duration::from_secs(5),
            |k| async move {
                let wait = if k == 5 { 1_000 } else { 100 };
                tokio::time::sleep(Duration::from_millis(wait)).await;
                Ok::<u32, String>(k)
            },
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(got[&0], Ok(0));
        assert_eq!(got[&5], Err("GitHub did not answer in time".to_string()));
        let got = collect_bounded(
            keys,
            4,
            Duration::from_millis(500),
            Duration::from_millis(150),
            |k| async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok::<u32, String>(k)
            },
        )
        .await;
        assert_eq!(got.values().filter(|r| r.is_ok()).count(), 4);
        assert_eq!(
            got.values().filter(|r| r.is_err()).count(),
            2,
            "the second batch did not finish before the deadline"
        );
    }
}
