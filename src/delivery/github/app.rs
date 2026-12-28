//! The GitHub App: its secrets (App ID, private key, webhook secret), the RS256 JWT it
//! signs to talk to GitHub as the App, and the installation tokens minted with that JWT and
//! cached until shortly before they expire.
//!
//! Nothing here returns or logs a key, JWT or token: they live in `SecretString` and
//! `SecretToken`, every `Debug` is redacted, and errors carry status codes, never URLs.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue, USER_AGENT};
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use time::{Duration, OffsetDateTime};

use super::app_sync::{AppSettings, HookConfig};
use super::client::{REQUEST_TIMEOUT, next_page};
use super::credentials::{CredentialError, SecretToken};
use crate::store::RepoSelection;

/// How far a JWT's `iat` is set back, for clock drift between Axle and GitHub.
pub const JWT_BACKDATE: Duration = Duration::seconds(60);
/// How long a JWT is valid (GitHub allows at most 10 minutes).
pub const JWT_LIFETIME: Duration = Duration::minutes(9);
/// An installation token is minted again this long before it expires.
pub const TOKEN_REFRESH_MARGIN: Duration = Duration::minutes(5);
/// Pages read from a paged App endpoint (100 per page).
const MAX_PAGES: u32 = 30;
const REST_API_VERSION: &str = "2022-11-28";

/// The private key is not an RSA key in PEM. Never names the input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not an RSA private key in PEM (PKCS#1 or PKCS#8)")]
pub struct AppKeyError;

/// The App's OAuth client: its client ID and secret, which GitHub's manifest conversion
/// returns with the key. Axle uses it only to confirm, at the install callback, that the user
/// who installed the App can see the installation (`request_oauth_on_install`).
#[derive(Clone)]
pub struct OAuthClient {
    pub client_id: String,
    client_secret: SecretString,
}

impl fmt::Debug for OAuthClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthClient")
            .field("client_id", &self.client_id)
            .field("client_secret", &"***")
            .finish()
    }
}

impl OAuthClient {
    /// `None` unless both are non-blank.
    pub fn new(client_id: &str, client_secret: &str) -> Option<Self> {
        let (id, secret) = (client_id.trim(), client_secret.trim());
        (!id.is_empty() && !secret.is_empty()).then(|| Self {
            client_id: id.to_string(),
            client_secret: SecretString::from(secret.to_string()),
        })
    }
}

/// The App's ID, private key, webhook secret and OAuth client. The key is parsed once, when
/// made.
#[derive(Clone)]
pub struct AppSecrets {
    pub app_id: String,
    private_key: SecretString,
    webhook_secret: Option<SecretString>,
    oauth: Option<OAuthClient>,
    signer: Arc<RsaKeyPair>,
}

impl fmt::Debug for AppSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppSecrets")
            .field("app_id", &self.app_id)
            .field("private_key", &"***")
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "***"),
            )
            .field("oauth", &self.oauth)
            .finish()
    }
}

/// The plaintext of a sealed `kind = app` credential.
#[derive(serde::Serialize, Deserialize)]
struct StoredApp {
    app_id: String,
    private_key: String,
    webhook_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
}

impl AppSecrets {
    /// Parses `private_key_pem` (PKCS#1 `RSA PRIVATE KEY` or PKCS#8 `PRIVATE KEY`). Literal
    /// `\n` sequences count as newlines, as an env variable often carries them.
    pub fn new(
        app_id: String,
        private_key_pem: &str,
        webhook_secret: Option<String>,
    ) -> Result<Self, AppKeyError> {
        let pem = private_key_pem.replace("\\n", "\n");
        let signer = parse_private_key(&pem)?;
        Ok(Self {
            app_id,
            private_key: SecretString::from(pem),
            webhook_secret: webhook_secret
                .filter(|s| !s.trim().is_empty())
                .map(SecretString::from),
            oauth: None,
            signer: Arc::new(signer),
        })
    }

    /// The App's OAuth client, when known.
    pub fn oauth(&self) -> Option<&OAuthClient> {
        self.oauth.as_ref()
    }

    /// The same App with `oauth` as its OAuth client (set, or an env override of a stored
    /// one); `None` keeps what it has.
    pub fn with_oauth(mut self, oauth: Option<OAuthClient>) -> Self {
        if oauth.is_some() {
            self.oauth = oauth;
        }
        self
    }

    pub fn webhook_secret(&self) -> Option<&SecretString> {
        self.webhook_secret.as_ref()
    }

    /// The same App with `secret` as its webhook secret (an env override of a stored one).
    pub fn with_webhook_secret(mut self, secret: Option<SecretString>) -> Self {
        if secret.is_some() {
            self.webhook_secret = secret;
        }
        self
    }

    /// An RS256 JWT for acting as the App: `iat = now - 60 s`, `exp = now + 9 min`,
    /// `iss = app_id`, base64url without padding.
    pub fn jwt(&self, now: OffsetDateTime) -> SecretToken {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let claims = serde_json::json!({
            "iat": (now - JWT_BACKDATE).unix_timestamp(),
            "exp": (now + JWT_LIFETIME).unix_timestamp(),
            "iss": self.app_id,
        });
        let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
        let message = format!("{header}.{claims}");
        let mut signature = vec![0u8; self.signer.public().modulus_len()];
        self.signer
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                message.as_bytes(),
                &mut signature,
            )
            .expect("an RSA key that parsed signs");
        SecretToken::new(format!("{message}.{}", URL_SAFE_NO_PAD.encode(&signature)))
    }

    /// The JSON sealed into a `kind = app` row.
    pub fn to_stored_json(&self) -> SecretString {
        let stored = StoredApp {
            app_id: self.app_id.clone(),
            private_key: self.private_key.expose_secret().to_string(),
            webhook_secret: self
                .webhook_secret
                .as_ref()
                .map(|s| s.expose_secret().to_string()),
            client_id: self.oauth.as_ref().map(|o| o.client_id.clone()),
            client_secret: self
                .oauth
                .as_ref()
                .map(|o| o.client_secret.expose_secret().to_string()),
        };
        SecretString::from(serde_json::to_string(&stored).expect("strings serialize"))
    }

    /// Reads what `to_stored_json` wrote.
    pub fn from_stored_json(s: &SecretString) -> Result<Self, AppKeyError> {
        let stored: StoredApp = serde_json::from_str(s.expose_secret()).map_err(|_| AppKeyError)?;
        let oauth = match (&stored.client_id, &stored.client_secret) {
            (Some(id), Some(secret)) => OAuthClient::new(id, secret),
            _ => None,
        };
        Ok(Self::new(stored.app_id, &stored.private_key, stored.webhook_secret)?.with_oauth(oauth))
    }
}

/// The RSA key in a PEM block, PKCS#1 or PKCS#8.
fn parse_private_key(pem: &str) -> Result<RsaKeyPair, AppKeyError> {
    let mut label = None;
    let mut body = String::new();
    for line in pem.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("-----BEGIN ") {
            label = Some(rest.trim_end_matches('-').to_string());
            body.clear();
        } else if line.starts_with("-----END ") {
            break;
        } else if label.is_some() {
            body.push_str(line);
        }
    }
    let der = STANDARD.decode(body.as_bytes()).map_err(|_| AppKeyError)?;
    match label.as_deref() {
        Some("RSA PRIVATE KEY") => RsaKeyPair::from_der(&der).map_err(|_| AppKeyError),
        Some("PRIVATE KEY") => RsaKeyPair::from_pkcs8(&der).map_err(|_| AppKeyError),
        _ => Err(AppKeyError),
    }
}

/// The body of a narrowed installation token request: one repository, these permissions.
pub fn scoped_token_body(repo_name: &str, permissions: &[(&str, &str)]) -> serde_json::Value {
    let permissions: serde_json::Map<String, serde_json::Value> = permissions
        .iter()
        .map(|(k, v)| ((*k).to_string(), serde_json::Value::from(*v)))
        .collect();
    serde_json::json!({ "repositories": [repo_name], "permissions": permissions })
}

/// A minted installation token.
#[derive(Debug, Clone)]
pub struct InstallationToken {
    pub token: SecretToken,
    pub expires_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFileContents {
    pub sha: String,
    pub text: String,
}

/// Inputs for the config-only PR operation. The requested path and repository are checked
/// before the token is used for any write.
pub struct ConfigPullRequest<'a> {
    pub token: &'a SecretToken,
    pub repo: &'a str,
    pub path: &'a str,
    pub base: &'a str,
    pub branch: &'a str,
    pub old_sha: Option<&'a str>,
    pub content: &'a str,
    pub title: &'a str,
    pub body: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedPullRequest {
    pub number: u64,
    pub html_url: String,
}

#[derive(Deserialize)]
struct WireContents {
    sha: String,
    size: usize,
    #[serde(rename = "type")]
    kind: String,
    encoding: String,
    content: String,
}

#[derive(Deserialize)]
struct WireRef {
    object: WireRefObject,
}

#[derive(Deserialize)]
struct WireRefObject {
    sha: String,
}

#[derive(Deserialize)]
struct WirePullRequest {
    number: u64,
    html_url: String,
}

/// An open pull request: its number, head and base branches and page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPull {
    pub number: u64,
    pub branch: String,
    pub base: String,
    pub html_url: String,
}

#[derive(Deserialize)]
struct WireOpenPull {
    number: u64,
    html_url: String,
    head: WireHead,
    #[serde(default)]
    base: Option<WireHead>,
    #[serde(default)]
    merged_at: Option<String>,
}

/// A pull request from one branch: its number, page and whether it merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchPull {
    pub number: u64,
    pub html_url: String,
    pub merged: bool,
}

#[derive(Deserialize)]
struct WireHead {
    #[serde(rename = "ref")]
    reference: String,
    repo: Option<WireHeadRepo>,
}

#[derive(Deserialize)]
struct WireHeadRepo {
    full_name: String,
}

fn config_path(path: &str) -> bool {
    matches!(path, "axle.toml" | ".axle/config.toml")
}

fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    matches!((parts.next(), parts.next(), parts.next()), (Some(owner), Some(name), None) if !owner.is_empty() && !name.is_empty() && owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
}

fn valid_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value.starts_with('-')
        && !value.contains("..")
        && !value.contains("@{")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._/".contains(&b))
}

/// An installation of the App, as GitHub lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Installation {
    pub id: i64,
    pub account_login: String,
    /// `organization` or `user`.
    pub account_kind: String,
    pub selection: RepoSelection,
    pub permissions: serde_json::Value,
    pub events: Vec<String>,
    pub suspended: bool,
}

#[derive(Deserialize)]
struct WireInstallation {
    id: i64,
    account: Option<WireAccount>,
    #[serde(default)]
    repository_selection: Option<String>,
    #[serde(default)]
    permissions: serde_json::Value,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    suspended_at: Option<String>,
}

#[derive(Deserialize)]
struct WireAccount {
    login: String,
    #[serde(rename = "type", default)]
    kind: String,
}

impl From<WireInstallation> for Installation {
    fn from(w: WireInstallation) -> Self {
        let (account_login, account_kind) = w
            .account
            .map(|a| (a.login, a.kind.to_ascii_lowercase()))
            .unwrap_or_default();
        Self {
            id: w.id,
            account_login,
            account_kind,
            selection: match w.repository_selection.as_deref() {
                Some("all") => RepoSelection::All,
                _ => RepoSelection::Selected,
            },
            permissions: if w.permissions.is_null() {
                serde_json::json!({})
            } else {
                w.permissions
            },
            events: w.events,
            suspended: w.suspended_at.is_some(),
        }
    }
}

#[derive(Deserialize)]
struct WireToken {
    token: String,
    expires_at: String,
}

#[derive(Deserialize)]
struct WireRepos {
    repositories: Vec<WireRepo>,
}

#[derive(Deserialize)]
struct WireRepo {
    #[serde(default)]
    id: i64,
    full_name: String,
    #[serde(default)]
    archived: bool,
}

/// One repository an installation grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedRepo {
    /// GitHub's numeric repository id (stable across renames and transfers).
    pub id: i64,
    /// `owner/name` as GitHub spells it.
    pub full_name: String,
    pub archived: bool,
}

/// An installation's repositories, and whether the listing reached its end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoListing {
    pub repos: Vec<ListedRepo>,
    /// `false` when the listing stopped early: past `MAX_PAGES`, at a rate limit, or at a
    /// failed page after the first. A caller must not take a missing repository as removed.
    pub complete: bool,
}

/// Whether a 403 body is GitHub's secondary rate limit (`You have exceeded a secondary rate
/// limit…`), which may come without rate-limit headers.
fn secondary_limit(body: &[u8]) -> bool {
    String::from_utf8_lossy(body)
        .to_ascii_lowercase()
        .contains("rate limit")
}

/// Whether GitHub says the rate limit is spent: `retry-after`, or `x-ratelimit-remaining: 0`.
fn rate_limited(headers: &reqwest::header::HeaderMap) -> bool {
    headers.contains_key("retry-after")
        || headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == "0")
}

#[derive(Deserialize)]
struct WireApp {
    slug: String,
}

#[derive(Deserialize)]
struct WireAppSettings {
    slug: String,
    #[serde(default)]
    owner: Option<WireAccount>,
    #[serde(default)]
    permissions: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    events: Vec<String>,
}

impl From<WireAppSettings> for AppSettings {
    fn from(w: WireAppSettings) -> Self {
        let (owner_login, owner_kind) = w
            .owner
            .map(|a| (a.login, a.kind.to_ascii_lowercase()))
            .unwrap_or_default();
        Self {
            slug: w.slug,
            owner_login,
            owner_kind,
            permissions: w.permissions,
            events: w.events,
        }
    }
}

#[derive(Deserialize)]
struct WireHookConfig {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    secret: Option<String>,
}

impl From<WireHookConfig> for HookConfig {
    fn from(w: WireHookConfig) -> Self {
        Self {
            url: w.url.filter(|u| !u.trim().is_empty()),
            content_type: w.content_type.filter(|c| !c.trim().is_empty()),
            secret_set: w.secret.is_some_and(|s| !s.trim().is_empty()),
        }
    }
}

/// The App's own endpoints, as the App (JWT) or as one installation (its token).
pub struct AppClient {
    http: reqwest::Client,
    api_url: String,
    /// Where GitHub's OAuth endpoints live (`https://github.com` for the public API, the
    /// Enterprise host for `/api/v3`, the API URL itself otherwise, such as a test stub).
    oauth_url: String,
    /// Times token mints into `axl_github_request_seconds{endpoint="app_token"}`, when set.
    pub(crate) metrics: Option<std::sync::Arc<crate::metrics::Metrics>>,
}

#[derive(Deserialize)]
struct WireOAuthToken {
    access_token: Option<String>,
}

#[derive(Deserialize)]
struct WireUserInstallations {
    installations: Vec<WireId>,
}

#[derive(Deserialize)]
struct WireId {
    id: i64,
}

/// The OAuth base for `api_url`.
fn oauth_url(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    if let Ok(url) = reqwest::Url::parse(base)
        && url.host_str() == Some("api.github.com")
    {
        return "https://github.com".to_string();
    }
    base.strip_suffix("/api/v3").unwrap_or(base).to_string()
}

/// Which credential a request carries; only for `send`.
enum Auth<'a> {
    App(&'a AppSecrets, OffsetDateTime),
    Token(&'a SecretToken),
}

impl AppClient {
    pub fn new(api_url: String) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("the HTTP client builds");
        Self {
            http,
            oauth_url: oauth_url(&api_url),
            api_url: api_url.trim_end_matches('/').to_string(),
            metrics: None,
        }
    }

    /// `POST <oauth>/login/oauth/access_token`: exchanges the `code` GitHub sent to the
    /// install callback for a user-to-server token. `None` when GitHub refuses the code
    /// (expired, used, or another App's). Neither the code nor the token is ever logged.
    pub async fn exchange_oauth_code(
        &self,
        oauth: &OAuthClient,
        code: &str,
    ) -> Result<Option<SecretToken>, CredentialError> {
        let url = format!("{}/login/oauth/access_token", self.oauth_url);
        let body = serde_json::json!({
            "client_id": oauth.client_id,
            "client_secret": oauth.client_secret.expose_secret(),
            "code": code,
        });
        let resp = self
            .http
            .post(&url)
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, "axle")
            .json(&body)
            .send()
            .await
            .map_err(|_| CredentialError::Mint("OAuth request failed".into()))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| CredentialError::Mint("response body failed".into()))?;
        match status {
            // GitHub answers a bad code with 200 and `{"error": …}`.
            200..=299 => Ok(decode::<WireOAuthToken>(&bytes)?
                .access_token
                .filter(|t| !t.is_empty())
                .map(SecretToken::new)),
            400..=499 => Ok(None),
            s => Err(CredentialError::Mint(format!("HTTP {s}"))),
        }
    }

    /// `GET /user/installations` with a user-to-server token, every page: the ids of this
    /// App's installations the user can access. `None` when GitHub refuses the token.
    pub async fn user_installation_ids(
        &self,
        token: &SecretToken,
    ) -> Result<Option<Vec<i64>>, CredentialError> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let path = format!("/user/installations?per_page=100&page={page}");
            let (status, body, next) = self.send("GET", &path, Auth::Token(token)).await?;
            match status {
                200..=299 => {}
                401 | 403 => return Ok(None),
                s => return Err(CredentialError::Listing(format!("HTTP {s}"))),
            }
            let wire: WireUserInstallations = decode(&body)?;
            out.extend(wire.installations.into_iter().map(|i| i.id));
            match next {
                Some(n) if n > page && page < MAX_PAGES => page = n,
                _ => return Ok(Some(out)),
            }
        }
    }

    /// `GET /app`: the App's slug (its bot is `<slug>[bot]`).
    pub async fn app_slug(
        &self,
        app: &AppSecrets,
        now: OffsetDateTime,
    ) -> Result<String, CredentialError> {
        let (status, body, _) = self.send("GET", "/app", Auth::App(app, now)).await?;
        match status {
            200..=299 => Ok(decode::<WireApp>(&body)?.slug),
            401 => Err(CredentialError::AppAuth),
            s => Err(CredentialError::Mint(format!("HTTP {s}"))),
        }
    }

    /// `GET /app`: the App's slug, owner, permissions and subscribed events.
    pub async fn app_settings(
        &self,
        app: &AppSecrets,
        now: OffsetDateTime,
    ) -> Result<AppSettings, CredentialError> {
        let (status, body, _) = self.send("GET", "/app", Auth::App(app, now)).await?;
        match status {
            200..=299 => Ok(decode::<WireAppSettings>(&body)?.into()),
            401 => Err(CredentialError::AppAuth),
            s => Err(CredentialError::Mint(format!("HTTP {s}"))),
        }
    }

    /// `GET /app/hook/config`: the App's webhook URL, content type and whether a secret is
    /// set (GitHub masks it).
    pub async fn hook_config(
        &self,
        app: &AppSecrets,
        now: OffsetDateTime,
    ) -> Result<HookConfig, CredentialError> {
        let (status, body, _) = self
            .send("GET", "/app/hook/config", Auth::App(app, now))
            .await?;
        match status {
            200..=299 => Ok(decode::<WireHookConfig>(&body)?.into()),
            401 => Err(CredentialError::AppAuth),
            s => Err(CredentialError::Mint(format!("HTTP {s}"))),
        }
    }

    /// `PATCH /app/hook/config` with `changes` (`url`, `content_type`, `secret`); the
    /// configuration GitHub answers with. The body is never logged.
    pub async fn update_hook_config(
        &self,
        app: &AppSecrets,
        changes: &serde_json::Value,
        now: OffsetDateTime,
    ) -> Result<HookConfig, CredentialError> {
        let (status, body, _) = self
            .send_body(
                "PATCH",
                "/app/hook/config",
                Auth::App(app, now),
                Some(changes),
            )
            .await?;
        match status {
            200..=299 => Ok(decode::<WireHookConfig>(&body)?.into()),
            401 => Err(CredentialError::AppAuth),
            s => Err(CredentialError::Mint(format!("HTTP {s}"))),
        }
    }

    /// `GET /app/installations`, every page (up to 3 000 installations). Any failed page, or
    /// a list longer than that, is an error rather than the installations read so far.
    pub async fn installations(
        &self,
        app: &AppSecrets,
        now: OffsetDateTime,
    ) -> Result<Vec<Installation>, CredentialError> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let path = format!("/app/installations?per_page=100&page={page}");
            let (status, body, next) = self.send("GET", &path, Auth::App(app, now)).await?;
            match status {
                200..=299 => {}
                401 => return Err(CredentialError::AppAuth),
                s => return Err(CredentialError::Listing(format!("HTTP {s}"))),
            }
            let items: Vec<WireInstallation> = decode(&body)?;
            out.extend(items.into_iter().map(Installation::from));
            match next {
                None => return Ok(out),
                Some(n) if n > page && page < MAX_PAGES => page = n,
                // A list we cannot read to its end is not the App's installations: a caller
                // would take the ones it did not reach as removed.
                Some(_) => {
                    return Err(CredentialError::Listing(format!(
                        "more than {MAX_PAGES} pages"
                    )));
                }
            }
        }
    }

    /// `GET /app/installations/{id}`; `None` when GitHub shows no such installation.
    pub async fn installation(
        &self,
        app: &AppSecrets,
        id: i64,
        now: OffsetDateTime,
    ) -> Result<Option<Installation>, CredentialError> {
        let path = format!("/app/installations/{id}");
        let (status, body, _) = self.send("GET", &path, Auth::App(app, now)).await?;
        match status {
            200..=299 => Ok(Some(decode::<WireInstallation>(&body)?.into())),
            404 => Ok(None),
            401 => Err(CredentialError::AppAuth),
            s => Err(CredentialError::Mint(format!("HTTP {s}"))),
        }
    }

    /// `GET /installation/repositories` with an installation token: the repositories it
    /// grants, as lowercased `owner/name`. A listing that did not reach its end is an
    /// error, so the caller keeps what it had rather than a truncated list.
    pub async fn installation_repos(
        &self,
        token: &SecretToken,
    ) -> Result<Vec<String>, CredentialError> {
        let listing = self.list_installation_repos(token).await?;
        if !listing.complete {
            return Err(CredentialError::Listing(
                "incomplete repository listing".into(),
            ));
        }
        Ok(listing
            .repos
            .into_iter()
            .map(|r| r.full_name.to_ascii_lowercase())
            .collect())
    }

    /// `GET /installation/repositories` with an installation token, page by page: every
    /// repository the installation grants, whether it was installed on all repositories or
    /// on selected ones. A failed first page is an error. The listing stops early, marked
    /// incomplete, at a failed later page, at a rate limit (`retry-after`, or
    /// `x-ratelimit-remaining: 0` with pages left), or past `MAX_PAGES`.
    pub async fn list_installation_repos(
        &self,
        token: &SecretToken,
    ) -> Result<RepoListing, CredentialError> {
        let mut out = RepoListing::default();
        let mut page = 1;
        loop {
            let path = format!("/installation/repositories?per_page=100&page={page}");
            let (status, body, headers) = self.send_full("GET", &path, Auth::Token(token)).await?;
            if !(200..=299).contains(&status) {
                if page == 1 {
                    return Err(if rate_limited(&headers) {
                        CredentialError::Listing("rate limited".into())
                    } else {
                        CredentialError::Mint(format!("HTTP {status}"))
                    });
                }
                return Ok(out);
            }
            let repos: WireRepos = decode(&body)?;
            out.repos
                .extend(repos.repositories.into_iter().map(|r| ListedRepo {
                    id: r.id,
                    full_name: r.full_name,
                    archived: r.archived,
                }));
            let next = headers
                .get("link")
                .and_then(|v| v.to_str().ok())
                .and_then(next_page);
            match next {
                None => {
                    out.complete = true;
                    return Ok(out);
                }
                Some(n) if n > page && page < MAX_PAGES && !rate_limited(&headers) => page = n,
                // Pages left that this run will not read: the listing is partial.
                Some(_) => return Ok(out),
            }
        }
    }

    /// `POST /app/installations/{id}/access_tokens`: a new installation token. 401 is the
    /// App's own key or ID refused, 403 a suspended installation, 404 a removed one.
    pub async fn mint(
        &self,
        app: &AppSecrets,
        installation_id: i64,
        account: &str,
        now: OffsetDateTime,
    ) -> Result<InstallationToken, CredentialError> {
        self.mint_with(app, installation_id, account, None, now)
            .await
    }

    /// `mint`, narrowed to one repository and `permissions` (`[(name, level)]`): the token a
    /// fleet run gets (plan §6). It is never cached or shared between runs.
    pub async fn mint_scoped(
        &self,
        app: &AppSecrets,
        installation_id: i64,
        account: &str,
        repo_name: &str,
        permissions: &[(&str, &str)],
        now: OffsetDateTime,
    ) -> Result<InstallationToken, CredentialError> {
        let body = scoped_token_body(repo_name, permissions);
        self.mint_with(app, installation_id, account, Some(&body), now)
            .await
    }

    /// Reads one of Axle's supported config files at `ref_name`. The path is checked here,
    /// before it is interpolated into a GitHub request.
    pub async fn read_config_file(
        &self,
        token: &SecretToken,
        repo: &str,
        path: &str,
        ref_name: &str,
    ) -> Result<Option<ConfigFileContents>, CredentialError> {
        if !config_path(path) || !valid_repo(repo) || !valid_ref(ref_name) {
            return Err(CredentialError::Mint("invalid config target".into()));
        }
        let repo_path = format!("/repos/{repo}/contents/{path}?ref={ref_name}");
        let (status, body, _) = self
            .send_full("GET", &repo_path, Auth::Token(token))
            .await?;
        match status {
            200..=299 => {
                let wire: WireContents = decode(&body)?;
                if wire.kind != "file" || wire.encoding != "base64" || wire.size > 262_144 {
                    return Err(CredentialError::Mint(
                        "unsupported config file response".into(),
                    ));
                }
                let bytes = STANDARD
                    .decode(
                        wire.content
                            .bytes()
                            .filter(|byte| !byte.is_ascii_whitespace())
                            .collect::<Vec<_>>(),
                    )
                    .map_err(|_| CredentialError::Mint("invalid config file encoding".into()))?;
                let text = String::from_utf8(bytes)
                    .map_err(|_| CredentialError::Mint("config file is not UTF-8".into()))?;
                Ok(Some(ConfigFileContents {
                    sha: wire.sha,
                    text,
                }))
            }
            404 => Ok(None),
            s => Err(CredentialError::Mint(format!("config read: HTTP {s}"))),
        }
    }

    /// Opens a config-only pull request. The commit API accepts exactly the two supported
    /// paths and updates only that blob; token scope is additionally restricted at mint.
    pub async fn open_config_pull_request(
        &self,
        request: ConfigPullRequest<'_>,
    ) -> Result<CreatedPullRequest, CredentialError> {
        let ConfigPullRequest {
            token,
            repo,
            path,
            base,
            branch,
            old_sha,
            content,
            title,
            body,
        } = request;
        if !config_path(path)
            || !valid_repo(repo)
            || !valid_ref(base)
            || !valid_ref(branch)
            || branch == base
            || content.len() > 262_144
        {
            return Err(CredentialError::Mint("invalid config PR target".into()));
        }
        let ref_path = format!("/repos/{repo}/git/ref/heads/{base}");
        let (status, body_bytes, _) = self.send_full("GET", &ref_path, Auth::Token(token)).await?;
        if !(200..=299).contains(&status) {
            return Err(CredentialError::Mint(format!("config base: HTTP {status}")));
        }
        let base_ref: WireRef = decode(&body_bytes)?;
        let create_ref = serde_json::json!({ "ref": format!("refs/heads/{branch}"), "sha": base_ref.object.sha });
        let (status, _, _) = self
            .send_body(
                "POST",
                &format!("/repos/{repo}/git/refs"),
                Auth::Token(token),
                Some(&create_ref),
            )
            .await?;
        if !(200..=299).contains(&status) {
            return Err(CredentialError::Mint(format!(
                "config branch: HTTP {status}"
            )));
        }
        let mut file = serde_json::json!({
            "message": title,
            "content": STANDARD.encode(content.as_bytes()),
            "branch": branch,
        });
        if let Some(sha) = old_sha {
            file["sha"] = serde_json::Value::String(sha.to_string());
        }
        let (status, _, _) = self
            .send_body(
                "PUT",
                &format!("/repos/{repo}/contents/{path}"),
                Auth::Token(token),
                Some(&file),
            )
            .await?;
        if !(200..=299).contains(&status) {
            return Err(CredentialError::Mint(format!(
                "config commit: HTTP {status}"
            )));
        }
        let pr = serde_json::json!({ "title": title, "body": body, "head": branch, "base": base });
        let (status, bytes, _) = self
            .send_body(
                "POST",
                &format!("/repos/{repo}/pulls"),
                Auth::Token(token),
                Some(&pr),
            )
            .await?;
        if !(200..=299).contains(&status) {
            return Err(CredentialError::Mint(format!(
                "config pull request: HTTP {status}"
            )));
        }
        let wire: WirePullRequest = decode(&bytes)?;
        Ok(CreatedPullRequest {
            number: wire.number,
            html_url: wire.html_url,
        })
    }

    /// The web host pull request and compare links point at (`https://github.com`, or the
    /// Enterprise host).
    pub fn web_url(&self) -> &str {
        &self.oauth_url
    }

    /// The open pull requests of `repo` whose head is a branch of `repo` itself starting with
    /// `prefix` (a fork's branch of the same name is not Axle's), every page. An error when
    /// the list runs past `MAX_PAGES`: a caller would take the PRs it did not reach as gone.
    pub async fn open_pulls_with_prefix(
        &self,
        token: &SecretToken,
        repo: &str,
        prefix: &str,
    ) -> Result<Vec<OpenPull>, CredentialError> {
        if !valid_repo(repo) {
            return Err(CredentialError::Mint("invalid pull request target".into()));
        }
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let mut path = format!("/repos/{repo}/pulls?state=open&per_page=100");
            if page > 1 {
                path.push_str(&format!("&page={page}"));
            }
            let (status, body, next) = self.send("GET", &path, Auth::Token(token)).await?;
            if !(200..=299).contains(&status) {
                return Err(CredentialError::Mint(format!(
                    "pull requests: HTTP {status}"
                )));
            }
            let pulls: Vec<WireOpenPull> = decode(&body)?;
            out.extend(
                pulls
                    .into_iter()
                    .filter(|p| {
                        p.head.reference.starts_with(prefix)
                            && p.head
                                .repo
                                .as_ref()
                                .is_some_and(|r| r.full_name.eq_ignore_ascii_case(repo))
                    })
                    .map(|p| OpenPull {
                        number: p.number,
                        branch: p.head.reference,
                        base: p.base.map(|b| b.reference).unwrap_or_default(),
                        html_url: p.html_url,
                    }),
            );
            match next {
                None => return Ok(out),
                Some(n) if n > page && page < MAX_PAGES => page = n,
                Some(_) => {
                    return Err(CredentialError::Mint(format!(
                        "pull requests: more than {MAX_PAGES} pages"
                    )));
                }
            }
        }
    }

    /// The pull requests of `repo` in `state` (`open` or `closed`) whose head is `branch` of
    /// `repo` itself, newest first (the first 30).
    pub async fn pulls_at(
        &self,
        token: &SecretToken,
        repo: &str,
        branch: &str,
        state: &str,
    ) -> Result<Vec<BranchPull>, CredentialError> {
        let owner = repo.split('/').next().unwrap_or_default();
        if !valid_repo(repo) || !valid_ref(branch) || !matches!(state, "open" | "closed") {
            return Err(CredentialError::Mint("invalid pull request target".into()));
        }
        let path = format!("/repos/{repo}/pulls?state={state}&head={owner}:{branch}");
        let (status, body, _) = self.send_full("GET", &path, Auth::Token(token)).await?;
        if !(200..=299).contains(&status) {
            return Err(CredentialError::Mint(format!(
                "pull requests: HTTP {status}"
            )));
        }
        let pulls: Vec<WireOpenPull> = decode(&body)?;
        Ok(pulls
            .into_iter()
            .filter(|p| p.head.reference == branch)
            .map(|p| BranchPull {
                number: p.number,
                html_url: p.html_url,
                merged: p.merged_at.is_some(),
            })
            .collect())
    }

    /// Deletes `branch` of `repo`; one that is already gone is no error.
    pub async fn delete_branch(
        &self,
        token: &SecretToken,
        repo: &str,
        branch: &str,
    ) -> Result<(), CredentialError> {
        if !valid_repo(repo) || !valid_ref(branch) {
            return Err(CredentialError::Mint("invalid branch target".into()));
        }
        let (status, _, _) = self
            .send_body(
                "DELETE",
                &format!("/repos/{repo}/git/refs/heads/{branch}"),
                Auth::Token(token),
                None,
            )
            .await?;
        // 422: already gone.
        match status {
            200..=299 | 404 | 422 => Ok(()),
            s => Err(CredentialError::Mint(format!("delete branch: HTTP {s}"))),
        }
    }

    /// Closes pull request `number` of `repo` and deletes its head `branch`.
    pub async fn close_pull(
        &self,
        token: &SecretToken,
        repo: &str,
        number: u64,
        branch: &str,
    ) -> Result<(), CredentialError> {
        if !valid_repo(repo) || !valid_ref(branch) {
            return Err(CredentialError::Mint("invalid pull request target".into()));
        }
        let (status, _, _) = self
            .send_body(
                "PATCH",
                &format!("/repos/{repo}/pulls/{number}"),
                Auth::Token(token),
                Some(&serde_json::json!({ "state": "closed" })),
            )
            .await?;
        if !(200..=299).contains(&status) {
            return Err(CredentialError::Mint(format!(
                "close pull request: HTTP {status}"
            )));
        }
        self.delete_branch(token, repo, branch).await
    }

    /// `DELETE /installation/token` with `token` as auth: revokes it at GitHub. 204 and 401
    /// (already gone or expired) both mean it no longer works.
    pub async fn revoke_installation_token(
        &self,
        token: &SecretToken,
    ) -> Result<(), CredentialError> {
        let (status, _, _) = self
            .send_body("DELETE", "/installation/token", Auth::Token(token), None)
            .await?;
        match status {
            200..=299 | 401 => Ok(()),
            s => Err(CredentialError::Mint(format!("revoke: HTTP {s}"))),
        }
    }

    async fn mint_with(
        &self,
        app: &AppSecrets,
        installation_id: i64,
        account: &str,
        body: Option<&serde_json::Value>,
        now: OffsetDateTime,
    ) -> Result<InstallationToken, CredentialError> {
        let path = format!("/app/installations/{installation_id}/access_tokens");
        let started = std::time::Instant::now();
        let sent = self
            .send_body("POST", &path, Auth::App(app, now), body)
            .await;
        if let Some(m) = &self.metrics {
            m.github_request_seconds("app_token", started.elapsed());
        }
        let (status, body, headers) = sent?;
        let named = || (installation_id, account.to_string());
        // A rate limit is no suspension: GitHub answers both with 403 (or 429).
        if matches!(status, 403 | 429) && (rate_limited(&headers) || secondary_limit(&body)) {
            return Err(CredentialError::Mint("rate limited".into()));
        }
        match status {
            200..=299 => {
                let wire: WireToken = decode(&body)?;
                let expires_at = OffsetDateTime::parse(
                    &wire.expires_at,
                    &time::format_description::well_known::Rfc3339,
                )
                .map_err(|_| CredentialError::Mint("decode".into()))?;
                Ok(InstallationToken {
                    token: SecretToken::new(wire.token),
                    expires_at,
                })
            }
            401 => Err(CredentialError::AppAuth),
            403 => {
                let (installation_id, account) = named();
                Err(CredentialError::InstallationSuspended {
                    installation_id,
                    account,
                })
            }
            404 => {
                let (installation_id, account) = named();
                Err(CredentialError::InstallationMissing {
                    installation_id,
                    account,
                })
            }
            s => Err(CredentialError::Mint(format!("HTTP {s}"))),
        }
    }

    /// `GET /user` with a personal token: its login and expiry, `None` when GitHub refuses
    /// the token (401). Checks a token before it is stored.
    pub async fn token_user(
        &self,
        token: &SecretToken,
    ) -> Result<Option<TokenUser>, CredentialError> {
        let (status, body, headers) = self.send_full("GET", "/user", Auth::Token(token)).await?;
        match status {
            200..=299 => {
                let user: WireUser = decode(&body)?;
                let expires_at = headers
                    .get("github-authentication-token-expiration")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_expiration);
                Ok(Some(TokenUser {
                    login: user.login,
                    expires_at,
                }))
            }
            401 => Ok(None),
            s => Err(CredentialError::Mint(format!("HTTP {s}"))),
        }
    }

    /// One request: its status, body and the `Link` header's next page.
    async fn send(
        &self,
        method: &str,
        path: &str,
        auth: Auth<'_>,
    ) -> Result<(u16, Vec<u8>, Option<u32>), CredentialError> {
        let (status, body, headers) = self.send_full(method, path, auth).await?;
        let next = headers
            .get("link")
            .and_then(|v| v.to_str().ok())
            .and_then(next_page);
        Ok((status, body, next))
    }

    /// One request: its status, body and headers. Transport failures keep only their kind,
    /// never the URL.
    async fn send_full(
        &self,
        method: &str,
        path: &str,
        auth: Auth<'_>,
    ) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap), CredentialError> {
        self.send_body(method, path, auth, None).await
    }

    /// `send_full`, with an optional JSON body (`PATCH /app/hook/config`).
    async fn send_body(
        &self,
        method: &str,
        path: &str,
        auth: Auth<'_>,
        json: Option<&serde_json::Value>,
    ) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap), CredentialError> {
        let url = format!("{}{}", self.api_url, path);
        let bearer = match auth {
            Auth::App(app, now) => app.jwt(now),
            Auth::Token(token) => token.clone(),
        };
        let mut value = HeaderValue::from_str(&format!("Bearer {}", bearer.expose()))
            .map_err(|_| CredentialError::AppKey)?;
        value.set_sensitive(true);
        let mut req = match method {
            "POST" => self.http.post(&url),
            "PUT" => self.http.put(&url),
            "PATCH" => self.http.patch(&url),
            "DELETE" => self.http.delete(&url),
            _ => self.http.get(&url),
        };
        if let Some(body) = json {
            req = req.json(body);
        }
        let resp = req
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "axle")
            .header("X-GitHub-Api-Version", REST_API_VERSION)
            .header(AUTHORIZATION, value)
            .send()
            .await
            .map_err(|e| {
                CredentialError::Mint(
                    if e.is_timeout() {
                        "request timed out"
                    } else if e.is_connect() {
                        "connection failed"
                    } else {
                        "request failed"
                    }
                    .into(),
                )
            })?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp
            .bytes()
            .await
            .map_err(|_| CredentialError::Mint("response body failed".into()))?;
        Ok((status, body.to_vec(), headers))
    }
}

/// Who a personal token belongs to, and when it expires (fine-grained tokens say).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenUser {
    pub login: String,
    pub expires_at: Option<OffsetDateTime>,
}

#[derive(Deserialize)]
struct WireUser {
    login: String,
}

/// `github-authentication-token-expiration`: `2027-01-31 00:00:00 UTC` (an offset such as
/// `+0100` is accepted too).
fn parse_expiration(raw: &str) -> Option<OffsetDateTime> {
    let raw = raw.trim();
    let utc =
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second] UTC");
    if let Ok(t) = time::PrimitiveDateTime::parse(raw, utc) {
        return Some(t.assume_utc());
    }
    let offset = time::macros::format_description!(
        "[year]-[month]-[day] [hour]:[minute]:[second] [offset_hour sign:mandatory][offset_minute]"
    );
    OffsetDateTime::parse(raw, offset).ok()
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, CredentialError> {
    serde_json::from_slice(body).map_err(|_| CredentialError::Mint("decode".into()))
}

type Slot = Arc<tokio::sync::Mutex<Option<InstallationToken>>>;

/// Installation tokens by installation, each slot behind its own lock so a cold cache mints
/// once however many requests arrive together.
#[derive(Default)]
pub struct TokenCache {
    slots: Mutex<HashMap<i64, Slot>>,
}

impl TokenCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&self, installation_id: i64) -> Slot {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(installation_id)
            .or_default()
            .clone()
    }

    /// The cached token while `now < expires_at - TOKEN_REFRESH_MARGIN`; otherwise `mint`
    /// once (others wait for it) and keep the result. A failed mint keeps nothing.
    pub async fn get_or_mint<F, Fut>(
        &self,
        installation_id: i64,
        now: OffsetDateTime,
        mint: F,
    ) -> Result<SecretToken, CredentialError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<InstallationToken, CredentialError>>,
    {
        let slot = self.slot(installation_id);
        let mut held = slot.lock().await;
        if let Some(t) = held.as_ref()
            && now < t.expires_at - TOKEN_REFRESH_MARGIN
        {
            return Ok(t.token.clone());
        }
        let minted = mint().await?;
        let token = minted.token.clone();
        *held = Some(minted);
        Ok(token)
    }

    /// Drops the cached token (GitHub refused it), so the next request mints a new one.
    pub fn forget(&self, installation_id: i64) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&installation_id);
    }
}

/// The test key (`tests/fixtures/github_app_key_pkcs1.b64`) as PEM.
#[cfg(test)]
pub(crate) fn test_pem() -> String {
    wrap_pem(
        "RSA PRIVATE KEY",
        include_str!("../../../tests/fixtures/github_app_key_pkcs1.b64"),
    )
}

#[cfg(test)]
fn wrap_pem(label: &str, b64: &str) -> String {
    let lines: Vec<&str> = b64
        .trim()
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).expect("base64 is ASCII"))
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
    use time::macros::datetime;

    const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

    #[test]
    fn config_pr_paths_and_refs_are_bounded() {
        assert!(config_path("axle.toml"));
        assert!(config_path(".axle/config.toml"));
        for path in ["README.md", "../axle.toml", ".axle/other.toml", ""] {
            assert!(!config_path(path), "unexpected config path {path}");
        }
        assert!(valid_repo("owner/repo"));
        assert!(!valid_repo("owner/repo/extra"));
        assert!(valid_ref("main"));
        assert!(!valid_ref("../main"));
        assert!(!valid_ref("main?x=1"));
    }

    fn app() -> AppSecrets {
        AppSecrets::new("123".into(), &test_pem(), Some("whsec_x".into())).unwrap()
    }

    #[test]
    fn parse_pkcs1_and_pkcs8() {
        assert!(AppSecrets::new("1".into(), &test_pem(), None).is_ok());
        let pkcs8 = wrap_pem(
            "PRIVATE KEY",
            include_str!("../../../tests/fixtures/github_app_key_pkcs8.b64"),
        );
        assert!(AppSecrets::new("1".into(), &pkcs8, None).is_ok());
    }

    #[test]
    fn parse_accepts_escaped_newlines() {
        let escaped = test_pem().replace('\n', "\\n");
        assert!(!escaped.contains('\n'));
        assert!(AppSecrets::new("1".into(), &escaped, None).is_ok());
    }

    #[test]
    fn parse_rejects_garbage() {
        for bad in [
            "not a key",
            "",
            "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----",
            &test_pem().replace("RSA PRIVATE KEY", "EC PRIVATE KEY"),
        ] {
            let err = AppSecrets::new("1".into(), bad, None).unwrap_err();
            assert_eq!(err, AppKeyError);
        }
        let shown = AppKeyError.to_string();
        assert!(!shown.contains("not a key"), "{shown}");
    }

    #[test]
    fn jwt_claims_and_signature() {
        let jwt = app().jwt(T0);
        let text = jwt.expose().to_string();
        let parts: Vec<&str> = text.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["typ"], "JWT");
        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["iss"], "123");
        assert_eq!(claims["iat"], (T0 - Duration::seconds(60)).unix_timestamp());
        assert_eq!(
            claims["exp"],
            (T0 + Duration::seconds(540)).unix_timestamp()
        );
        let public = STANDARD
            .decode(include_str!("../../../tests/fixtures/github_app_key_pub.b64").trim())
            .unwrap();
        let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &public)
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .expect("the signature verifies with the public key");
    }

    #[test]
    fn stored_json_round_trip() {
        let a = app();
        let back = AppSecrets::from_stored_json(&a.to_stored_json()).unwrap();
        assert_eq!(back.app_id, "123");
        assert_eq!(
            back.webhook_secret().map(|s| s.expose_secret().to_string()),
            Some("whsec_x".to_string())
        );
        // The same key: a JWT from either verifies against the public key's signer output.
        assert_eq!(
            back.jwt(T0).expose().split('.').nth(1),
            a.jwt(T0).expose().split('.').nth(1)
        );
        assert!(AppSecrets::from_stored_json(&SecretString::from("{}")).is_err());
        let no_secret = AppSecrets::new("9".into(), &test_pem(), Some("  ".into())).unwrap();
        assert!(no_secret.webhook_secret().is_none());
        let overridden =
            no_secret.with_webhook_secret(Some(SecretString::from("whsec_env".to_string())));
        assert!(overridden.webhook_secret().is_some());
    }

    #[test]
    fn oauth_client_round_trips_and_stays_redacted() {
        let oauth = OAuthClient::new(" Iv1.abc ", "s3cr3t-client").unwrap();
        assert_eq!(oauth.client_id, "Iv1.abc");
        assert!(OAuthClient::new("id", " ").is_none());
        let a = app().with_oauth(Some(oauth));
        let back = AppSecrets::from_stored_json(&a.to_stored_json()).unwrap();
        let o = back.oauth().expect("stored with the App");
        assert_eq!(o.client_id, "Iv1.abc");
        assert_eq!(o.client_secret.expose_secret(), "s3cr3t-client");
        assert!(!format!("{back:?}").contains("s3cr3t-client"));
        // An App stored before OAuth reads back without one; an override replaces it.
        let old = AppSecrets::from_stored_json(&app().to_stored_json()).unwrap();
        assert!(old.oauth().is_none());
        assert!(old.with_oauth(None).oauth().is_none());
    }

    #[test]
    fn oauth_url_by_host() {
        assert_eq!(oauth_url("https://api.github.com"), "https://github.com");
        assert_eq!(
            oauth_url("https://ghe.example.com/api/v3/"),
            "https://ghe.example.com"
        );
        assert_eq!(oauth_url("http://127.0.0.1:9999"), "http://127.0.0.1:9999");
    }

    #[test]
    fn app_secrets_debug_redacted() {
        let shown = format!("{:?}", app());
        assert!(!shown.contains("PRIVATE KEY"), "{shown}");
        assert!(!shown.contains("whsec_x"), "{shown}");
        assert!(shown.contains("123"), "{shown}");
    }
}
