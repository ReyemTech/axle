//! Per-repo GitHub credential resolution: the GitHub App where an installation bound to this
//! scope covers the repo, else a stored token of the purpose, else the env token.
//!
//! A tier is chosen because it is configured and covers the repo. Once chosen, any failure
//! in it (a refused mint, a token GitHub rejected, a missing or different `AXL_SECRET_KEY`)
//! is returned as a named `CredentialError`; no lower tier is tried. For `Merge`, the App
//! tier is skipped when a project of the repo sets `delivery.write_credential = pat`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use secrecy::SecretString;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::app::{AppClient, AppSecrets, InstallationToken, TokenCache};
use super::credentials::{
    CredentialError, CredentialSource, GithubCredentials, PurposeTokens, Resolved, ReviewContext,
    SecretToken, TokenPurpose,
};
use crate::clock::Clock;
use crate::delivery::links::RepoRef;
use crate::delivery::seal::{self, OpenError, SecretKey};
use crate::store::{
    AccountStatus, CredentialPurpose, ForgeAccount, ForgeCredentialKind, ForgeCredentialStatus,
    SealedForgeCredential, Store,
};

/// How long the accounts, stored tokens and write policy are kept before they are re-read.
pub const RESOLVE_CACHE_TTL: Duration = Duration::seconds(60);
/// How long the App's secrets are kept before they are re-read.
pub const APP_CACHE_TTL: Duration = Duration::minutes(5);
/// A stored credential's `last_used_at` is written at most this often.
pub const TOUCH_EVERY: Duration = Duration::minutes(10);
/// The forge word this resolver's rows carry.
pub const FORGE: &str = "github";

/// How installations come to be bound to this scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    /// Every installation of the App (a single-scope server).
    Auto,
    /// Only through a signed install `state` naming the scope (the safe default).
    SignedState,
}

/// `delivery.write_credential` for a repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteCredential {
    App,
    Pat,
}

/// A value read at `at`, kept until a TTL passes or `invalidate`.
struct Cached<T> {
    at: OffsetDateTime,
    value: T,
}

#[derive(Default)]
struct Caches {
    app: Option<Cached<Option<AppSecrets>>>,
    slug: Option<String>,
    accounts: Option<Cached<Vec<ForgeAccount>>>,
    pats: HashMap<TokenPurpose, Cached<Option<SealedForgeCredential>>>,
    policy: Option<Cached<HashSet<String>>>,
}

/// The App tier's choice for a repo.
struct AppChoice {
    app: AppSecrets,
    installation_id: i64,
    account: String,
    /// What the installation grants (`{"contents": "write", …}`).
    permissions: serde_json::Value,
}

pub struct CredentialResolver {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    host: String,
    api_url: String,
    env: PurposeTokens,
    env_app: Option<AppSecrets>,
    env_webhook: Option<SecretToken>,
    /// `AXL_GITHUB_APP_CLIENT_ID` and `AXL_GITHUB_APP_CLIENT_SECRET`: override the stored
    /// App's OAuth client.
    env_oauth: Option<crate::delivery::github::app::OAuthClient>,
    secret_key: Option<SecretKey>,
    client: AppClient,
    tokens: TokenCache,
    binding: Mutex<Binding>,
    caches: Mutex<Caches>,
    touched: Mutex<HashMap<Uuid, OffsetDateTime>>,
    /// `AXL_GITHUB_MERGE_TOKEN`'s login once `GET /user` answered (`None`: it refused the
    /// token). The env token does not change while the process runs.
    env_login: Mutex<Option<Option<String>>>,
}

/// What a fleet run's GitHub token always asks for.
pub const RUN_PERMISSIONS: &[(&str, &str)] = &[
    ("contents", "write"),
    ("pull_requests", "write"),
    ("metadata", "read"),
];
/// Asked for only when the installation grants them, so a run can read CI and fix it.
pub const RUN_OPTIONAL_PERMISSIONS: &[(&str, &str)] = &[
    ("checks", "read"),
    ("actions", "read"),
    ("statuses", "read"),
    ("workflows", "write"),
];

/// The permissions a run's token asks for, given what the installation grants.
pub fn run_permissions(granted: &serde_json::Value) -> Vec<(&'static str, &'static str)> {
    let grants = |name: &str, level: &str| {
        granted
            .get(name)
            .and_then(|v| v.as_str())
            .is_some_and(|have| have == level || (level == "read" && have == "write"))
    };
    RUN_PERMISSIONS
        .iter()
        .copied()
        .chain(
            RUN_OPTIONAL_PERMISSIONS
                .iter()
                .copied()
                .filter(|(n, l)| grants(n, l)),
        )
        .collect()
}

impl CredentialResolver {
    /// A fresh installation token for one fleet run on `repo`: narrowed to the repository
    /// and `run_permissions`, outside the shared cache. `Err` with the reason in words when
    /// the App tier does not apply (`delivery.write_credential = pat`, no App, or no
    /// installation covering the repository) or GitHub refused.
    pub async fn mint_for_run(&self, repo: &RepoRef) -> Result<InstallationToken, String> {
        let choice = match self.app_tier(repo, TokenPurpose::Merge).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                return Err(format!(
                    "no GitHub App installation gives Axle write access to {repo}"
                ));
            }
            Err(e) => return Err(e.to_string()),
        };
        self.client
            .mint_scoped(
                &choice.app,
                choice.installation_id,
                &choice.account,
                &repo.name,
                &run_permissions(&choice.permissions),
                self.clock.now(),
            )
            .await
            .map_err(|e| e.to_string())
    }

    /// Revokes a run's token at GitHub.
    pub async fn revoke_run_token(&self, token: &SecretToken) -> Result<(), CredentialError> {
        self.client.revoke_installation_token(token).await
    }

    /// Binding defaults to `SignedState`. Does no I/O.
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        api_url: String,
        env: PurposeTokens,
        env_app: Option<AppSecrets>,
        env_webhook: Option<SecretToken>,
        secret_key: Option<SecretKey>,
    ) -> Self {
        let host = crate::delivery::engine::github::github_host(&api_url);
        Self {
            store,
            clock,
            host,
            api_url: api_url.trim_end_matches('/').to_string(),
            env,
            env_app,
            env_webhook,
            env_oauth: None,
            secret_key,
            client: AppClient::new(api_url.clone()),
            tokens: TokenCache::new(),
            binding: Mutex::new(Binding::SignedState),
            caches: Mutex::new(Caches::default()),
            touched: Mutex::new(HashMap::new()),
            env_login: Mutex::new(None),
        }
    }

    /// The App's OAuth client from env (`AXL_GITHUB_APP_CLIENT_ID`/`_SECRET`), over a stored
    /// one.
    pub fn with_env_oauth(
        mut self,
        oauth: Option<crate::delivery::github::app::OAuthClient>,
    ) -> Self {
        self.env_oauth = oauth;
        self
    }

    /// Times App token mints into `metrics` (`axl_github_request_seconds{endpoint="app_token"}`).
    pub fn with_metrics(mut self, metrics: Arc<crate::metrics::Metrics>) -> Self {
        self.client.metrics = Some(metrics);
        self
    }

    pub fn with_binding(self, binding: Binding) -> Self {
        self.set_binding(binding);
        self
    }

    /// Sets how installations bind. `axl serve`, which serves one scope, sets `Auto`.
    pub fn set_binding(&self, binding: Binding) {
        *self.binding.lock().unwrap_or_else(|e| e.into_inner()) = binding;
    }

    pub fn binding(&self) -> Binding {
        *self.binding.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The host this resolver's credentials and accounts are keyed by.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The REST API base this resolver's requests go to (`AXL_GITHUB_API_URL`).
    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    pub fn secret_key(&self) -> Option<&SecretKey> {
        self.secret_key.as_ref()
    }

    pub fn app_client(&self) -> &AppClient {
        &self.client
    }

    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Whether the App comes from env (`AXL_GITHUB_APP_ID`).
    pub fn env_app(&self) -> bool {
        self.env_app.is_some()
    }

    /// The env tokens this resolver falls back to.
    pub fn env_tokens(&self) -> &PurposeTokens {
        &self.env
    }

    fn caches(&self) -> std::sync::MutexGuard<'_, Caches> {
        self.caches.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh<T: Clone>(slot: &Option<Cached<T>>, now: OffsetDateTime, ttl: Duration) -> Option<T> {
        slot.as_ref()
            .filter(|c| now < c.at + ttl)
            .map(|c| c.value.clone())
    }

    /// Drops every cached read, so the next request reads the store again. The service
    /// calls it after each write.
    pub fn invalidate(&self) {
        *self.caches() = Caches::default();
    }

    /// The env App (with an env webhook secret over its own), else the stored `app` row
    /// opened under `AXL_SECRET_KEY`; `None` when neither exists.
    pub async fn app(&self) -> Result<Option<AppSecrets>, CredentialError> {
        let env_webhook = self
            .env_webhook
            .as_ref()
            .map(|s| SecretString::from(s.expose().to_string()));
        if let Some(app) = &self.env_app {
            return Ok(Some(
                app.clone()
                    .with_webhook_secret(env_webhook)
                    .with_oauth(self.env_oauth.clone()),
            ));
        }
        let now = self.clock.now();
        if let Some(app) = Self::fresh(&self.caches().app, now, APP_CACHE_TTL) {
            return Ok(app);
        }
        let what = || "the stored GitHub App".to_string();
        let row = self
            .store
            .forge_credential_sealed(
                FORGE,
                &self.host,
                ForgeCredentialKind::App,
                CredentialPurpose::Any,
            )
            .await
            .map_err(|_| CredentialError::Unavailable)?;
        let app = match row {
            None => None,
            Some(row) => {
                let key = self
                    .secret_key
                    .as_ref()
                    .ok_or_else(|| CredentialError::NoSecretKey { what: what() })?;
                let aad = seal::credential_aad(
                    FORGE,
                    &self.host,
                    ForgeCredentialKind::App,
                    CredentialPurpose::Any,
                );
                let plain = seal::open_credential(key, &aad, &row.sealed, &row.info.key_id)
                    .map_err(|e| open_error(e, what()))?;
                let app =
                    AppSecrets::from_stored_json(&plain).map_err(|_| CredentialError::AppKey)?;
                Some(
                    app.with_webhook_secret(env_webhook)
                        .with_oauth(self.env_oauth.clone()),
                )
            }
        };
        self.caches().app = Some(Cached {
            at: now,
            value: app.clone(),
        });
        Ok(app)
    }

    /// The webhook secret webhooks verify with: env, else the App row's.
    pub async fn webhook_secret(&self) -> Result<Option<SecretString>, CredentialError> {
        if let Some(s) = &self.env_webhook {
            return Ok(Some(SecretString::from(s.expose().to_string())));
        }
        Ok(self.app().await?.and_then(|a| a.webhook_secret().cloned()))
    }

    /// An env token, an env App, a stored App or any stored token that is not revoked (an
    /// invalid one still counts: the resolver names it until it is replaced).
    pub async fn has_any_source(&self) -> bool {
        if self.env.read.is_some() || self.env.merge.is_some() || self.env_app.is_some() {
            return true;
        }
        self.store
            .list_forge_credentials()
            .await
            .map(|rows| rows.iter().any(|r| self.stored_here(r)))
            .unwrap_or(false)
    }

    /// A stored credential row of this forge and host that is not revoked.
    fn stored_here(&self, r: &crate::store::ForgeCredentialInfo) -> bool {
        r.forge == FORGE && r.host == self.host && r.status != ForgeCredentialStatus::Revoked
    }

    /// Whether a merge credential may exist for some repo: an env merge token, an App, or
    /// a stored App or merge token that is not revoked. What `merger` is offered on.
    pub async fn may_merge(&self) -> bool {
        if self.env.merge.is_some() || self.env_app.is_some() {
            return true;
        }
        self.store
            .list_forge_credentials()
            .await
            .map(|rows| {
                rows.iter().any(|r| {
                    self.stored_here(r)
                        && matches!(r.purpose, CredentialPurpose::Merge | CredentialPurpose::Any)
                })
            })
            .unwrap_or(false)
    }

    async fn accounts(&self) -> Result<Vec<ForgeAccount>, CredentialError> {
        let now = self.clock.now();
        if let Some(a) = Self::fresh(&self.caches().accounts, now, RESOLVE_CACHE_TTL) {
            return Ok(a);
        }
        let accounts = self
            .store
            .list_forge_accounts(FORGE, &self.host)
            .await
            .map_err(|_| CredentialError::Unavailable)?;
        self.caches().accounts = Some(Cached {
            at: now,
            value: accounts.clone(),
        });
        Ok(accounts)
    }

    pub(super) async fn stored_pat(
        &self,
        purpose: TokenPurpose,
    ) -> Result<Option<SealedForgeCredential>, CredentialError> {
        let now = self.clock.now();
        if let Some(c) = self.caches().pats.get(&purpose)
            && now < c.at + RESOLVE_CACHE_TTL
        {
            return Ok(c.value.clone());
        }
        let row = self
            .store
            .forge_credential_sealed(
                FORGE,
                &self.host,
                ForgeCredentialKind::Pat,
                store_purpose(purpose),
            )
            .await
            .map_err(|_| CredentialError::Unavailable)?;
        self.caches().pats.insert(
            purpose,
            Cached {
                at: now,
                value: row.clone(),
            },
        );
        Ok(row)
    }

    /// `Pat` when any project whose repo is `repo` sets `delivery.write_credential = pat`
    /// (branch rules belong to the repo). A failed read counts as `App`, the default.
    pub async fn write_credential(&self, repo: &RepoRef) -> WriteCredential {
        let now = self.clock.now();
        let cached = Self::fresh(&self.caches().policy, now, RESOLVE_CACHE_TTL);
        let pat_repos = match cached {
            Some(p) => p,
            None => {
                let read = async {
                    let delivery = self.store.list_project_delivery().await?;
                    let settings = crate::service::settings::all_effective(&*self.store).await?;
                    Ok::<_, crate::store::StoreError>(
                        delivery
                            .iter()
                            .filter(|d| {
                                settings.get(Some(d.project_id)).write_credential() == "pat"
                            })
                            .filter_map(|d| d.repo.as_deref().and_then(RepoRef::parse))
                            .map(|r| r.to_string().to_ascii_lowercase())
                            .collect::<HashSet<_>>(),
                    )
                };
                let Ok(set) = read.await else {
                    return WriteCredential::App;
                };
                self.caches().policy = Some(Cached {
                    at: now,
                    value: set.clone(),
                });
                set
            }
        };
        if pat_repos.contains(&repo.to_string().to_ascii_lowercase()) {
            WriteCredential::Pat
        } else {
            WriteCredential::App
        }
    }

    /// What the App installation that would serve `repo` for `purpose` grants
    /// (`{"issues": "write", …}`) and its account login; `None` when the App tier is skipped
    /// (a token serves it). Reads stored grants only: no GitHub call.
    pub async fn app_grants(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<(String, serde_json::Value)>, CredentialError> {
        Ok(self
            .app_tier(repo, purpose)
            .await?
            .map(|c| (c.account, c.permissions)))
    }

    /// Mints a short lived App token for the config PR flow. The token is restricted by
    /// GitHub to this one repository and the three permissions used by that flow; PAT and
    /// environment-token fallbacks are intentionally not considered.
    pub async fn mint_config_pr_token(
        &self,
        repo: &RepoRef,
    ) -> Result<Option<InstallationToken>, CredentialError> {
        let Some(choice) = self.app_tier(repo, TokenPurpose::Read).await? else {
            return Ok(None);
        };
        let required = [
            ("contents", "write"),
            ("pull_requests", "write"),
            ("metadata", "read"),
        ];
        if !required.iter().all(|(name, level)| {
            choice
                .permissions
                .get(*name)
                .and_then(serde_json::Value::as_str)
                == Some(*level)
        }) {
            return Ok(None);
        }
        let token = self
            .client
            .mint_scoped(
                &choice.app,
                choice.installation_id,
                &choice.account,
                &repo.name,
                &required,
                self.clock.now(),
            )
            .await?;
        Ok(Some(token))
    }

    /// The App tier for `repo`: `None` when it is skipped (no covering installation, no App,
    /// or `pat` for writes).
    async fn app_tier(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<AppChoice>, CredentialError> {
        if purpose == TokenPurpose::Merge
            && self.write_credential(repo).await == WriteCredential::Pat
        {
            return Ok(None);
        }
        let path = repo.to_string();
        let accounts = self.accounts().await?;
        let covering: Vec<&ForgeAccount> = accounts
            .iter()
            .filter(|a| a.status != AccountStatus::Removed && a.covers(&path))
            .collect();
        if covering.is_empty() {
            return Ok(None);
        }
        let Some(app) = self.app().await? else {
            return Ok(None);
        };
        // Only this App's installations can mint; an active one wins over a suspended one.
        let mut mine: Vec<&ForgeAccount> = covering
            .into_iter()
            .filter(|a| a.app_id == app.app_id && a.external_id.parse::<i64>().is_ok())
            .collect();
        mine.sort_by_key(|a| a.status != AccountStatus::Active);
        let Some(account) = mine.first() else {
            return Ok(None);
        };
        let installation_id: i64 = account.external_id.parse().unwrap_or_default();
        if account.status == AccountStatus::Suspended {
            return Err(CredentialError::InstallationSuspended {
                installation_id,
                account: account.account_login.clone(),
            });
        }
        Ok(Some(AppChoice {
            app,
            installation_id,
            account: account.account_login.clone(),
            permissions: account.permissions.clone(),
        }))
    }

    /// The stored-token tier's row and source, checked without opening it.
    async fn pat_tier(
        &self,
        purpose: TokenPurpose,
    ) -> Result<Option<(SealedForgeCredential, CredentialSource, SecretKey)>, CredentialError> {
        let Some(row) = self.stored_pat(purpose).await? else {
            return Ok(None);
        };
        let source = CredentialSource::StoredPat {
            id: row.info.id,
            purpose,
            last4: row.info.last4.clone().unwrap_or_default(),
        };
        if row.info.status == ForgeCredentialStatus::Invalid {
            return Err(CredentialError::Invalid {
                what: source.describe(),
                reason: row.info.status_reason.clone(),
            });
        }
        let Some(key) = self.secret_key.clone() else {
            return Err(CredentialError::NoSecretKey {
                what: source.describe(),
            });
        };
        if row.info.key_id != key.key_id() {
            return Err(CredentialError::KeyMismatch {
                what: source.describe(),
                key_id: row.info.key_id.clone(),
            });
        }
        Ok(Some((row, source, key)))
    }

    /// The stored token of `purpose`, opened, or `None` when none is stored.
    async fn open_pat(&self, purpose: TokenPurpose) -> Result<Option<Resolved>, CredentialError> {
        let Some((row, source, key)) = self.pat_tier(purpose).await? else {
            return Ok(None);
        };
        let aad = seal::credential_aad(
            FORGE,
            &self.host,
            ForgeCredentialKind::Pat,
            store_purpose(purpose),
        );
        let plain = seal::open_credential(&key, &aad, &row.sealed, &row.info.key_id)
            .map_err(|e| open_error(e, source.describe()))?;
        self.touch(row.info.id).await;
        use secrecy::ExposeSecret;
        Ok(Some(Resolved {
            token: SecretToken::new(plain.expose_secret().to_string()),
            source,
        }))
    }

    /// Writes `last_used_at` when the last write is older than `TOUCH_EVERY`.
    async fn touch(&self, id: Uuid) {
        let now = self.clock.now();
        let due = {
            let mut touched = self.touched.lock().unwrap_or_else(|e| e.into_inner());
            let due = touched.get(&id).is_none_or(|t| now >= *t + TOUCH_EVERY);
            if due {
                touched.insert(id, now);
            }
            due
        };
        if due {
            let _ = self.store.touch_forge_credential(id, now).await;
        }
    }

    /// The bot identity for `repo` and `purpose`: `<slug>[bot]` for the App, the stored
    /// token's login, `None` for env tokens.
    pub async fn identity(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<String>, CredentialError> {
        match self.source_for(repo, purpose).await? {
            Some(CredentialSource::App { .. }) => {
                if let Some(slug) = self.caches().slug.clone() {
                    return Ok(Some(format!("{slug}[bot]")));
                }
                let Some(app) = self.app().await? else {
                    return Ok(None);
                };
                let slug = self.client.app_slug(&app, self.clock.now()).await?;
                self.caches().slug = Some(slug.clone());
                Ok(Some(format!("{slug}[bot]")))
            }
            Some(CredentialSource::StoredPat { .. }) => Ok(self
                .stored_pat(purpose)
                .await?
                .and_then(|r| r.info.account_login)),
            _ => Ok(None),
        }
    }
}

impl CredentialResolver {
    /// `AXL_GITHUB_MERGE_TOKEN`'s login from `GET /user`, kept once GitHub answered.
    async fn env_merge_login(&self) -> Option<String> {
        let token = self.env.merge.as_ref()?;
        if let Some(known) = self
            .env_login
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return known;
        }
        // A failed request is not kept: the next round asks again.
        let login = match self.client.token_user(token).await {
            Ok(user) => user.map(|u| u.login).filter(|l| !l.trim().is_empty()),
            Err(e) => {
                eprintln!("axl: github: AXL_GITHUB_MERGE_TOKEN's login is unknown: {e}");
                return None;
            }
        };
        *self.env_login.lock().unwrap_or_else(|e| e.into_inner()) = Some(login.clone());
        login
    }
}

fn store_purpose(purpose: TokenPurpose) -> CredentialPurpose {
    match purpose {
        TokenPurpose::Read => CredentialPurpose::Read,
        TokenPurpose::Merge => CredentialPurpose::Merge,
    }
}

fn open_error(e: OpenError, what: String) -> CredentialError {
    match e {
        OpenError::KeyMismatch { stored } => CredentialError::KeyMismatch {
            what,
            key_id: stored,
        },
        OpenError::Corrupt => CredentialError::Corrupt { what },
    }
}

#[async_trait]
impl GithubCredentials for CredentialResolver {
    async fn capabilities(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
        caps: Option<&[crate::shared::github_capability::Capability]>,
    ) -> Result<Option<super::capability::Judged>, CredentialError> {
        self.judge(repo, purpose, caps).await
    }

    async fn token_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError> {
        Ok(self.resolve(repo, purpose).await?.map(|r| r.token))
    }

    async fn resolve(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<Resolved>, CredentialError> {
        if let Some(choice) = self.app_tier(repo, purpose).await? {
            let now = self.clock.now();
            let AppChoice {
                app,
                installation_id,
                account,
                ..
            } = choice;
            let minted = self
                .tokens
                .get_or_mint(installation_id, now, || {
                    self.client.mint(&app, installation_id, &account, now)
                })
                .await;
            return match minted {
                Ok(token) => Ok(Some(Resolved {
                    token,
                    source: CredentialSource::App {
                        installation_id,
                        account,
                    },
                })),
                Err(e) => {
                    if matches!(e, CredentialError::InstallationMissing { .. }) {
                        let _ = self
                            .store
                            .set_forge_account_status(
                                FORGE,
                                &self.host,
                                &installation_id.to_string(),
                                AccountStatus::Removed,
                                now,
                            )
                            .await;
                        self.caches().accounts = None;
                    }
                    Err(e)
                }
            };
        }
        if let Some(pat) = self.open_pat(purpose).await? {
            return Ok(Some(pat));
        }
        self.env.resolve(repo, purpose).await
    }

    /// The stored merge token, else `AXL_GITHUB_MERGE_TOKEN`: the write tiers below the App,
    /// whatever `delivery.write_credential` says.
    async fn resolve_pat(
        &self,
        repo: &RepoRef,
        _ctx: &ReviewContext,
    ) -> Result<Option<Resolved>, CredentialError> {
        if let Some(pat) = self.open_pat(TokenPurpose::Merge).await? {
            return Ok(Some(pat));
        }
        self.env.resolve(repo, TokenPurpose::Merge).await
    }

    /// The stored merge token's login, else `AXL_GITHUB_MERGE_TOKEN`'s (the token
    /// `resolve_pat` falls back to; `GET /user`, asked once per process), else the stored
    /// read token's.
    async fn pat_login(&self, _ctx: &ReviewContext) -> Option<String> {
        let stored = |purpose| async move {
            match self.stored_pat(purpose).await {
                Ok(Some(row)) => row.info.account_login.filter(|l| !l.trim().is_empty()),
                _ => None,
            }
        };
        if let Some(login) = stored(TokenPurpose::Merge).await {
            return Some(login);
        }
        if let Some(login) = self.env_merge_login().await {
            return Some(login);
        }
        stored(TokenPurpose::Read).await
    }

    async fn source_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<CredentialSource>, CredentialError> {
        if let Some(choice) = self.app_tier(repo, purpose).await? {
            return Ok(Some(CredentialSource::App {
                installation_id: choice.installation_id,
                account: choice.account,
            }));
        }
        if let Some((_, source, _)) = self.pat_tier(purpose).await? {
            return Ok(Some(source));
        }
        self.env.source_for(repo, purpose).await
    }

    async fn report_unauthorized(&self, source: &CredentialSource) {
        match source {
            CredentialSource::StoredPat { id, .. } => {
                let _ = self
                    .store
                    .set_forge_credential_status(
                        *id,
                        ForgeCredentialStatus::Invalid,
                        Some("GitHub answered 401"),
                        self.clock.now(),
                    )
                    .await;
                self.invalidate();
            }
            CredentialSource::App {
                installation_id, ..
            } => self.tokens.forget(*installation_id),
            CredentialSource::Env { .. } | CredentialSource::Static => {}
        }
    }
}
